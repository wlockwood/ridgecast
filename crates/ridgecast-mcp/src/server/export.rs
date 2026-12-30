use super::{RidgeCastServer, coverage_id, invalid_request, session_id};
use crate::params::{
    ExportChirpParams, ExportCoverageGapsParams, ExportCoverageParams, ExportGeoJsonLinkParams,
    ExportGisParams, ExportLinksCsvParams, ExportProjectBundleParams,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = export_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Write a network, and optionally a coverage result, as GIS files: KML or \
                       KMZ for Google Earth, GeoJSON for web tools, GeoTIFF for a coverage \
                       raster. This is how an analysis leaves the conversation in a form someone \
                       else can open. Refuses to replace existing files unless told to. For a \
                       map picture or web page, use export_coverage."
    )]
    pub(super) async fn export_gis(
        &self,
        Parameters(params): Parameters<ExportGisParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let output_dir = self
            .state
            .allowed_dirs
            .check_directory_path(&params.output_dir)
            .map_err(invalid_request)?;
        crate::paths::check_forbidden_path_patterns(&params.base_filename)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let mut request =
                ridgecast_engine::headless::ExportRequest::new(output_dir, params.base_filename.clone());
            // Naming any format replaces the GeoJSON default rather than adding to
            // it, so asking for KML alone does not also write GeoJSON.
            let named = [params.kml, params.kmz, params.geojson, params.geotiff]
                .iter()
                .any(|flag| flag.is_some());
            request.formats = ridgecast_engine::headless::Formats {
                kml: params.kml.unwrap_or(false),
                kmz: params.kmz.unwrap_or(false),
                geojson: params.geojson.unwrap_or(!named),
                geotiff: params.geotiff.unwrap_or(false),
            };
            request.geotiff_mode = match params.geotiff_mode.as_deref().unwrap_or("colors") {
                "colors" | "colours" => ridgecast_engine::gis_export::GeoTiffRasterMode::ColorCategories,
                "snr_db" => ridgecast_engine::gis_export::GeoTiffRasterMode::SnrDb,
                "rx_power_dbm" => return Err("Received-power GeoTIFF export is unavailable. Use snr_db for retained fade margins.".into()),
                other => {
                    return Err(format!(
                        "unknown geotiff_mode {other:?}; expected colors or snr_db"
                    ));
                }
            };
            request.overwrite = params.overwrite.unwrap_or(false);
            request.include_vector_overlays = params.include_vector_layers.unwrap_or(false);
            if let Some(references) = &params.only_nodes {
                let mut selected = std::collections::HashSet::new();
                for reference in references {
                    selected.insert(state.sessions.resolve_node(&id, reference)?);
                }
                request.only_nodes = Some(selected);
            }

            let coverage = params
                .coverage_id
                .as_deref()
                .map(|raw| state.coverage.get(&coverage_id(raw)))
                .transpose()?;

            state.allowed_dirs.check_export_paths(
                &request.output_dir,
                &request.planned_paths(
                    coverage
                        .as_ref()
                        .is_some_and(|artifact| !artifact.cells.is_empty()),
                )?,
            )?;

            let handle = state.sessions.handle(&id)?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            ridgecast_engine::headless::export::export(&session, coverage.as_deref(), &request)
        })
        .await
    }

    #[tool(
        description = "Write an inverted coverage map: a GeoJSON layer of the ground inside an \
                       area that the network does NOT serve, each polygon tagged with the weak \
                       spot it belongs to. A coverage layer shows where a network reaches; this \
                       shows where it falls short, which is the map wanted when the question is \
                       what to fix. Pair it with find_coverage_gaps, which ranks the same spots \
                       and gives their population and nearest node."
    )]
    async fn export_coverage_gaps(
        &self,
        Parameters(params): Parameters<ExportCoverageGapsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let area = params.area.resolve().map_err(invalid_request)?;
        let output_dir = self
            .state
            .allowed_dirs
            .check_directory_path(&params.output_dir)
            .map_err(invalid_request)?;
        crate::paths::check_forbidden_path_patterns(&params.base_filename)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let coverage = state.coverage.get(&coverage_id(&params.coverage_id))?;
            let threshold = {
                let handle = state.sessions.handle(&session_id(&params.session_id))?;
                let session = handle
                    .lock()
                    .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
                params.threshold_db.unwrap_or_else(|| {
                    ridgecast_engine::headless::gaps::default_threshold(&session)
                })
            };

            let cells = ridgecast_engine::headless::gaps::gap_cells(&coverage, area, threshold)?;
            let mut request = ridgecast_engine::headless::GapExportRequest::new(
                output_dir,
                params.base_filename.clone(),
            );
            request.geotiff = params.geotiff.unwrap_or(false);
            request.overwrite = params.overwrite.unwrap_or(false);
            state
                .allowed_dirs
                .check_export_paths(&request.output_dir, &request.planned_paths()?)?;
            ridgecast_engine::headless::export::export_gaps(&cells, threshold, &request)
        })
        .await
    }

    #[tool(
        description = "Write a retained coverage result as a map: png or jpeg picture (title, \
                       basemap, site names, legend, scale), kmz for Google Earth, interactive \
                       html, geojson or geotiff. In start_coverage, pass one node or several in \
                       nodes, or omit nodes for every enabled radio, then export the coverage_id. \
                       Use best_unit for a multi-site map coloured by serving site. Keep the \
                       source session open and its network current to include solved links."
    )]
    pub(super) async fn export_coverage(
        &self,
        Parameters(params): Parameters<ExportCoverageParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let output_dir = self
            .state
            .allowed_dirs
            .check_directory_path(&params.output_dir)
            .map_err(invalid_request)?;
        crate::paths::check_forbidden_path_patterns(&params.base_filename)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let mut request = ridgecast_engine::headless::CoverageExportRequest::new(
                output_dir,
                params.base_filename.clone(),
            );
            // Naming any format replaces the GeoJSON default rather than adding
            // to it, matching export_gis.
            let named = [
                params.geojson,
                params.geotiff,
                params.png,
                params.jpeg,
                params.kmz,
                params.html,
            ]
            .iter()
            .any(Option::is_some);
            request.png = params.png.unwrap_or(false);
            request.jpeg = params.jpeg.unwrap_or(false);
            request.kmz = params.kmz.unwrap_or(false);
            request.html = params.html.unwrap_or(false);
            if params.site_layers.is_some() && !request.html && !request.kmz {
                return Err("site_layers requires an HTML or KMZ export".into());
            }
            use ridgecast_engine::basemap::BaseMap;
            request.map_style.basemap = match params.basemap.as_deref().unwrap_or("road") {
                "road" => BaseMap::Road,
                "topographic" => BaseMap::Topographic,
                "satellite" => BaseMap::Satellite,
                "none" => BaseMap::None,
                other => {
                    return Err(format!(
                        "unknown basemap {other:?}; expected road, topographic, satellite or none"
                    ));
                }
            };
            if let Some(opacity) = params.opacity {
                request.map_style.opacity = opacity as f32;
            }
            if let Some(size) = params.image_size {
                request.map_style.long_side_px = size;
            }
            request.map_style.title = params.title.clone().unwrap_or_default();
            request.map_style.links = params.include_links.unwrap_or(false);
            request.map_style.site_layers = params.site_layers;
            request.map_style.offline = state.engine.is_offline();
            request.geojson = params.geojson.unwrap_or(!named);
            request.geotiff = params.geotiff.unwrap_or(false);
            request.geotiff_mode = match params.geotiff_mode.as_deref().unwrap_or("colors") {
                "colors" | "colours" => ridgecast_engine::gis_export::GeoTiffRasterMode::ColorCategories,
                "snr_db" => ridgecast_engine::gis_export::GeoTiffRasterMode::SnrDb,
                "rx_power_dbm" => return Err("Received-power GeoTIFF export is unavailable. Use snr_db for retained fade margins.".into()),
                other => {
                    return Err(format!(
                        "unknown geotiff_mode {other:?}; expected colors or snr_db"
                    ));
                }
            };
            request.overwrite = params.overwrite.unwrap_or(false);

            state
                .allowed_dirs
                .check_export_paths(&request.output_dir, &request.planned_paths()?)?;
            let artifact = state.coverage.get(&coverage_id(&params.coverage_id))?;
            if request.png || request.jpeg || request.kmz || request.html {
                let gather = |session: Option<&ridgecast_engine::headless::Session>| {
                    ridgecast_engine::coverage_map::MapContext::gather(
                        &artifact,
                        session,
                        request.map_style.links,
                    )
                };
                request.map_context = state
                    .sessions
                    .with(&artifact.session_id, |session| gather(Some(session)))
                    .unwrap_or_else(|_| gather(None));
            }
            ridgecast_engine::headless::export::export_coverage(&artifact, &request)
        })
        .await
    }

    #[tool(
        description = "Write every calculated link to a CSV, one row per directed link. Needs \
                       solve_links to have run."
    )]
    pub(super) async fn export_links_csv(
        &self,
        Parameters(params): Parameters<ExportLinksCsvParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".csv"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let handle = state.sessions.handle(&session_id(&params.session_id))?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            let rows = ridgecast_engine::headless::export::export_links_csv(
                &session,
                &path,
                params.overwrite.unwrap_or(false),
            )?;
            Ok(serde_json::json!({
                "written_to": path,
                "rows": rows,
            }))
        })
        .await
    }

    #[tool(
        description = "Write the network's enabled repeaters as a CHIRP CSV for programming \
                       radios. Experimental."
    )]
    pub(super) async fn export_chirp_csv(
        &self,
        Parameters(params): Parameters<ExportChirpParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".csv"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            state
                .sessions
                .with(&session_id(&params.session_id), |session| {
                    ridgecast_engine::headless::share::export_chirp(
                        session,
                        &path,
                        params.overwrite.unwrap_or(false),
                    )
                })?
        })
        .await
    }

    #[tool(
        description = "Build a geojson.io link showing the visible nodes, their links and \
                       optionally a coverage result. The map travels inside the URL, so whoever \
                       opens it sends node names and positions to geojson.io; ask before sharing."
    )]
    pub(super) async fn export_geojson_link(
        &self,
        Parameters(params): Parameters<ExportGeoJsonLinkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = params
            .path
            .as_deref()
            .map(|raw| self.state.allowed_dirs.check_write_path(raw, &[".txt"]))
            .transpose()
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let only = params
                .only_nodes
                .as_ref()
                .map(|references| {
                    references
                        .iter()
                        .map(|reference| state.sessions.resolve_node(&id, reference))
                        .collect::<Result<std::collections::HashSet<_>, String>>()
                })
                .transpose()?;
            let coverage = params
                .coverage_id
                .as_deref()
                .map(|raw| state.coverage.get(&coverage_id(raw)))
                .transpose()?;
            let link = state.sessions.with(&id, |session| {
                ridgecast_engine::headless::share::geojson_link(
                    session,
                    only.as_ref(),
                    params.include_links.unwrap_or(true),
                    coverage.as_deref(),
                )
            })??;
            let mut value = serde_json::to_value(&link).map_err(|error| error.to_string())?;
            if let Some(path) = &path {
                if !params.overwrite.unwrap_or(false) && path.symlink_metadata().is_ok() {
                    return Err(format!(
                        "{} already exists. Pass overwrite: true to replace it.",
                        path.display()
                    ));
                }
                ridgecast_engine::export_job::ExportControl::default().publish(path, |temp| {
                    std::fs::write(temp, &link.url).map_err(|error| error.to_string())
                })?;
                if let Some(object) = value.as_object_mut() {
                    object.remove("url");
                }
                value["url_file"] = serde_json::json!(path);
            }
            Ok(value)
        })
        .await
    }

    #[tool(
        description = "Write a project bundle (.rcbundle): the network, its vector layers and \
                       local rasters, and the modelling assumptions in force. Stored links are \
                       not included."
    )]
    pub(super) async fn export_project_bundle(
        &self,
        Parameters(params): Parameters<ExportProjectBundleParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".rcbundle"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            state
                .sessions
                .with(&session_id(&params.session_id), |session| {
                    ridgecast_engine::headless::project::export_bundle(
                        &state.engine,
                        session,
                        &path,
                        params.include_inventory_ids.unwrap_or(false),
                        params.overwrite.unwrap_or(false),
                    )
                })??;
            Ok(serde_json::json!({ "saved_to": path }))
        })
        .await
    }
}
