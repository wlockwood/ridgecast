//! Bringing outside data into a session: site lists, node feeds, vector layers and antenna cuts.
//!
//! Network merges and Radio Mobile imports live in [`super::network`].

use super::engine::Engine;
use super::network::invalidate_links;
use super::session::{Session, resolve_system_in};
use crate::graph::models::{ImportGroupTarget, NodeId, NodeProfile};
use crate::graph::routing::MeshNetwork;
use crate::node_sources::{NodeImportFilters, NodeSource};
use std::path::Path;
use std::sync::atomic::AtomicBool;

/// Far beyond any real site list; a larger file is the wrong file.
const MAX_SITE_LIST_BYTES: u64 = 16 * 1024 * 1024;

/// Turns group names into an import target. A name matching an existing group reuses it, and
/// any other name creates a group.
pub fn group_target(groups: &[String]) -> Result<ImportGroupTarget, String> {
    for group in groups {
        if group.trim().is_empty() {
            return Err("group names cannot be blank".into());
        }
        // `;` separates names inside the target, so one name cannot carry it.
        if group.contains(';') || group.chars().any(char::is_control) || group.chars().count() > 200
        {
            return Err(format!(
                "group name {group:?} must be at most 200 characters, without ';' or control \
                 characters"
            ));
        }
    }
    Ok(ImportGroupTarget {
        group_ids: Vec::new(),
        new_group_name: groups.join(";"),
    })
}

/// What a legacy site list import did.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SiteListOutcome {
    pub added_nodes: usize,
    pub updated_nodes: usize,
    pub unchanged_nodes: usize,
    pub node_ids: Vec<NodeId>,
    pub cleared_links: bool,
    pub summary: String,
}

/// Imports a legacy `name,latitude,longitude` site list, as the desktop's File > Import does.
///
/// A row whose name matches an earlier import updates that node, keeping its attributes and
/// groups. Every imported node joins `groups`. Blocking file I/O: call on a worker.
pub fn import_site_list(
    session: &mut Session,
    path: &Path,
    groups: &[String],
) -> Result<SiteListOutcome, String> {
    let target = group_target(groups)?;
    let size = std::fs::metadata(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?
        .len();
    if size > MAX_SITE_LIST_BYTES {
        return Err("Site list exceeds the 16 MiB limit.".into());
    }
    let contents = std::fs::read_to_string(path)
        .map_err(|error| format!("Could not read {}: {error}", path.display()))?;
    let mut nodes = crate::graph::site_list::parse(&contents);
    if nodes.is_empty() {
        return Err(format!(
            "{} holds no `name,latitude,longitude` rows with a usable position.",
            path.display()
        ));
    }
    crate::graph::site_list::resolve_ids(&mut session.mesh, &mut nodes)?;

    let group_ids = session.mesh.resolve_import_group_target(&target);
    let (mut added_nodes, mut updated_nodes, mut unchanged_nodes) = (0, 0, 0);
    let mut node_ids = Vec::new();
    for mut node in nodes {
        let replaced = session.mesh.get_node(node.id).cloned();
        if let Some(existing) = &replaced {
            node.attributes.clone_from(&existing.attributes);
            for group in &existing.groups {
                node.add_group(group.clone());
            }
        }
        for group in &group_ids {
            node.add_group(group.clone());
        }
        node_ids.push(node.id);
        match replaced {
            Some(existing) if existing == node => unchanged_nodes += 1,
            replaced => {
                if replaced.is_some() {
                    updated_nodes += 1;
                } else {
                    added_nodes += 1;
                }
                session.mesh.add_node(node);
            }
        }
    }
    let cleared_links = added_nodes + updated_nodes > 0 && invalidate_links(&mut session.mesh);
    Ok(SiteListOutcome {
        added_nodes,
        updated_nodes,
        unchanged_nodes,
        node_ids,
        cleared_links,
        summary: format!(
            "imported {}: {added_nodes} node(s) added, {updated_nodes} updated, \
             {unchanged_nodes} unchanged",
            path.display()
        ),
    })
}

/// Builds the network an online-source import produces: the imported nodes on their own, with
/// the system and group catalogs of `template`, as the desktop's Node Sources import does.
pub fn network_from_source_nodes(
    template: Option<&MeshNetwork>,
    mut nodes: Vec<NodeProfile>,
    groups: &[String],
    frequency_mhz: Option<f64>,
) -> Result<MeshNetwork, String> {
    let target = group_target(groups)?;
    let mut mesh = MeshNetwork::new();
    if let Some(template) = template {
        mesh.systems = template.systems.clone();
        mesh.groups = template.groups.clone();
        mesh.frequency_mhz = template.frequency_mhz;
    }
    if let Some(frequency) = frequency_mhz {
        if !(1.0..=6000.0).contains(&frequency) {
            return Err(format!(
                "frequency_mhz must lie within 1..6000; got {frequency}"
            ));
        }
        mesh.frequency_mhz = frequency;
    }
    let group_ids = mesh.resolve_import_group_target(&target);
    // The feed merge is unordered; sort so the same feed always gives the same file.
    nodes.sort_by_key(|node| node.id);
    for mut node in nodes {
        if let Some(id) = node.system_id.as_deref()
            && mesh.materialize_builtin_system(id).is_none()
            && !mesh.systems.contains_key(id)
        {
            return Err(format!(
                "{} refers to missing radio profile {id}. Choose an available system, then retry.",
                node.name
            ));
        }
        for group in &group_ids {
            node.add_group(group.clone());
        }
        mesh.add_node(node);
    }
    Ok(mesh)
}

/// The node sources configured for a workspace: `node_sources.json` when the user has saved
/// one, otherwise the built-in defaults.
pub fn load_node_sources(workspace: &Path) -> Result<Vec<NodeSource>, String> {
    let path = workspace.join(crate::node_sources::NODE_SOURCES_CONFIG_FILE);
    match std::fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|error| format!("Could not parse {}: {error}", path.display())),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Ok(crate::node_sources::default_sources())
        }
        Err(error) => Err(format!("Could not read {}: {error}", path.display())),
    }
}

