use super::{RidgeCastServer, invalid_request, session_id};
use crate::params::{
    ImportAntennaPatternParams, ImportNodeSourcesParams, ImportSiteListParams, ImportTerrainParams,
    ImportVectorLayerParams, OpenProjectBundleParams,
};
use ridgecast_engine::headless::import::{self, AntennaTarget};
use ridgecast_engine::node_sources::NodeImportFilters;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

/// The importer's marker for a role that is not imported.
const IGNORED_ROLE: &str = "IGNORE";

#[tool_router(router = import_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Import a legacy site list (name,latitude,longitude rows) into an open \
                       session. A name imported before is updated, not duplicated. Changes memory \
                       only."
    )]
    pub(super) async fn import_site_list(
        &self,
        Parameters(params): Parameters<ImportSiteListParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".txt", ".csv"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let groups = params.groups.unwrap_or_default();
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    import::import_site_list(session, &path, &groups)
                })?
        })
        .await
    }

    #[tool(
        description = "Fetch nodes from the online node sources (mesh map services) into a NEW \
                       unsaved session, as the desktop's online import does. The sources are the \
                       ones in the workspace's node_sources.json, or the built-in defaults. \
                       Without a region, area or radius filter every node is kept."
    )]
    pub(super) async fn import_node_sources(
        &self,
        Parameters(params): Parameters<ImportNodeSourcesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let area = params
            .area
            .as_ref()
            .map(|area| area.resolve())
            .transpose()
            .map_err(invalid_request)?;
        let near = match (params.near_lat, params.near_lon, params.radius_km) {
            (None, None, None) => None,
            (Some(lat), Some(lon), Some(radius))
                if (-90.0..=90.0).contains(&lat)
                    && (-180.0..=180.0).contains(&lon)
                    && radius > 0.0 =>
            {
                Some((lat, lon, radius))
            }
            _ => {
                return Err(invalid_request(
                    "near_lat, near_lon and a positive radius_km go together".into(),
                ));
            }
        };
        // The importer measures both filters from one rectangle.
        if area.is_some() && near.is_some() {
            return Err(invalid_request(
                "give either area or near_lat/near_lon/radius_km, not both".into(),
            ));
        }
        self.blocking_json(move |state| {
            let template = params
                .template_session_id
                .as_deref()
                .map(|raw| {
                    state
                        .sessions
                        .with(&session_id(raw), |session| session.mesh.clone())
                })
                .transpose()?;

            let mut sources = import::load_node_sources(state.engine.workspace())?;
            if let Some(names) = &params.sources {
                for name in names {
                    if !sources.iter().any(|source| &source.name == name) {
                        let known: Vec<&str> =
                            sources.iter().map(|source| source.name.as_str()).collect();
                        return Err(format!(
                            "no node source named {name:?}; configured: {}",
                            known.join(", ")
                        ));
                    }
                }
                sources.retain(|source| names.contains(&source.name));
                // Naming a source asks for it, whether or not it is switched on.
                for source in &mut sources {
                    source.enabled = true;
                }
            }

            let lookup = template
                .clone()
                .unwrap_or_else(ridgecast_engine::graph::routing::MeshNetwork::new);
            let role = |chosen: &Option<String>, omitted: &str| -> Result<String, String> {
                match chosen.as_deref().map(str::trim) {
                    None => Ok(omitted.to_string()),
                    Some("") => Ok(String::new()),
                    Some(name) if name.eq_ignore_ascii_case(IGNORED_ROLE) => {
                        Ok(IGNORED_ROLE.to_string())
                    }
                    Some(name) => {
                        ridgecast_engine::headless::session::resolve_system_in(&lookup, name)
                    }
                }
            };
            let filters = NodeImportFilters {
                regions: params.regions.clone().unwrap_or_default(),
                viewport: area.is_some(),
                distance: near.is_some(),
                distance_km: near.map_or(0.0, |(_, _, radius)| radius),
                keep_regionless: params.keep_regionless.unwrap_or(false),
                visible_bounds: area
                    .map(|area| (area.min_lon, area.min_lat, area.max_lon, area.max_lat))
                    .or(near.map(|(lat, lon, _)| (lon, lat, lon, lat))),
                system_repeater: role(&params.repeater_system, "")?,
                system_room: role(&params.room_system, IGNORED_ROLE)?,
                system_companion: role(&params.companion_system, IGNORED_ROLE)?,
                system_sensor: role(&params.sensor_system, IGNORED_ROLE)?,
            };

            let fetched = import::fetch_source_nodes(
                &state.engine,
                sources,
                filters,
                params.force_fetch.unwrap_or(false),
            )?;
            if fetched.nodes.is_empty() {
                return Err(format!(
                    "no nodes were imported ({} source(s) read, {} failed, {} skipped offline). {}",
                    fetched.loaded_sources,
                    fetched.failed_sources,
                    fetched.offline_sources,
                    fetched.log.join(" ")
                ));
            }
            let node_count = fetched.nodes.len();
            let mesh = import::network_from_source_nodes(
                template.as_ref(),
                fetched.nodes,
                &params.groups.unwrap_or_default(),
                params.frequency_mhz,
            )?;
            let id = state.sessions.create_from_mesh("online", mesh)?;
            let summary = state.sessions.with(&id, |session| session.summary())?;
            Ok(serde_json::json!({
                "session_id": id,
                "imported_nodes": node_count,
                "loaded_sources": fetched.loaded_sources,
                "failed_sources": fetched.failed_sources,
                "offline_sources": fetched.offline_sources,
                "log": fetched.log,
                "summary": summary,
            }))
        })
        .await
    }

    #[tool(
        description = "Add a KML, KMZ, GeoJSON or GPX file to a session as a vector reference \
                       layer: routes, areas and boundaries. Changes memory only."
    )]
    pub(super) async fn import_vector_layer(
        &self,
        Parameters(params): Parameters<ImportVectorLayerParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".kml", ".kmz", ".geojson", ".json", ".gpx"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    import::import_vector_layer(
                        session,
                        &path,
                        params.embed.unwrap_or(false),
                        &Default::default(),
                    )
                })?
        })
        .await
    }

    #[tool(
        description = "Copy a legacy SRTM .BIL terrain tile into the terrain cache. This writes \
                       to the cache shared with the desktop app, replacing any tile of the same \
                       name."
    )]
    pub(super) async fn import_legacy_terrain(
        &self,
        Parameters(params): Parameters<ImportTerrainParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".bil"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let tile = import::import_legacy_terrain(&state.engine, &path)?;
            Ok(serde_json::json!({ "imported_tile": tile }))
        })
        .await
    }

    #[tool(
        description = "Read a measured antenna pattern cut and give it to a node or a system \
                       profile. Stored links are cleared. Changes memory only."
    )]
    pub(super) async fn import_antenna_pattern(
        &self,
        Parameters(params): Parameters<ImportAntennaPatternParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".csv", ".msi", ".pln", ".ant", ".adf"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let target = match (&params.node, &params.system) {
                (Some(node), None) => AntennaTarget::Node(state.sessions.resolve_node(&id, node)?),
                (None, Some(system)) => AntennaTarget::System(system.clone()),
                _ => return Err("give exactly one of node or system".to_string()),
            };
            state.sessions.with_mut(&id, |session| {
                import::import_antenna_pattern(session, &path, &target, &Default::default())
            })?
        })
        .await
    }

    #[tool(
        description = "Extract a project bundle (.rcbundle) into a new directory and open its \
                       network as a session. Reports the modelling assumptions the bundle was \
                       made with."
    )]
    pub(super) async fn open_project_bundle(
        &self,
        Parameters(params): Parameters<OpenProjectBundleParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".rcbundle"])
            .map_err(invalid_request)?;
        let destination = self
            .state
            .allowed_dirs
            .check_directory_path(&params.destination_dir)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let bundle = ridgecast_engine::headless::project::extract_bundle(&path, &destination)?;
            let id = state.sessions.open(&bundle.network_path)?;
            let summary = state.sessions.with(&id, |session| session.summary())?;
            let adopted = params.adopt_assumptions.unwrap_or(false);
            let notes = if adopted {
                ridgecast_engine::headless::project::adopt_assumptions(
                    &state.engine,
                    &bundle.assumptions,
                )
            } else {
                vec![
                    "The bundle's assumptions are not in force, so results here may differ from \
                     the author's."
                        .to_string(),
                ]
            };
            Ok(serde_json::json!({
                "session_id": id,
                "network_path": bundle.network_path,
                "summary": summary,
                "assumptions": bundle.assumptions,
                "adopted_assumptions": adopted,
                "notes": notes,
            }))
        })
        .await
    }
}
