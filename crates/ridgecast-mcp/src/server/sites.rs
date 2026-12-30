use super::{RidgeCastServer, coverage_id, invalid_request, session_id};
use crate::params::{
    ExportSiteCandidatesParams, SiteFinderTargetParam, StartRepeaterChainParams,
    StartSiteFinderParams,
};
use ridgecast_engine::engine::site_finder::constraints::{PlacementInput, PlacementSettings};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

impl crate::params::PlacementParams {
    pub(super) fn capture(
        &self,
        layers: &[ridgecast_engine::vector_layers::VectorOverlay],
    ) -> Result<PlacementInput, String> {
        PlacementInput::capture(
            &PlacementSettings {
                include: self.include.clone(),
                exclude: self.exclude.clone(),
                hosts: self.hosts.clone(),
                require_permission: self.require_permission,
                roads: self.roads.clone(),
                max_access_m: self.max_access_m,
                max_slope_deg: self.max_slope_deg,
                max_height_m: self.max_height_m,
                cost_per_site: self.cost_per_site,
                budget: self.budget,
                kits: self.kits,
            },
            layers,
        )
    }
}

/// Builds the plain profile a chain search wants from a resolved endpoint.
///
/// `ChainSearch` needs both forms: the profile carries the name and position it
/// reports, the resolved form carries the radio parameters.
fn endpoint_profile(
    resolved: &ridgecast_engine::graph::models::ResolvedNodeProfile,
) -> ridgecast_engine::graph::models::NodeProfile {
    ridgecast_engine::graph::models::NodeProfile {
        id: resolved.id,
        name: resolved.name.clone(),
        lat: resolved.lat,
        lon: resolved.lon,
        node_type: resolved.node_type.clone(),
        ..ridgecast_engine::graph::models::NodeProfile::default()
    }
}

