//! Project bundles (`.rcbundle`): a network, its layers and the assumptions behind its results.

use super::engine::Engine;
use super::session::Session;
use crate::export_job::ExportControl;
use crate::project_bundle::{ImportedBundle, ProjectAssumptions, TerrainAssumptions};
use std::path::Path;

/// Writes the session and this engine's modelling assumptions as a project bundle.
///
/// Site Finder settings come from the saved preference file, or its defaults. Inventory IDs are
/// left out unless `include_inventory` is set. Blocking I/O: call on a worker.
pub fn export_bundle(
    engine: &Engine,
    session: &Session,
    destination: &Path,
    include_inventory: bool,
    overwrite: bool,
) -> Result<(), String> {
    if !overwrite && destination.symlink_metadata().is_ok() {
        return Err(format!(
            "{} already exists. Pass overwrite: true to replace it.",
            destination.display()
        ));
    }
    let assumptions = ProjectAssumptions {
        manifest_extensions: session.mesh.config.manifest_extensions.clone(),
        propagation: engine.propagation(),
        site_finder: crate::shared_config::load_site_finder_settings()
            .map_err(|error| format!("Could not read Site Finder settings: {error}"))?
            .unwrap_or_default(),
        terrain: TerrainAssumptions::from_config(&engine.terrain().config()),
        land_cover: engine.land_cover_config(),
    };
    crate::project_bundle::export_bundle_with_inventory(
        destination,
        &session.mesh.to_state(),
        &assumptions,
        &ExportControl::default(),
        include_inventory,
    )
}

/// Extracts a bundle into `destination`, which must not exist yet. Blocking I/O: call on a
/// worker, then open [`ImportedBundle::network_path`].
pub fn extract_bundle(archive: &Path, destination: &Path) -> Result<ImportedBundle, String> {
    crate::project_bundle::import_bundle(archive, destination, &ExportControl::default())
}

/// Puts a bundle's propagation, clutter and terrain model inputs into force on this engine.
///
/// Nothing is saved to preference files. Download mirrors keep their current values, so a
/// bundle from someone else cannot choose where this machine downloads from. Returns the
/// warnings a caller should show.
pub fn adopt_assumptions(engine: &Engine, assumptions: &ProjectAssumptions) -> Vec<String> {
    let mut notes = Vec::new();
    let (propagation, recovered) = assumptions.propagation.clone().restored_for_desktop();
    if recovered {
        notes.push(
            "The bundle's complete P.1812 inputs are not usable here; ITM is in force instead."
                .to_string(),
        );
    }
    engine.with_propagation(propagation.clone(), || ());
    engine.set_land_cover_config(assumptions.land_cover.clone());
    let current = engine.terrain().config();
    let mut terrain = assumptions.adopted_terrain(&current);
    terrain.us3dep_s3_mirrors = current.us3dep_s3_mirrors.clone();
    terrain.glo30_mirrors = current.glo30_mirrors.clone();
    engine.terrain().update_config(terrain);
    let control = ExportControl::default();
    notes.extend(engine.terrain().restore_local_sources(&control));
    notes.extend(crate::engine::local_raster::restore_surfaces(
        &propagation.itm_dsm.local_surfaces,
        &control,
    ));
    if let Err(error) = engine
        .land_cover()
        .configure_worldcover(&assumptions.land_cover.worldcover_sources, &control)
    {
        notes.push(format!(
            "Registered WorldCover sources unavailable: {error}"
        ));
    }
    notes.push(
        "Download mirrors and Site Finder settings in the bundle were not applied.".to_string(),
    );
    notes
}
