//! Versioned portable project archives. Caches and application preferences are excluded.
use crate::{
    engine::{propagation::PropagationSettings, terrain::TerrainManagerConfig},
    export_job::ExportControl,
    graph::routing::MeshState,
    shared_config::SiteFinderSettings,
    vector_layers::VectorStorageMode,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    io::{Read, Write},
    path::{Component, Path, PathBuf},
};

const VERSION: u32 = 1;
const MAX_ENTRIES: usize = 256;
const MAX_ENTRY_BYTES: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_BYTES: u64 = 256 * 1024 * 1024;

/// Running tally of entries and bytes admitted to an export, enforcing the same limits
/// `import_bundle` applies on extraction so a bundle we write is always one we can read.
#[derive(Default)]
struct BundleBudget {
    entries: usize,
    bytes: u64,
}
impl BundleBudget {
    fn add(&mut self, bytes: u64) -> Result<(), String> {
        let total = self
            .bytes
            .checked_add(bytes)
            .ok_or("Bundle size overflow.")?;
        if bytes > MAX_ENTRY_BYTES || total > MAX_TOTAL_BYTES || self.entries >= MAX_ENTRIES {
            return Err("Bundle exceeds 256 entries, 64 MiB per entry, or 256 MiB total; use fewer layers or smaller source crops.".into());
        }
        self.entries += 1;
        self.bytes = total;
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectAssumptions {
    #[serde(skip)]
    pub manifest_extensions: crate::schema::Extensions,
    pub propagation: PropagationSettings,
    pub site_finder: SiteFinderSettings,
    pub terrain: TerrainAssumptions,
    #[serde(default)]
    pub land_cover: crate::engine::landcover::LandCoverConfig,
}

/// Terrain model/source inputs, excluding download policy and cache preferences.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct TerrainAssumptions {
    pub local_dem_sources: Vec<crate::engine::local_raster::LocalRasterSource>,
    pub local_dem_first: bool,
    pub enable_3dep: bool,
    pub enable_3dep_s3_mirror: bool,
    pub us3dep_s3_mirrors: Vec<crate::engine::geodata_sources::MirrorEndpoint>,
    pub enable_gedtm30: bool,
    pub gedtm30_vertical_offset_m: f64,
    pub enable_glo30: bool,
    pub glo30_mirrors: Vec<crate::engine::geodata_sources::MirrorEndpoint>,
    pub enable_legacy_skadi_fallback: bool,
    pub three_dep_target_resolution_m: f64,
    pub three_dep_vertical_offset_m: f64,
    pub glo30_vertical_offset_m: f64,
    pub assume_missing_glo30_tiles_are_ocean: bool,
    pub fallback_elevation_m: f64,
}
impl Default for TerrainAssumptions {
    fn default() -> Self {
        Self::from_config(&TerrainManagerConfig::default())
    }
}
impl TerrainAssumptions {
    pub fn from_config(config: &TerrainManagerConfig) -> Self {
        Self {
            local_dem_sources: config.local_dem_sources.clone(),
            local_dem_first: config.local_dem_first,
            enable_3dep: config.enable_3dep,
            enable_3dep_s3_mirror: config.enable_3dep_s3_mirror,
            us3dep_s3_mirrors: config.us3dep_s3_mirrors.clone(),
            enable_gedtm30: config.enable_gedtm30,
            gedtm30_vertical_offset_m: config.gedtm30_vertical_offset_m,
            enable_glo30: config.enable_glo30,
            glo30_mirrors: config.glo30_mirrors.clone(),
            enable_legacy_skadi_fallback: config.enable_legacy_skadi_fallback,
            three_dep_target_resolution_m: config.three_dep_target_resolution_m,
            three_dep_vertical_offset_m: config.three_dep_vertical_offset_m,
            glo30_vertical_offset_m: config.glo30_vertical_offset_m,
            assume_missing_glo30_tiles_are_ocean: config.assume_missing_glo30_tiles_are_ocean,
            fallback_elevation_m: config.fallback_elevation_m,
        }
    }
}
impl ProjectAssumptions {
    /// Adopt model/source inputs while retaining operational/cache preferences.
    pub fn adopted_terrain(&self, current: &TerrainManagerConfig) -> TerrainManagerConfig {
        let mut adopted = current.clone();
        adopted.local_dem_sources = self.terrain.local_dem_sources.clone();
        adopted.local_dem_first = self.terrain.local_dem_first;
        adopted.enable_3dep = self.terrain.enable_3dep;
        adopted.enable_3dep_s3_mirror = self.terrain.enable_3dep_s3_mirror;
        adopted.us3dep_s3_mirrors = self.terrain.us3dep_s3_mirrors.clone();
        adopted.enable_gedtm30 = self.terrain.enable_gedtm30;
        adopted.gedtm30_vertical_offset_m = self.terrain.gedtm30_vertical_offset_m;
        adopted.enable_glo30 = self.terrain.enable_glo30;
        adopted.glo30_mirrors = self.terrain.glo30_mirrors.clone();
        adopted.enable_legacy_skadi_fallback = self.terrain.enable_legacy_skadi_fallback;
        adopted.three_dep_target_resolution_m = self.terrain.three_dep_target_resolution_m;
        adopted.three_dep_vertical_offset_m = self.terrain.three_dep_vertical_offset_m;
        adopted.glo30_vertical_offset_m = self.terrain.glo30_vertical_offset_m;
        adopted.assume_missing_glo30_tiles_are_ocean =
            self.terrain.assume_missing_glo30_tiles_are_ocean;
        adopted.fallback_elevation_m = self.terrain.fallback_elevation_m;
        adopted
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BundleManifest {
    #[serde(default)]
    pub schema_version: crate::schema::Version,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    pub version: u32,
    /// Archive path of the network file; only `network.json` is accepted.
    pub network: String,
    pub assumptions: ProjectAssumptions,
    /// Every non-manifest, non-network archive entry: vector layers (`layers/`) and local
    /// raster sources (`sources/`). Import requires this to match what the files reference.
    /// Named before rasters were bundled; the name is part of the manifest format, so it stays.
    pub referenced_layers: Vec<String>,
}
#[derive(Debug)]
pub struct ImportedBundle {
    pub network_path: PathBuf,
    pub assumptions: ProjectAssumptions,
}

/// Save a self-contained archive. Missing referenced layers fail the whole export.
/// Calculated links are dropped (they are recomputed), referenced layers and local rasters are
/// copied in under relative `layers/` and `sources/` names, and host paths are removed.
/// Does file I/O and verifies every raster, so run it on a worker. `control` supplies
/// cancellation and atomic publish; the destination is untouched on failure.
pub fn export_bundle(
    destination: &Path,
    state: &MeshState,
    assumptions: &ProjectAssumptions,
    control: &ExportControl,
) -> Result<(), String> {
    export_bundle_with_inventory(destination, state, assumptions, control, false)
}

/// Explicit consent applies to this archive only. Ordinary exports strip
/// inventory sources and external IDs, including when called outside the UI.
pub fn export_bundle_with_inventory(
    destination: &Path,
    state: &MeshState,
    assumptions: &ProjectAssumptions,
    control: &ExportControl,
    include_inventory: bool,
) -> Result<(), String> {
    if state.config.vector_overlays.len() > MAX_ENTRIES - 2 {
        return Err("Too many layers for a project bundle.".into());
    }
    let mut network = state.clone();
    if !include_inventory {
        for node in &mut network.nodes {
            control.check()?;
            node.external_key = None;
        }
    }
    network.links.clear();
    let mut sources = Vec::new();
    let mut budget = BundleBudget::default();
    for (index, layer) in network.config.vector_overlays.iter_mut().enumerate() {
        control.check()?;
        if let VectorStorageMode::ReferencedPath(path) = &layer.storage_mode {
            let path = layer.source_path.as_ref().unwrap_or(path).clone();
            let bytes = std::fs::metadata(&path)
                .map_err(|error| format!("Missing layer {}: {error}", path.display()))?
                .len();
            budget.add(bytes)?;
            let extension = path
                .extension()
                .and_then(|ext| ext.to_str())
                .unwrap_or("geojson");
            let entry = format!("layers/layer-{index}.{extension}");
            validate_entry(&entry)?;
            layer.storage_mode = VectorStorageMode::ReferencedPath(entry.clone().into());
            layer.source_path = Some(entry.clone().into());
            sources.push((entry, path));
        } else {
            // Embedded geometry is already portable. Do not publish host paths.
            layer.source_path = None;
        }
    }
    let mut portable_assumptions = assumptions.clone();
    let workspace_sources = network
        .config
        .coverage_workspace
        .iter_mut()
        .flat_map(|workspace| &mut workspace.land_cover.worldcover_sources);
    for source in local_sources_mut(&mut portable_assumptions)
        .into_iter()
        .chain(workspace_sources)
    {
        control.check()?;
        // Verify registered content, units and georeferencing before transporting it.
        crate::engine::local_raster::load_registered(source, control)?;
        let path = source.cached_path.clone();
        let bytes = std::fs::metadata(&path).map_err(|e| e.to_string())?.len();
        let entry = raster_entry(&source.sha256)?;
        source.cached_path = entry.clone().into();
        source.original_path = entry.clone().into();
        if !sources.iter().any(|(name, _)| name == &entry) {
            budget.add(bytes)?;
            sources.push((entry, path));
        }
    }
    let manifest = BundleManifest {
        schema_version: Default::default(),
        extensions: assumptions.manifest_extensions.clone(),
        version: VERSION,
        network: "network.json".into(),
        assumptions: portable_assumptions,
        referenced_layers: sources.iter().map(|(entry, _)| entry.clone()).collect(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest).map_err(|error| error.to_string())?;
    let network_bytes = crate::network_file::serialize_network_state(&network, true)?.into_bytes();
    budget.add(manifest_bytes.len() as u64)?;
    budget.add(network_bytes.len() as u64)?;
    control.publish(destination, |temporary| {
        let file = std::fs::File::create(temporary).map_err(|error| error.to_string())?;
        let mut archive = zip::ZipWriter::new(control.writer(file));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        for (name, bytes) in [
            ("manifest.json", &manifest_bytes),
            ("network.json", &network_bytes),
        ] {
            control.check()?;
            archive
                .start_file(name, options)
                .map_err(|error| error.to_string())?;
            archive
                .write_all(bytes)
                .map_err(|error| error.to_string())?;
        }
        let mut written_bytes = (manifest_bytes.len() + network_bytes.len()) as u64;
        for (entry, source) in &sources {
            control.check()?;
            archive
                .start_file(entry, options)
                .map_err(|error| error.to_string())?;
            let mut file = std::fs::File::open(source).map_err(|error| error.to_string())?;
            let mut copied = 0;
            let mut buffer = [0u8; 64 * 1024];
            loop {
                control.check()?;
                let count = file.read(&mut buffer).map_err(|error| error.to_string())?;
                if count == 0 {
                    break;
                }
                copied += count as u64;
                written_bytes = written_bytes
                    .checked_add(count as u64)
                    .ok_or("Bundle size overflow.")?;
                if copied > MAX_ENTRY_BYTES || written_bytes > MAX_TOTAL_BYTES {
                    return Err("Source data grew beyond the archive limit while exporting.".into());
                }
                archive
                    .write_all(&buffer[..count])
                    .map_err(|error| error.to_string())?;
            }
        }
        archive.finish().map_err(|error| error.to_string())?;
        control.check()
    })
}

/// Every local raster source that a bundle must carry: terrain DEMs, WorldCover, and the
/// DSM/DTM/derived rasters of local ITM surface pairs.
fn local_sources_mut(
    assumptions: &mut ProjectAssumptions,
) -> Vec<&mut crate::engine::local_raster::LocalRasterSource> {
    let mut sources: Vec<_> = assumptions.terrain.local_dem_sources.iter_mut().collect();
    sources.extend(assumptions.land_cover.worldcover_sources.iter_mut());
    for pair in &mut assumptions.propagation.itm_dsm.local_surfaces {
        sources.push(&mut pair.dsm);
        sources.push(&mut pair.dtm);
        if let Some(derived) = &mut pair.derived {
            sources.push(derived);
        }
    }
    sources
}

pub(crate) fn raster_entry(sha256: &str) -> Result<String, String> {
    if sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("Invalid bundle raster digest.".into());
    }
    Ok(format!("sources/{sha256}.tif"))
}
/// Accepts only plain forward-slash relative paths and returns them as a `PathBuf`. Rejects
/// absolute paths, `..`, backslashes, drive colons, and Windows-reserved device names or
/// trailing dots/spaces, so an archive from another OS cannot escape or alias on this one.
fn validate_entry(name: &str) -> Result<PathBuf, String> {
    if name.is_empty() || name.contains(['\\', ':']) || name.starts_with('/') {
        return Err(format!("Unsafe bundle entry: {name}"));
    }
    let path = PathBuf::from(name);
    if path
        .components()
        .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(format!("Unsafe bundle entry: {name}"));
    }
    for segment in name.split('/') {
        let base = segment
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if segment.is_empty()
            || segment.chars().any(char::is_control)
            || segment.ends_with(['.', ' '])
            || matches!(base.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || ((base.starts_with("COM") || base.starts_with("LPT"))
                && base.len() == 4
                && base.as_bytes()[3].is_ascii_digit())
        {
            return Err(format!("Unsafe bundle entry: {name}"));
        }
    }
    Ok(path)
}

/// Extract into a newly named explicit destination. Validate the entire project
/// before publishing the directory, and never overwrite an existing project.
/// The archive is untrusted: entry count, sizes, names, duplicates, and manifest consistency
/// are all checked while extracting into a sibling temp directory, which is renamed into place
/// only at the end. Does heavy file I/O, so run it on a worker.
pub fn import_bundle(
    archive_path: &Path,
    destination: &Path,
    control: &ExportControl,
) -> Result<ImportedBundle, String> {
    control.check()?;
    if destination.exists() {
        return Err("The bundle destination already exists. Choose a new directory.".into());
    }
    let parent = destination.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let stage = tempfile::Builder::new()
        .prefix(".ridgecast-bundle-")
        .tempdir_in(parent)
        .map_err(|error| error.to_string())?;
    let file = std::fs::File::open(archive_path).map_err(|error| error.to_string())?;
    let mut archive = crate::archive::open(file, MAX_TOTAL_BYTES + 16 * 1024 * 1024, MAX_ENTRIES)
        .map_err(|error| error.to_string())?;
    let mut seen = HashSet::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        control.check()?;
        let mut entry = archive.by_index(index).map_err(|error| error.to_string())?;
        let relative = validate_entry(entry.name())?;
        if entry.is_dir()
            || entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err("Directories and symlinks are not supported in project bundles.".into());
        }
        // Case-insensitive filesystems must not permit duplicate aliases.
        if !seen.insert(entry.name().to_ascii_lowercase()) {
            return Err("Bundle has duplicate entries.".into());
        }
        total = total
            .checked_add(entry.size())
            .ok_or("Bundle size overflow")?;
        if entry.size() > MAX_ENTRY_BYTES || total > MAX_TOTAL_BYTES {
            return Err("Bundle exceeds the extraction limits.".into());
        }
        let output = stage.path().join(relative);
        if let Some(parent) = output.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let file = std::fs::File::create_new(output).map_err(|error| error.to_string())?;
        let mut writer = control.writer(file);
        let expected = entry.size();
        let copied = std::io::copy(&mut entry.by_ref().take(expected + 1), &mut writer)
            .map_err(|error| error.to_string())?;
        if copied > MAX_ENTRY_BYTES || copied != entry.size() {
            return Err("Invalid bundle entry size.".into());
        }
    }
    let mut manifest: BundleManifest = serde_json::from_slice(
        &std::fs::read(stage.path().join("manifest.json")).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())?;
    if manifest.version != VERSION {
        return Err(format!(
            "Unsupported project bundle version {}.",
            manifest.version
        ));
    }
    if manifest.network != "network.json" {
        return Err("Unsupported bundle network path.".into());
    }
    for source in local_sources_mut(&mut manifest.assumptions) {
        let entry = source
            .cached_path
            .to_str()
            .ok_or("Invalid local source reference")?
            .to_owned();
        validate_entry(&entry)?;
        if !seen.contains(&entry.to_ascii_lowercase()) {
            return Err(format!("Bundle is missing local source {entry}"));
        }
        source.cached_path = stage.path().join(&entry);
        source.original_path = source.cached_path.clone();
        crate::engine::local_raster::load_registered(source, control)?;
        source.cached_path = destination.join(&entry);
        source.original_path = source.cached_path.clone();
    }
    let native_path = stage.path().join(&manifest.network);
    let content = std::fs::read_to_string(&native_path).map_err(|error| error.to_string())?;
    let (unresolved, _) = crate::network_file::deserialize_network_state(&content, true)?;
    let mut references = HashSet::new();
    if let Some(workspace) = &unresolved.config.coverage_workspace {
        let mut legacy_paths = false;
        let mut relocated = workspace.land_cover.worldcover_sources.clone();
        for source in &mut relocated {
            control.check()?;
            // Early version-1 bundles left the exporter's absolute paths here.
            // Recover by content identity, without opening either supplied path.
            let entry = raster_entry(&source.sha256)?;
            if !seen.contains(&entry.to_ascii_lowercase()) {
                return Err(format!("Bundle is missing workspace raster {entry}."));
            }
            legacy_paths |= source.cached_path != Path::new(&entry)
                || source.original_path != Path::new(&entry);
            source.cached_path = stage.path().join(&entry);
            source.original_path = source.cached_path.clone();
            crate::engine::local_raster::load_registered(source, control)?;
            source.cached_path = PathBuf::from(&entry);
            source.original_path = source.cached_path.clone();
            references.insert(entry);
        }
        if legacy_paths {
            // Preserve other native fields (including optional data from newer writers).
            let mut native: serde_json::Value =
                serde_json::from_str(&content).map_err(|e| e.to_string())?;
            native["config"]["coverage_workspace"]["land_cover"]["worldcover_sources"] =
                serde_json::to_value(relocated).map_err(|e| e.to_string())?;
            let bytes = serde_json::to_vec(&native).map_err(|e| e.to_string())?;
            std::fs::write(&native_path, bytes).map_err(|e| e.to_string())?;
        }
    }
    // Validate paths before any referenced source can be read, including host
    // absolute paths supplied by an untrusted network inside the archive.
    for layer in &unresolved.config.vector_overlays {
        if let VectorStorageMode::ReferencedPath(reference) = &layer.storage_mode {
            let name = reference.to_str().ok_or("Invalid bundle reference path")?;
            validate_entry(name)?;
            if !seen.contains(&name.to_ascii_lowercase()) {
                return Err(format!("Bundle is missing layer {name}."));
            }
        }
    }
    control.check()?;
    let (mesh, _) = crate::network_file::read_network_file(&native_path)?;
    for source in local_sources_mut(&mut manifest.assumptions) {
        references.insert(
            source
                .cached_path
                .strip_prefix(destination)
                .map_err(|_| "Local source escaped bundle destination")?
                .to_string_lossy()
                .replace('\\', "/"),
        );
    }