#[tool_router(router = sites_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Experimental. Compare multi-site portfolios on cached data. Poll job_status for verified RF, cost and N-1 results. Change only request.constraints to reuse the prepared matrix. This does not modify the session."
    )]
    async fn optimize_network_sites(
        &self,
        Parameters(params): Parameters<crate::params::OptimizeParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        let id = session_id(&params.session_id);
        let job = self
            .state
            .jobs
            .spawn("optimize_network_sites", params.session_id, move |ctx| {
                let request = serde_json::from_value(params.request).map_err(|e| e.to_string())?;
                state
                    .optimizer
                    .run(&state.engine, &state.sessions, &id, &request, &ctx)
            })
            .map_err(invalid_request)?;
        Ok(Json(serde_json::json!({"job_id":job})))
    }
    #[tool(
        description = "Export candidates from a saved Site Finder JSON scan as CSV or GeoJSON, retaining original radio/model/provenance and evaluated origins. Explicit full/top_k/selected scope; returns a cancellable job handle."
    )]
    pub(super) async fn export_site_candidates(
        &self,
        Parameters(params): Parameters<ExportSiteCandidatesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        use ridgecast_engine::site_export::{CandidateExportFormat, CandidateExportScope};
        let format = match params.format.to_ascii_lowercase().as_str() {
            "csv" => CandidateExportFormat::Csv,
            "geojson" => CandidateExportFormat::GeoJson,
            _ => return Err(invalid_request("format must be csv or geojson".to_string())),
        };
        let scope = match params.scope.as_deref().unwrap_or("full") {
            "full" if params.top_k.is_none() && params.selected.is_none() => {
                CandidateExportScope::Full
            }
            "top_k" if params.selected.is_none() => CandidateExportScope::TopK(
                params
                    .top_k
                    .filter(|value| *value > 0 && *value <= 500_000)
                    .ok_or_else(|| invalid_request("top_k must be in 1..=500000".to_string()))?,
            ),
            "selected" if params.top_k.is_none() => {
                let selected = params
                    .selected
                    .as_ref()
                    .filter(|points| !points.is_empty() && points.len() <= 10_000)
                    .ok_or_else(|| {
                        invalid_request(
                            "selected must contain 1..=10000 [lat,lon] points".to_string(),
                        )
                    })?;
                if selected.iter().any(|[lat, lon]| {
                    !lat.is_finite()
                        || !lon.is_finite()
                        || !(-90.0..=90.0).contains(lat)
                        || !(-180.0..=180.0).contains(lon)
                }) {
                    return Err(invalid_request(
                        "selected contains invalid coordinates".to_string(),
                    ));
                }
                CandidateExportScope::Selected(
                    selected.iter().map(|point| (point[0], point[1])).collect(),
                )
            }
            _ => {
                return Err(invalid_request(
                    "scope must be full,top_k or selected with only its matching arguments"
                        .to_string(),
                ));
            }
        };
        let dest_exts: &[&str] = match format {
            CandidateExportFormat::Csv => &[".csv"],
            CandidateExportFormat::GeoJson => &[".geojson", ".json"],
        };
        let destination = self
            .state
            .allowed_dirs
            .check_write_path(&params.destination, dest_exts)
            .map_err(invalid_request)?;
        let source_path = self
            .state
            .allowed_dirs
            .check_read_path(&params.source_path, &[".json"])
            .map_err(invalid_request)?;

        let dest_display = params.destination.clone();
        let job = self.state.jobs.spawn("export_site_candidates", dest_display.clone(), move |context| {
            context.check()?;
            if destination.exists() && !params.overwrite.unwrap_or(false) {
                return Err("Destination exists; set overwrite:true to replace it.".into());
            }
            let scan = ridgecast_engine::site_export::load_results_json(&source_path).map_err(|error| error.to_string())?;
            let control = ridgecast_engine::export_job::ExportControl { flag: context.cancel_flag() };
            let count = ridgecast_engine::site_export::export_candidates(&scan, &scope, format, &destination, &control).map_err(|error| error.to_string())?;
            Ok(serde_json::json!({"path": dest_display, "count": count, "scope": params.scope.unwrap_or_else(|| "full".into())}))
        }).map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job prevents incomplete publication."}),
        ))
    }

    #[tool(
        description = "Search an area for the best places to put a node, and return a job handle. \
                       Candidate cells are scored by how much usable coverage a transmitter there \
                       would produce, optionally weighted by population reached. This is the \
                       slowest operation here: it downloads terrain for the whole area and then \
                       evaluates every cell, so expect minutes to tens of minutes. Poll \
                       job_status. Call terrain_readiness first if the area is unfamiliar, and \
                       start with resolution_m of 200 or more before refining."
    )]
    pub(super) async fn start_site_finder(
        &self,
        Parameters(params): Parameters<StartSiteFinderParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let bounds = params.area.resolve().map_err(invalid_request)?;
        let state = self.state.clone();

        // Everything that needs the session is read here, before the job starts,
        // so the job owns only plain data and cannot be affected by later edits.
        let rules = params.placement.unwrap_or_default();
        let (frequency_mhz, thresholds, radio, ambient_noise, placement) = match params.session_id.as_deref() {
            Some(raw) => state
                .sessions
                .with(&session_id(raw), |session| {
                    let mut radio =
                        ridgecast_engine::engine::site_assumptions::SiteFinderRadioAssumptions::default();
                    for (reference, profile) in [
                        (&params.transmitter_system_id, &mut radio.transmitter),
                        (&params.receiver_system_id, &mut radio.receiver),
                    ] {
                        if let Some(reference) = reference {
                            let id = ridgecast_engine::headless::session::resolve_system_in(
                                &session.mesh,
                                reference,
                            )?;
                            let system = session
                                .mesh
                                .system_for_selection(&id)
                                .ok_or_else(|| format!("System profile {id:?} is unavailable"))?;
                            *profile = ridgecast_engine::graph::models::NodeProfile::default()
                                .resolve(Some(system));
                            profile.name.clone_from(&system.name);
                        }
                    }
                    Ok::<_, String>((
                        session.mesh.frequency_mhz,
                        (
                            session.mesh.config.snr_color_good,
                            session.mesh.config.snr_color_fair,
                            session.mesh.config.snr_color_marginal,
                        ),
                        radio,
                        session.mesh.config.ambient_noise.clone(),
                        rules.capture(&session.mesh.config.vector_overlays)?,
                    ))
                })
                .map_err(invalid_request)?
                .map_err(invalid_request)?,
            None => {
                if params.transmitter_system_id.is_some() || params.receiver_system_id.is_some() {
                    return Err(invalid_request(
                        "Radio system selection requires session_id.".to_string(),
                    ));
                }
                // No session: the default frequency and the default good/fair/marginal
                // fade-margin thresholds (20/10/0 dB) of a new network.
                (
                    910.525,
                    (20.0, 10.0, 0.0),
                    Default::default(),
                    Default::default(),
                    rules.capture(&[]).map_err(invalid_request)?,
                )
            }
        };

        let mut search = ridgecast_engine::headless::SiteSearch::new(
            bounds,
            params.frequency_mhz.unwrap_or(frequency_mhz),
        );
        search.placement = placement;
        search.snr_good_db = thresholds.0;
        search.radio = radio;
        search.ambient_noise = ambient_noise;
        if let Some(targets) = &params.target_points {
            use ridgecast_engine::engine::site_assumptions::{
                MAX_TARGET_POINTS, ResolvedSiteTarget, SiteTargetDirection,
                TargetPointsAssumptions, TargetScoringMode,
            };
            if !(1..=MAX_TARGET_POINTS).contains(&targets.targets.len()) {
                return Err(invalid_request(format!(
                    "Provide 1..={MAX_TARGET_POINTS} targets."
                )));
            }
            let direction = match targets.direction.as_deref().unwrap_or("downlink") {
                "downlink" => SiteTargetDirection::Downlink,
                "uplink" => SiteTargetDirection::Uplink,
                "two_way" => SiteTargetDirection::TwoWay,
                _ => {
                    return Err(invalid_request(
                        "Target direction must be downlink, uplink or two_way.".into(),
                    ));
                }
            };
            let mode = match targets.scoring.as_deref().unwrap_or("balanced") {
                "balanced" => TargetScoringMode::Balanced,
                "minimum" => TargetScoringMode::Minimum,
                "mean" => TargetScoringMode::Mean,
                "usable_sum" => TargetScoringMode::UsableSum,
                _ => {
                    return Err(invalid_request(
                        "Target scoring must be balanced, minimum, mean or usable_sum.".into(),
                    ));
                }
            };
            let resolve = |mesh: Option<&ridgecast_engine::graph::routing::MeshNetwork>| {
                targets
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(index, target)| match target {
                        SiteFinderTargetParam::Node(reference) => {
                            let mesh =
                                mesh.ok_or("A Site Finder node target requires session_id.")?;
                            let id = ridgecast_engine::headless::session::resolve_node_in(
                                mesh, reference,
                            )?;
                            ResolvedSiteTarget::node(mesh, id, &search.radio.receiver).ok_or_else(
                                || format!("Could not resolve Site Finder target {reference:?}."),
                            )
                        }
                        SiteFinderTargetParam::Point { lat, lon, label } => {
                            Ok(ResolvedSiteTarget::point(
                                label
                                    .clone()
                                    .unwrap_or_else(|| format!("Point {}", index + 1)),
                                *lat,
                                *lon,
                                &search.radio.receiver,
                            ))
                        }
                    })
                    .collect::<Result<Vec<_>, String>>()
            };
            let resolved = if let Some(raw) = &params.session_id {
                state
                    .sessions
                    .with(&session_id(raw), |session| resolve(Some(&session.mesh)))
                    .map_err(invalid_request)?
            } else {
                resolve(None)
            }
            .map_err(invalid_request)?;
            search.target_points = Some(TargetPointsAssumptions {
                mode,
                direction,
                min_fade_margin_db: targets.min_fade_margin_db,
                targets: resolved,
            });
        }
        search.snr_fair_db = thresholds.1;
        search.snr_marginal_db = thresholds.2;
        if let Some(resolution) = params.resolution_m {
            search.resolution_m = resolution;
        }
        if let Some(range) = params.range_m {
            search.range_m = range;
        }
        if let Some(mode) = params.sample_mode.as_deref() {
            search.sample_mode = match mode.trim().to_ascii_lowercase().as_str() {
                "highest" => ridgecast_engine::engine::site_finder::SiteSampleMode::HexHighest,
                "centre" | "center" => {
                    ridgecast_engine::engine::site_finder::SiteSampleMode::HexCenter
                }
                "average" => ridgecast_engine::engine::site_finder::SiteSampleMode::HexAverage,
                "highest_land_cover" => {
                    ridgecast_engine::engine::site_finder::SiteSampleMode::HexHighestLandCover
                }
                other => {
                    return Err(invalid_request(format!(
                        "unknown sample_mode {other:?}; expected highest, centre, average or \
                         highest_land_cover"
                    )));
                }
            };
        }
        search.use_land_cover_clutter = params.use_land_cover_clutter.unwrap_or(true);
        search.grade_by_population = params.grade_by_population.unwrap_or(false);
        search.factor_in_noise = params.factor_in_noise.unwrap_or(false);
        search.use_gpu = params.use_gpu.unwrap_or(false);
        if let Some(weight) = params.water_weight {
            search.water_weight = weight;
        }
        if let Some(keep) = params.keep_best {
            search.keep_best = keep;
        }
        // Excluding served ground changes what the scores mean, so the coverage is
        // resolved now: a bad handle should fail here rather than become a job that
        // quietly ranks by total coverage instead of coverage added.
        let mut excluded_cells = 0usize;
        if let Some(raw) = params.exclude_coverage_from.as_deref() {
            let artifact = state
                .coverage
                .get(&coverage_id(raw))
                .map_err(invalid_request)?;
            let binding_id = params
                .session_id
                .as_deref()
                .map(session_id)
                .unwrap_or_else(|| artifact.session_id.clone());
            state
                .sessions
                .with(&binding_id, |session| {
                    artifact.validate_binding(session, &state.engine)
                })
                .map_err(invalid_request)?
                .map_err(invalid_request)?;
            let threshold = params
                .already_served_at
                .as_deref()
                .map(ridgecast_engine::headless::sites::parse_served_threshold)
                .transpose()
                .map_err(invalid_request)?
                .unwrap_or_default();
            excluded_cells = artifact.usable_cells().count();
            search.existing_coverage = Some(ridgecast_engine::headless::sites::exclude_existing(
                &artifact, threshold,
            ));
        } else if params.already_served_at.is_some() {
            return Err(invalid_request(
                "already_served_at only means something together with exclude_coverage_from; run \
                 start_coverage first and pass its coverage_id"
                    .to_string(),
            ));
        }

        // Validated before a job exists, so a bad request fails now with a
        // message rather than becoming a job that fails later.
        search.validate().map_err(invalid_request)?;

        let estimated_cells = search
            .placement
            .settings()
            .hosts
            .is_none()
            .then(|| search.estimated_cells());
        let label = format!(
            "{:.0} m cells over {:.3},{:.3} to {:.3},{:.3}",
            search.resolution_m, bounds.min_lat, bounds.min_lon, bounds.max_lat, bounds.max_lon
        );
        let results_path = params
            .results_path
            .as_deref()
            .map(|raw| state.allowed_dirs.check_write_path(raw, &[".json"]))
            .transpose()
            .map_err(invalid_request)?;
        if let Some(path) = &results_path
            && !params.overwrite_results.unwrap_or(false)
            && path.symlink_metadata().is_ok()
        {
            return Err(invalid_request(format!(
                "{} already exists. Pass overwrite_results: true to replace it.",
                path.display()
            )));
        }
        // The job outlives this call, so it holds its own handle on the state
        // rather than borrowing the one used to register it.
        let worker_state = state.clone();
        let job = state
            .jobs
            .spawn("site_finder", label, move |context| {
                let outcome = ridgecast_engine::headless::sites::run_search_saving(
                    &worker_state.engine,
                    &search,
                    &context,
                    results_path.as_deref(),
                )?;
                let mut value = serde_json::to_value(outcome).map_err(|error| error.to_string())?;
                if let Some(path) = &results_path {
                    value["results_file"] = serde_json::json!(path);
                }
                Ok(value)
            })
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "estimated_cells": estimated_cells,
            "excluded_served_cells": excluded_cells,
            "next_step": if estimated_cells.is_none() {"Poll job_status. The worker will count distinct willing hosts inside the search area and validate path limits before preparing terrain."} else {"Poll job_status with this job_id. A scan of this size typically takes minutes. Terrain downloads are reported as a phase."},
        })))
    }

    #[tool(
        description = "Propose a chain of relay sites connecting two places that cannot reach \
                       each other directly, and return a job handle. This answers 'what is the \
                       best path from here to there'. Each hop must close in both directions with \
                       the margin you set. Relays are placed only on buildable ground; the result \
                       says nothing about who owns it. Poll job_status."
    )]
    async fn start_repeater_chain(
        &self,
        Parameters(params): Parameters<StartRepeaterChainParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();

        let allowed_classes = match (&params.allow_land_cover, &params.exclude_land_cover) {
            (Some(_), Some(_)) => {
                return Err(invalid_request(
                    "give either allow_land_cover or exclude_land_cover, not both".to_string(),
                ));
            }
            (Some(allowed), None) => {
                ridgecast_engine::headless::repeater::parse_allowed_classes(allowed)
                    .map_err(invalid_request)?
            }
            (None, Some(excluded)) => {
                ridgecast_engine::headless::repeater::allowed_classes_excluding(excluded)
                    .map_err(invalid_request)?
            }
            (None, None) => ridgecast_engine::headless::repeater::default_allowed_classes(),
        };

        // Endpoints and network settings are read now, so the job owns plain data
        // and a later edit to the session cannot change what it is solving.
        let search = {
            let handle = params
                .session_id
                .as_deref()
                .map(|raw| state.sessions.handle(&session_id(raw)))
                .transpose()
                .map_err(invalid_request)?;
            let held = handle
                .as_ref()
                .map(|handle| {
                    handle.lock().map_err(|_| {
                        invalid_request("the session is poisoned; close and reopen it".to_string())
                    })
                })
                .transpose()?;
            let mesh = held.as_ref().map(|session| &session.mesh);

            let template_base = ridgecast_engine::headless::link::default_receiver();
            let from = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "route start",
                &template_base,
            )
            .map_err(invalid_request)?;
            let to = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.to.node.as_deref(),
                params.to.coordinate(),
                "route end",
                &template_base,
            )
            .map_err(invalid_request)?;

            let system = params
                .relay_system_id
                .as_deref()
                .map(|id| {
                    mesh.and_then(|mesh| mesh.get_system(id))
                        .or_else(|| {
                            ridgecast_engine::graph::models::SystemProfile::builtin_by_id(id)
                        })
                        .ok_or_else(|| invalid_request(format!("Unknown relay_system_id: {id}")))
                })
                .transpose()?;
            let mut template = ridgecast_engine::repeater_path::relay_template(system);
            if let Some(height) = params.relay_antenna_height_m {
                if !(0.0..=1000.0).contains(&height) {
                    return Err(invalid_request(format!(
                        "relay_antenna_height_m must lie within 0..1000; got {height}"
                    )));
                }
                template.antenna_height_agl = height;
            }

            let frequency_mhz = params
                .frequency_mhz
                .or_else(|| mesh.map(|mesh| mesh.frequency_mhz))
                .unwrap_or(910.525);
            let snr_marginal_db = mesh.map_or(0.0, |mesh| mesh.config.snr_color_marginal);
            let ambient_noise_config = mesh
                .map(|mesh| mesh.config.ambient_noise.clone())
                .unwrap_or_default();

            let mut supplied = Vec::new();
            for site in params.candidate_sites.as_deref().unwrap_or(&[]) {
                supplied.push(ridgecast_engine::repeater_path::SuppliedRepeaterCandidate {
                    id: site.id.clone(),
                    lat: site.lat,
                    lon: site.lon,
                    provenance: site
                        .provenance
                        .clone()
                        .unwrap_or_else(|| "MCP supplied site".into()),
                });
            }
            if let Some(references) = &params.candidate_nodes {
                let mesh = mesh.ok_or_else(|| {
                    invalid_request("candidate_nodes requires session_id".to_string())
                })?;
                for reference in references {
                    let id = ridgecast_engine::headless::session::resolve_node_in(mesh, reference)
                        .map_err(invalid_request)?;
                    let node = mesh.get_node(id).ok_or_else(|| {
                        invalid_request("Resolved candidate node is unavailable".to_string())
                    })?;
                    supplied.push(ridgecast_engine::repeater_path::SuppliedRepeaterCandidate {
                        id: format!("node-{id}"),
                        lat: node.lat,
                        lon: node.lon,
                        provenance: format!("Saved node {} (ID{id})", node.name),
                    });
                }
            }
            let has_supplied = params.candidate_sites.is_some() || params.candidate_nodes.is_some();
            let candidate_mode = match params
                .candidate_source
                .as_deref()
                .unwrap_or(if has_supplied { "supplied" } else { "corridor" })
            {
                "corridor" if !has_supplied => {
                    ridgecast_engine::repeater_path::RepeaterCandidateMode::Corridor
                }
                "supplied" => {
                    ridgecast_engine::repeater_path::RepeaterCandidateMode::Supplied(supplied)
                }
                _ => {
                    return Err(invalid_request(
                        "candidate_source must be corridor without supplied lists, or supplied"
                            .to_string(),
                    ));
                }
            };
            let exclusions = params
                .exclusion_polygons
                .as_deref()
                .unwrap_or(&[])
                .iter()
                .map(
                    |polygon| ridgecast_engine::repeater_path::RepeaterExclusionPolygon {
                        id: polygon.id.clone(),
                        vertices: polygon
                            .vertices
                            .iter()
                            .map(|point| (point[0], point[1]))
                            .collect(),
                    },
                )
                .collect();
            ridgecast_engine::headless::ChainSearch {
                placement: params
                    .placement
                    .unwrap_or_default()
                    .capture(mesh.map_or(&[], |m| m.config.vector_overlays.as_slice()))
                    .map_err(invalid_request)?,
                candidate_mode,
                exclusions,
                source: endpoint_profile(&from),
                target: endpoint_profile(&to),
                source_rf: from,
                target_rf: to,
                template,
                frequency_mhz,
                max_hop_m: params.max_hop_m.unwrap_or(10_000.0),
                minimum_margin_db: params.minimum_margin_db.unwrap_or(0.0),
                allowed_classes,
                snr_marginal_db,
                source_system: None,
                target_system: None,
                ambient_noise_config,
            }
        };
        search.validate().map_err(invalid_request)?;

        let label = format!("{} to {}", search.source.name, search.target.name);
        let worker_state = state.clone();
        let job = state
            .jobs
            .spawn("repeater_chain", label, move |context| {
                let outcome = ridgecast_engine::headless::repeater::run_search(
                    &worker_state.engine,
                    &search,
                    &context,
                )?;
                serde_json::to_value(outcome).map_err(|error| error.to_string())
            })
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "next_step": "Poll job_status with this job_id.",
        })))
    }
}

#[cfg(test)]
mod placement_tests {
    use ridgecast_engine::engine::site_finder::constraints::{PlacementRules, SiteFacts};
    #[test]
    fn placement_constraints_recheck_mcp() {
        let params: crate::params::PlacementParams = serde_json::from_str(
            r#"{"require_permission":true,"kits":2,"budget":150,"cost_per_site":100}"#,
        )
        .unwrap();
        let rules = PlacementRules::compile(&params.capture(&[]).unwrap(), &|| false).unwrap();
        let mut site = SiteFacts::new(40., -120., 5.);
        assert!(!rules.evaluate(&site).accepted());
        site.permission = Some(true);
        assert!(rules.evaluate(&site).accepted());
        assert!(!rules.evaluate_group(&[site, site]).accepted());
        let missing: crate::params::PlacementParams =
            serde_json::from_str(r#"{"include":"unknown"}"#).unwrap();
        assert!(missing.capture(&[]).is_err());
        assert!(
            serde_json::from_str::<crate::params::PlacementParams>(r#"{"misspelled_limit":1}"#)
                .is_err()
        );
    }
}