/// What fetching the node sources produced.
pub struct FetchedNodes {
    pub nodes: Vec<NodeProfile>,
    pub loaded_sources: usize,
    pub failed_sources: usize,
    pub offline_sources: usize,
    /// The importer's progress lines, for explaining a partial or empty result.
    pub log: Vec<String>,
}

/// Downloads (or reads from cache) every enabled source and filters its nodes.
///
/// A cached reply is used whatever its age unless `force_fetch` is set. Blocking network I/O:
/// call on a worker.
pub fn fetch_source_nodes(
    engine: &Engine,
    sources: Vec<NodeSource>,
    filters: NodeImportFilters,
    force_fetch: bool,
) -> Result<FetchedNodes, String> {
    let logs = std::sync::Arc::default();
    let fetched = std::sync::Arc::default();
    crate::node_sources::run(crate::node_sources::NodeSourceImportJob {
        sources,
        cache_dir: crate::shared_config::CacheLayout::resolve(Some(engine.cache_root()))
            .node_sources,
        force_fetch,
        download_generation: crate::engine::download_tracker::current_download_generation(),
        filters,
        cancel: Default::default(),
        logs: std::sync::Arc::clone(&logs),
        fetched_nodes: std::sync::Arc::clone(&fetched),
    });
    let log = logs.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let result = fetched
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .ok_or_else(|| format!("The node import did not finish. {}", log.join(" ")))?;
    Ok(FetchedNodes {
        nodes: result.nodes,
        loaded_sources: result.loaded_sources,
        failed_sources: result.failed_sources,
        offline_sources: result.offline_sources,
        log,
    })
}

/// Copies a legacy SRTM `.BIL` tile into the terrain cache as `.hgt`.
///
/// The filename carries the tile's position, as in `N47W123.BIL`. Blocking I/O: call on a
/// worker.
pub fn import_legacy_terrain(engine: &Engine, path: &Path) -> Result<String, String> {
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let tile = stem.as_bytes();
    let named_as_tile = tile.len() == 7
        && matches!(tile[0].to_ascii_uppercase(), b'N' | b'S')
        && tile[1..3].iter().all(u8::is_ascii_digit)
        && matches!(tile[3].to_ascii_uppercase(), b'E' | b'W')
        && tile[4..].iter().all(u8::is_ascii_digit);
    if !named_as_tile {
        return Err(format!(
            "{stem:?} is not an SRTM tile name. Name the file for its south-west corner, such \
             as N47W123.BIL."
        ));
    }
    if !engine.terrain().import_legacy_bil(&path.to_path_buf()) {
        return Err(format!(
            "Could not import {}. It must be a 1201x1201 or 3601x3601 tile of 16-bit samples.",
            path.display()
        ));
    }
    Ok(stem.to_ascii_uppercase())
}

/// One vector reference layer held by a network.
#[derive(Clone, Debug, serde::Serialize)]
pub struct VectorLayerView {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub embedded: bool,
    pub source_path: Option<std::path::PathBuf>,
    pub feature_count: usize,
    pub load_error: Option<String>,
}

/// The vector reference layers of a network, in draw order.
pub fn vector_layer_views(mesh: &MeshNetwork) -> Vec<VectorLayerView> {
    mesh.config
        .vector_overlays
        .iter()
        .map(|layer| VectorLayerView {
            id: layer.id.clone(),
            name: layer.name.clone(),
            enabled: layer.enabled,
            embedded: matches!(
                layer.storage_mode,
                crate::vector_layers::VectorStorageMode::Embedded
            ),
            source_path: layer.source_path.clone(),
            feature_count: layer.features.len(),
            load_error: layer.load_error.clone(),
        })
        .collect()
}