    for layer in &mesh.config.vector_overlays {
        if let VectorStorageMode::ReferencedPath(path) = &layer.storage_mode {
            let relative = path
                .strip_prefix(stage.path())
                .map_err(|_| "Bundle layer reference escapes the project directory.")?;
            let name = relative.to_string_lossy().replace('\\', "/");
            validate_entry(&name)?;
            if layer.load_error.is_some() {
                return Err(format!(
                    "Invalid referenced layer {}: {}",
                    layer.name,
                    layer.load_error.as_deref().unwrap_or("unknown error")
                ));
            }
            references.insert(name);
        }
    }
    let declared: HashSet<_> = manifest.referenced_layers.iter().cloned().collect();
    if references != declared {
        return Err("Bundle manifest does not match its referenced layers.".into());
    }
    // The native file retains relative references, so renaming the staging
    // directory never embeds its temporary path in the imported project.
    control.check()?;
    std::fs::rename(stage.path(), destination).map_err(|error| error.to_string())?;
    manifest.assumptions.manifest_extensions = manifest.extensions;
    Ok(ImportedBundle {
        network_path: destination.join(manifest.network),
        assumptions: manifest.assumptions,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn assumptions() -> ProjectAssumptions {
        ProjectAssumptions {
            manifest_extensions: Default::default(),
            propagation: Default::default(),
            site_finder: Default::default(),
            terrain: Default::default(),
            land_cover: Default::default(),
        }
    }
    #[test]
    fn inventory_bundle_requires_explicit_sharing() {
        use crate::graph::{inventory::ExternalKey, models::NodeProfile, routing::MeshNetwork};
        let mut mesh = MeshNetwork::new();
        let node = NodeProfile {
            id: 10,
            external_key: Some(ExternalKey {
                source: "SECRET-SOURCE".into(),
                value: "SECRET-ID".into(),
            }),
            ..Default::default()
        };
        mesh.add_node(node.clone());
        let directory = tempfile::tempdir().unwrap();
        let control = ExportControl::default();
        let state = mesh.to_state();
        for include in [false, true] {
            let path = directory.path().join(format!("{include}.rcbundle"));
            if include {
                export_bundle_with_inventory(&path, &state, &assumptions(), &control, true)
                    .unwrap();
            } else {
                export_bundle(&path, &state, &assumptions(), &control).unwrap();
            }
            let imported =
                import_bundle(&path, &directory.path().join(include.to_string()), &control)
                    .unwrap();
            let payload = std::fs::read_to_string(&imported.network_path).unwrap();
            for key in ["SECRET-SOURCE", "SECRET-ID"] {
                assert_eq!(payload.contains(key), include);
            }
            let (loaded, _) =
                crate::network_file::read_network_file(&imported.network_path).unwrap();
            assert_eq!(loaded.get_node(10).unwrap().external_key.is_some(), include);
        }
        let proposal = crate::analysis::alternative::SiteEdit::Add {
            node: Box::new(node),
        };
        assert!(
            !serde_json::to_string(&proposal)
                .unwrap()
                .contains("SECRET-")
        );
        assert!(state.nodes[0].external_key.is_some());
    }

    #[test]
    fn alternative_bundle_keeps_authored_option_in_relocated_network() {
        use crate::analysis::alternative::{AlternativeV1, membership, preview_apply};
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 7,
            ..Default::default()
        });
        let edits = membership(&mesh, &[7], &[]).unwrap();
        let option = AlternativeV1::new(&mesh, "Without hill".into(), edits, &|| false).unwrap();
        mesh.config.alternatives = vec![option.clone()].into();
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("alternatives.rcbundle");
        let control = ExportControl::default();
        export_bundle(&archive, &mesh.to_state(), &assumptions(), &control).unwrap();
        let imported = import_bundle(&archive, &directory.path().join("new"), &control).unwrap();
        let (reopened, _) = crate::network_file::read_network_file(&imported.network_path).unwrap();
        assert_eq!(reopened.config.alternatives[0], option);
        assert!(preview_apply(&reopened, &option).is_ok());
    }