/// Loads a KML, KMZ, GeoJSON or GPX file as a reference layer of the network.
///
/// `embed` stores the geometry inside the network file; otherwise the network references the
/// source file. Blocking file I/O: call on a worker.
pub fn import_vector_layer(
    session: &mut Session,
    path: &Path,
    embed: bool,
    cancel: &AtomicBool,
) -> Result<VectorLayerView, String> {
    // A relative reference would resolve against the network's folder on reload.
    let path = std::path::absolute(path).map_err(|error| error.to_string())?;
    let mut layer = crate::vector_layers::load_vector_file_cancellable(&path, cancel)?;
    if embed {
        layer.set_embedded(true)?;
    }
    session.mesh.config.vector_overlays.push(layer);
    vector_layer_views(&session.mesh)
        .pop()
        .ok_or_else(|| "the layer was not added".to_string())
}

/// Where an imported antenna pattern goes.
#[derive(Clone, Debug)]
pub enum AntennaTarget {
    Node(NodeId),
    /// A system profile, by id or name; every node inheriting from it uses the pattern.
    System(String),
}

/// What an antenna pattern import changed.
#[derive(Clone, Debug, serde::Serialize)]
pub struct AntennaImportOutcome {
    /// The pattern's own name, as the file declares it.
    pub pattern: String,
    pub assigned_to: String,
    pub cleared_links: bool,
}

/// Reads a measured antenna cut (CSV, MSI, PLN, ANT or ADF) and assigns it to a node or a
/// system profile. Blocking file I/O: call on a worker.
pub fn import_antenna_pattern(
    session: &mut Session,
    path: &Path,
    target: &AntennaTarget,
    cancel: &AtomicBool,
) -> Result<AntennaImportOutcome, String> {
    let pattern = crate::graph::antenna_pattern::import_pattern(path, cancel)?;
    let name = pattern.name.clone();
    let pattern = Some(std::sync::Arc::new(pattern));
    let assigned_to =
        match target {
            AntennaTarget::Node(id) => {
                let mut node = session
                    .mesh
                    .get_node(*id)
                    .cloned()
                    .ok_or_else(|| format!("no node {id} in this network"))?;
                node.antenna_pattern = pattern;
                session.mesh.update_node(*id, node);
                format!("node {id}")
            }
            AntennaTarget::System(reference) => {
                let id = resolve_system_in(&session.mesh, reference)?;
                session.mesh.materialize_builtin_system(&id);
                let mut system =
                    session.mesh.systems.get(&id).cloned().ok_or_else(|| {
                        format!("no system profile {reference:?} in this network")
                    })?;
                system.antenna_pattern = pattern;
                session.mesh.add_system(system);
                format!("system {id}")
            }
        };
    Ok(AntennaImportOutcome {
        pattern: name,
        assigned_to,
        cleared_links: invalidate_links(&mut session.mesh),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::headless::session::SessionStore;

    #[test]
    fn a_site_list_adds_once_and_reimport_is_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sites.txt");
        std::fs::write(&path, "Alpha,47.5,-122.25\nBravo,47.6,-122.35\n").unwrap();
        let store = SessionStore::new();
        let id = store.create(Some(915.0)).unwrap();
        store
            .with_mut(&id, |session| {
                let groups = ["Surveyed".to_string()];
                let first = import_site_list(session, &path, &groups).unwrap();
                assert_eq!((first.added_nodes, first.updated_nodes), (2, 0));
                let second = import_site_list(session, &path, &groups).unwrap();
                assert_eq!((second.added_nodes, second.unchanged_nodes), (0, 2));
                assert_eq!(session.mesh.groups.len(), 1);
                assert!(session.mesh.nodes().all(|node| node.groups.len() == 1));
            })
            .unwrap();
    }

    #[test]
    fn group_names_that_would_split_are_refused() {
        for bad in ["", "  ", "a;b", "a\nb"] {
            assert!(group_target(&[bad.to_string()]).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn source_nodes_keep_the_template_catalogs_only() {
        let mut template = MeshNetwork::new();
        template.frequency_mhz = 433.0;
        template.add_node(NodeProfile {
            id: 1,
            name: "Old".into(),
            ..Default::default()
        });
        template.resolve_import_group_target(&group_target(&["Kept".into()]).unwrap());
        let mesh = network_from_source_nodes(
            Some(&template),
            vec![NodeProfile {
                id: 2,
                name: "New".into(),
                ..Default::default()
            }],
            &["Kept".into()],
            None,
        )
        .unwrap();
        assert_eq!(mesh.frequency_mhz, 433.0);
        assert_eq!(mesh.groups.len(), 1);
        assert_eq!(
            mesh.nodes()
                .map(|node| node.name.as_str())
                .collect::<Vec<_>>(),
            ["New"]
        );
    }
}