    #[test]
    fn library_bundle_excludes_calculated_links_without_mutating_authored_input() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Authored A".into(),
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            name: "Authored B".into(),
            ..Default::default()
        });
        mesh.add_link(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.,
            snr_db: 10.,
            rsl_dbm: -90.,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let state = mesh.to_state();
        assert_eq!(state.links.len(), 1);
        let directory = tempfile::tempdir().unwrap();
        let archive = directory.path().join("authored.rcbundle");
        let control = ExportControl::default();
        export_bundle(&archive, &state, &assumptions(), &control).unwrap();
        let imported =
            import_bundle(&archive, &directory.path().join("relocated"), &control).unwrap();
        let (reopened, _) = crate::network_file::read_network_file(&imported.network_path).unwrap();
        assert!(reopened.links().next().is_none());
        assert_eq!(reopened.nodes().count(), 2);
        assert!(reopened.nodes().any(|node| node.name == "Authored A"));
        assert_eq!(state.links.len(), 1);
    }
    #[test]
    fn bundle_relocation_preserves_layers_and_excludes_preferences() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state
            .config
            .vector_overlays
            .push(crate::vector_layers::load_vector_file(&source).unwrap());
        let archive = root.path().join("project.rcbundle");
        export_bundle(&archive, &state, &assumptions(), &ExportControl::default()).unwrap();
        std::fs::remove_file(source).unwrap();
        let imported = import_bundle(
            &archive,
            &root.path().join("relocated"),
            &ExportControl::default(),
        )
        .unwrap();
        let (loaded, _) = crate::network_file::read_network_file(&imported.network_path).unwrap();
        assert_eq!(loaded.config.vector_overlays[0].features.len(), 1);
        assert!(loaded.config.vector_overlays[0].load_error.is_none());
        let current = TerrainManagerConfig {
            downloads_offline: true,
            tile_cache_budget_mb: 123,
            ..Default::default()
        };
        let adopted = imported.assumptions.adopted_terrain(&current);
        assert!(adopted.downloads_offline);
        assert_eq!(adopted.tile_cache_budget_mb, 123);
    }
    #[test]
    fn bundle_relocation_restores_content_addressed_dem_and_survey_sources() {
        use crate::engine::local_raster::{
            RasterRole, import, import_surface_pair, load_registered,
        };
        use tiff::{
            encoder::{TiffEncoder, colortype::Gray32Float},
            tags::Tag,
        };
        let root = tempfile::tempdir().unwrap();
        let raster = |path: &Path, values: &[f32]| {
            let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(2, 2).unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., -123., 48., 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                    ][..],
                )
                .unwrap();
            image.write_data(values).unwrap();
        };
        let ground_path = root.path().join("ground.tif");
        let surface_path = root.path().join("surface.tif");
        let cover_path = root.path().join("cover.tif");
        raster(&ground_path, &[10., 20., 30., 40.]);
        raster(&surface_path, &[15., 20., 25., 48.]);
        raster(&cover_path, &[2., 10., 253., 11.]);
        let control = ExportControl::default();
        let cache = root.path().join("old-cache");
        let dem = import(
            &ground_path,
            &cache,
            RasterRole::BareEarthDem,
            "metres",
            "survey datum",
            &control,
        )
        .unwrap();
        let pair = import_surface_pair(
            &surface_path,
            &ground_path,
            &cache,
            "metres",
            "survey datum",
            &control,
        )
        .unwrap();
        let mut inputs = assumptions();
        inputs.terrain.local_dem_sources.push(dem.source.clone());
        inputs.land_cover.worldcover_sources.push(
            import(
                &cover_path,
                &cache,
                RasterRole::ClcplusBackbone2023,
                "categorical",
                "CLCplus Backbone 2023",
                &control,
            )
            .unwrap()
            .source,
        );
        inputs.propagation.itm_dsm.local_surfaces.push(pair);
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.config.coverage_workspace = Some(crate::coverage_workspace::CoverageWorkspace {
            land_cover: inputs.land_cover.clone(),
            ..Default::default()
        });
        let archive = root.path().join("survey.rcbundle");
        export_bundle(&archive, &state, &inputs, &control).unwrap();
        // Build an early v1 archive with the same rasters but the original host
        // paths still embedded in its native coverage workspace.
        let legacy_archive = root.path().join("legacy.rcbundle");
        let mut current = zip::ZipArchive::new(std::fs::File::open(&archive).unwrap()).unwrap();
        let mut legacy = zip::ZipWriter::new(std::fs::File::create(&legacy_archive).unwrap());
        for i in 0..current.len() {
            let mut file = current.by_index(i).unwrap();
            if file.name() == "network.json" {
                let portable: MeshState = serde_json::from_reader(&mut file).unwrap();
                let cover = &portable
                    .config
                    .coverage_workspace
                    .unwrap()
                    .land_cover
                    .worldcover_sources[0];
                assert_eq!(
                    cover.cached_path,
                    Path::new(&raster_entry(&cover.sha256).unwrap())
                );
                assert_eq!(cover.original_path, cover.cached_path);
                legacy
                    .start_file("network.json", zip::write::SimpleFileOptions::default())
                    .unwrap();
                serde_json::to_writer(&mut legacy, &state).unwrap();
            } else {
                legacy.raw_copy_file(file).unwrap();
            }
        }
        legacy.finish().unwrap();
        // Every original source disappears; only the exported archive remains usable.
        std::fs::remove_dir_all(&cache).unwrap();
        std::fs::remove_file(ground_path).unwrap();
        std::fs::remove_file(surface_path).unwrap();
        std::fs::remove_file(cover_path).unwrap();
        let legacy = import_bundle(&legacy_archive, &root.path().join("v1"), &control).unwrap();
        let (legacy_mesh, _) =
            crate::network_file::read_network_file(&legacy.network_path).unwrap();
        let workspace = legacy_mesh.config.coverage_workspace.unwrap();
        assert_eq!(
            workspace.land_cover.worldcover_sources[0].cached_path,
            legacy.assumptions.land_cover.worldcover_sources[0].cached_path
        );
        let destination = root.path().join("relocated");
        let imported = import_bundle(&archive, &destination, &control).unwrap();
        // A project can be opened through a noncanonical directory (e.g. a
        // symlinked temp root or a Windows short name). Exercise that on all hosts.
        let via_alias = destination.join("sources").join("..").join("network.json");
        let (aliased, _) = crate::network_file::read_network_file(&via_alias).unwrap();
        let elsewhere = crate::network_file::state_for_project_path(
            &aliased.to_state(),
            &root.path().join("other.json"),
        );
        let external = &elsewhere
            .config
            .coverage_workspace
            .unwrap()
            .land_cover
            .worldcover_sources[0];
        assert_eq!(
            external.cached_path,
            destination
                .join("sources")
                .join("..")
                .join(raster_entry(&external.sha256).unwrap())
        );
        let portable = crate::network_file::state_for_project_path(&aliased.to_state(), &via_alias);
        let workspace = portable.config.coverage_workspace.unwrap();
        let source = &workspace.land_cover.worldcover_sources[0];
        assert_eq!(
            source.cached_path,
            Path::new(&raster_entry(&source.sha256).unwrap())
        );
        assert_eq!(source.original_path, source.cached_path);
        let (reopened, _) = crate::network_file::read_network_file(&imported.network_path).unwrap();
        let resaved = crate::network_file::state_for_project_path(
            &reopened.to_state(),
            &imported.network_path,
        );
        let resaved_cover = &resaved
            .config
            .coverage_workspace
            .unwrap()
            .land_cover
            .worldcover_sources[0];
        assert!(resaved_cover.cached_path.is_relative());
        let workspace = reopened.config.coverage_workspace.unwrap();
        let reopened_cover = &workspace.land_cover.worldcover_sources[0];
        assert_eq!(
            reopened_cover.cached_path,
            imported.assumptions.land_cover.worldcover_sources[0].cached_path
        );
        assert_eq!(
            load_registered(reopened_cover, &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(2.)
        );
        let cover = &imported.assumptions.land_cover.worldcover_sources[0];
        assert_eq!(cover.role, RasterRole::ClcplusBackbone2023);
        assert!(cover.cached_path.starts_with(&destination));
        assert_eq!(
            load_registered(cover, &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(2.)
        );
        let source = &imported.assumptions.terrain.local_dem_sources[0];
        assert!(source.cached_path.starts_with(&destination));
        assert_eq!(
            load_registered(source, &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(10.)
        );
        let survey = &imported.assumptions.propagation.itm_dsm.local_surfaces[0];
        assert_eq!(
            load_registered(survey.derived.as_ref().unwrap(), &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(5.)
        );
        assert_eq!(
            load_registered(&survey.dtm, &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(10.)
        );
        assert_eq!(
            load_registered(&survey.dsm, &control)
                .unwrap()
                .nearest(47.95, -122.95),
            Some(15.)
        );
    }
    #[test]
    fn unsafe_entries_are_rejected_on_windows_and_unix() {
        for name in [
            "../outside",
            "/outside",
            "C:/outside",
            "folder\\outside",
            "folder/../outside",
        ] {
            assert!(validate_entry(name).is_err(), "{name}");
        }
        assert!(validate_entry("layers/a.geojson").is_ok());
    }
    #[test]
    fn canceled_import_leaves_no_destination() {
        let root = tempfile::tempdir().unwrap();
        let control = ExportControl::default();
        control.cancel();
        let destination = root.path().join("never-created");
        assert!(import_bundle(&root.path().join("missing"), &destination, &control).is_err());
        assert!(!destination.exists());
    }

    #[test]
    fn missing_layer_export_keeps_previous_archive() {
        let root = tempfile::tempdir().unwrap();
        let destination = root.path().join("project.rcbundle");
        std::fs::write(&destination, b"previous bundle").unwrap();
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state
            .config
            .vector_overlays
            .push(crate::vector_layers::VectorOverlay {
                storage_mode: VectorStorageMode::ReferencedPath(
                    root.path().join("missing.geojson"),
                ),
                ..Default::default()
            });
        assert!(
            export_bundle(
                &destination,
                &state,
                &assumptions(),
                &ExportControl::default()
            )
            .is_err()
        );
        assert_eq!(std::fs::read(destination).unwrap(), b"previous bundle");
    }

    #[test]
    fn invalid_paths_and_forged_size_claims_are_never_published() {
        for path in [
            "//share",
            "c:/con",
            "aux.txt",
            "/tmp/a",
            "a/../b",
            "a//b",
            "bad\0name",
            "data/COM1.csv",
        ] {
            assert!(validate_entry(path).is_err(), "{path:?}");
        }
        let root = tempfile::tempdir().unwrap();
        let input = root.path().join("bomb.rcbundle");
        let destination = root.path().join("out");
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer
            .start_file(
                "manifest.json",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .unwrap();
        writer.write_all(&vec![0; 65536]).unwrap();
        let bytes = writer.finish().unwrap().into_inner();
        let at = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap() + 24;
        for claim in [1, MAX_ENTRY_BYTES as u32 + 1] {
            let mut forged = bytes.clone();
            forged[at..at + 4].copy_from_slice(&claim.to_le_bytes());
            std::fs::write(&input, forged).unwrap();
            assert!(import_bundle(&input, &destination, &ExportControl::default()).is_err());
            assert!(!destination.exists());
        }
    }

    #[test]
    fn import_rejects_traversal_and_unsupported_versions_without_publishing() {
        let root = tempfile::tempdir().unwrap();
        for (case, entry) in [("traversal", "../outside"), ("version", "manifest.json")] {
            let archive_path = root.path().join(format!("{case}.rcbundle"));
            let file = std::fs::File::create(&archive_path).unwrap();
            let mut archive = zip::ZipWriter::new(file);
            archive
                .start_file(entry, zip::write::SimpleFileOptions::default())
                .unwrap();
            if case == "version" {
                let manifest = BundleManifest {
                    schema_version: Default::default(),
                    extensions: Default::default(),
                    version: VERSION + 1,
                    network: "network.json".into(),
                    assumptions: assumptions(),
                    referenced_layers: Vec::new(),
                };
                archive
                    .write_all(&serde_json::to_vec(&manifest).unwrap())
                    .unwrap();
            } else {
                archive.write_all(b"malicious").unwrap();
            }
            archive.finish().unwrap();
            let destination = root.path().join(case);
            assert!(import_bundle(&archive_path, &destination, &ExportControl::default()).is_err());
            assert!(!destination.exists());
        }
        assert!(!root.path().join("outside").exists());
    }

    #[test]
    fn manifest_versions_and_extensions() {
        let mut value = serde_json::json!({"version":1,"network":"network.json","assumptions":assumptions(),"referenced_layers":[],"new_field":"extra"});
        let legacy: BundleManifest = serde_json::from_value(value.clone()).unwrap();
        let upgraded = serde_json::to_value(legacy).unwrap();
        assert_eq!(upgraded["schema_version"], "1.0");
        assert_eq!(upgraded["new_field"], "extra");
        value["schema_version"] = serde_json::json!("99.0");
        assert!(serde_json::from_value::<BundleManifest>(value).is_err());
    }
    #[test]
    fn archive_terrain_manifest_omits_operational_preferences() {
        let serialized = serde_json::to_value(assumptions()).unwrap();
        for name in [
            "downloads_offline",
            "tile_cache_budget_mb",
            "max_concurrent_downloads",
            "request_timeout_seconds",
        ] {
            assert!(serialized["terrain"].get(name).is_none());
        }
    }
    #[test]
    fn bundle_inventory_bounds_include_native_manifest_and_unique_sources() {
        let mut budget = BundleBudget::default();
        for _ in 0..MAX_ENTRIES - 2 {
            budget.add(1).unwrap();
        }
        budget.add(1).unwrap();
        budget.add(1).unwrap();
        assert!(budget.add(1).is_err());
        let mut budget = BundleBudget::default();
        for _ in 0..4 {
            budget.add(MAX_ENTRY_BYTES).unwrap();
        }
        assert!(budget.add(1).is_err());
        let mut budget = BundleBudget::default();
        for _ in 0..3 {
            budget.add(MAX_ENTRY_BYTES).unwrap();
        }
        budget.add(MAX_ENTRY_BYTES - 2).unwrap();
        budget.add(1).unwrap();
        budget.add(1).unwrap();
        assert_eq!(budget.bytes, MAX_TOTAL_BYTES);
    }
    #[test]
    fn maximum_entry_bundle_roundtrips_and_next_entry_preserves_destination() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("point.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let layer = crate::vector_layers::load_vector_file(&source).unwrap();
        let mut state = crate::graph::routing::MeshNetwork::new().to_state();
        state.config.vector_overlays = vec![layer.clone(); MAX_ENTRIES - 2];
        let archive = root.path().join("maximum.rcbundle");
        let control = ExportControl::default();
        export_bundle(&archive, &state, &assumptions(), &control).unwrap();
        assert_eq!(
            zip::ZipArchive::new(std::fs::File::open(&archive).unwrap())
                .unwrap()
                .len(),
            MAX_ENTRIES
        );
        let opened = import_bundle(&archive, &root.path().join("opened"), &control).unwrap();
        let (loaded, _) = crate::network_file::read_network_file(&opened.network_path).unwrap();
        assert_eq!(loaded.config.vector_overlays.len(), MAX_ENTRIES - 2);
        let previous = std::fs::read(&archive).unwrap();
        state.config.vector_overlays.push(layer);
        assert!(export_bundle(&archive, &state, &assumptions(), &control).is_err());
        assert_eq!(std::fs::read(archive).unwrap(), previous);
    }
}
