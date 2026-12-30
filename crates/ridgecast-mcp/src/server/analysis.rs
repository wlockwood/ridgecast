use super::{RidgeCastServer, coverage_id, invalid_request, session_id};
use crate::params::{
    AnalyzeNetworkParams, EditAnalysisInputsParams, EndpointParam, FindCoverageGapsParams,
    StartInterferenceScenarioParams,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = analysis_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Experimental. Start a bounded CPU co-channel interference scenario for one desired link and return a cancellable job. Reports legacy SNR, desired signal, selected background, each named transmitter's received/coupled power and scenario SINR separately. Explicit background policy prevents measured interference being counted twice. Poll job_status; adjacent-channel receiver desense is not modeled."
    )]
    async fn start_interference_scenario(
        &self,
        Parameters(params): Parameters<StartInterferenceScenarioParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            use ridgecast_engine::engine::interference::{BackgroundPolicy, CoChannelInterferer, CoChannelScenario};
            let policy = match params.background_policy.as_str() {
                "selected_floor_includes_interferers" => BackgroundPolicy::SelectedFloorIncludesInterferers,
                "selected_floor_excludes_interferers" => BackgroundPolicy::SelectedFloorExcludesInterferers,
                "modeled_without_occupancy" => BackgroundPolicy::ModeledWithoutOccupancy,
                _ => return Err("unknown background_policy; declare whether the floor includes these interferers or use modeled_without_occupancy".into()),
            };
            if params.interferers.len() > ridgecast_engine::engine::interference::MAX_INTERFERERS {
                return Err("co-channel scenarios are limited to 64 named interferers".into());
            }
            let id = session_id(&params.session_id);
            let request = state.sessions.with(&id, |session| {
                let template = ridgecast_engine::headless::link::default_receiver();
                let resolve = |endpoint: &EndpointParam, label| ridgecast_engine::headless::link::resolved_or_coordinate(Some(&session.mesh), endpoint.node.as_deref(), endpoint.coordinate(), label, &template);
                let from = resolve(&params.from, "desired transmitter")?;
                let to = resolve(&params.to, "scenario receiver")?;
                let mut interferers = Vec::new();
                for input in params.interferers {
                    let node = ridgecast_engine::headless::session::resolve_node_in(&session.mesh, &input.node)?;
                    let transmitter = session.mesh.resolve_node(node).ok_or_else(|| format!("interferer node {node} is missing"))?;
                    interferers.push(CoChannelInterferer {id: node.to_string(), name: transmitter.name.clone(), transmitter, overlap_fraction: input.overlap_fraction});
                }
                let scenario = CoChannelScenario {background_policy: policy, interferers};
                scenario.validate()?;
                Ok::<_, String>(ridgecast_engine::headless::interference::ScenarioRequest {desired_transmitter: from, receiver: to,
                    frequency_mhz: params.frequency_mhz.unwrap_or(session.mesh.frequency_mhz), ambient_noise: session.mesh.config.ambient_noise.clone(),
                    settings: ridgecast_engine::headless::link::LinkEvaluationSettings::snapshot(&state.engine), scenario})
            })??;
            let worker_state = state.clone();
            let job = state.jobs.spawn("interference_scenario", "Named co-channel link scenario", move |context| {
                let result = ridgecast_engine::headless::interference::run(&worker_state.engine, &request, &context.token())?;
                context.check()?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            })?;
            Ok(serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job interrupts the scenario without editing the network."}))
        }).await
    }

    #[tool(
        description = "Find where a network falls short over a service area: the weak spots, \
                       ranked by size, each with its extent, population and nearest node. This \
                       is the question 'if I am trying to cover X, what are our weak spots right \
                       now' — different from how much is covered in total, and from where to put \
                       a new node. Needs a coverage_id spanning the area; ground the coverage \
                       never evaluated is reported as unknown rather than counted as a gap. \
                       Alternatively pass area_layer_id alone for a cancellable polygon summary \
                       of local two-way service using all enabled radios, without gap rankings."
    )]
    async fn find_coverage_gaps(
        &self,
        Parameters(params): Parameters<FindCoverageGapsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        if let Some(layer_id) = params.area_layer_id {
            if params.area.bounds.is_some()
                || params.area.centre_lat.is_some()
                || params.area.centre_lon.is_some()
                || params.area.radius_m.is_some()
            {
                return Err(invalid_request(
                    "Choose area_layer_id or a rectangular area, not both.".into(),
                ));
            }
            return self
                .blocking_json(move |state| {
                    use ridgecast_engine::graph::routing::MeshNetwork;
                    use ridgecast_engine::headless::{Session, gaps};
                    let coverage = state.coverage.get(&coverage_id(&params.coverage_id))?;
                    let frozen =
                        state
                            .sessions
                            .with(&session_id(&params.session_id), |session| Session {
                                id: session.id.clone(),
                                origin: session.origin.clone(),
                                dirty: session.dirty,
                                migrated_on_load: session.migrated_on_load,
                                solve_generation: session.solve_generation,
                                mesh: MeshNetwork::from_state(session.mesh.to_state()),
                            })?;
                    let worker_state = state.clone();
                    let threshold = params
                        .threshold_db
                        .unwrap_or_else(|| gaps::default_threshold(&frozen));
                    let job = state.jobs.spawn(
                        "service_area",
                        "Clip service to imported polygons",
                        move |context| {
                            let result = gaps::summarize_polygon(
                                &worker_state.engine,
                                &frozen,
                                &coverage,
                                &layer_id,
                                threshold,
                                &context.token(),
                            )?;
                            context.check()?;
                            Ok(serde_json::json!({
                                "coverage_id": coverage.id,
                                "threshold_db_requested": threshold,
                                "area": result
                            }))
                        },
                    )?;
                    Ok(serde_json::json!({
                        "job_id": job,
                        "next_step": "Poll job_status for clipped areas or use cancel_job."
                    }))
                })
                .await;
        }
        let area = params.area.resolve().map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let coverage = state.coverage.get(&coverage_id(&params.coverage_id))?;
            let handle = state.sessions.handle(&session_id(&params.session_id))?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            coverage.validate_binding(&session, &state.engine)?;
            let threshold = params
                .threshold_db
                .unwrap_or_else(|| ridgecast_engine::headless::gaps::default_threshold(&session));
            ridgecast_engine::headless::gaps::find_gaps(
                &state.engine,
                &session,
                &coverage,
                area,
                threshold,
            )
        })
        .await
    }

    #[tool(
        description = "Analyse a solved network: backbone_connectivity (who can reach a hub), \
                       critical_nodes and critical_links (single points of failure, by node or by \
                       link), best_route, \
                       independent_routes, node_failure, full_n_minus_one (every node's failure \
                       ranked by impact) or throughput (end-to-end rate along a route). Requires \
                       solve_links to have run. Results name nodes rather than indices and state \
                       the fade margin they assumed. full_n_minus_one re-runs reachability once \
                       per node, so on a large network prefer it with a narrow margin. Passing a \
                       two-way coverage_id for all enabled radios can measure the people and cells each \
                       failure costs, but does NOT change the order: rows stay ranked by \
                       topological severity, so the row that strands the most people may not \
                       be first. Read service_study and each service block for extent, unknown cells and known population. \
                       A partial figure is a lower bound. facility_service, rank_candidates and group_outage run as jobs. \
                       compare_builds, node_failure, full_n_minus_one and group_outage are experimental. For compare_builds supply 1 to 10 willing-host candidates and all-radio coverage_id. Runs as a job. \
                       For group_outage supply case-sensitive risk_groups and full two-way coverage_id. Set joint_outage to test their union. \
                       For rank_candidates, when ranking_available is false candidates are in ID order and composite_score is null."
    )]
    pub(super) async fn analyze_network(
        &self,
        Parameters(params): Parameters<AnalyzeNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let kind = ridgecast_engine::headless::AnalysisKind::from_slug(&params.analysis).ok_or_else(
                || {
                    format!(
                        "unknown analysis {:?}; expected one of: {}",
                        params.analysis,
                        ridgecast_engine::headless::AnalysisKind::ALL
                            .iter()
                            .map(|kind| kind.slug())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
            )?;
            let mut request = ridgecast_engine::headless::AnalysisRequest::new(kind);
            if kind==ridgecast_engine::headless::AnalysisKind::CompareBuilds {
                use ridgecast_engine::analysis::{assumptions::ServiceObjective,build_options::{BuildObjective,MAX_PROPOSALS}};
                if params.coverage_id.is_none() {
                    return Err("Compare builds requires current two-way coverage_id for all active radios.".into());
                }
                if params.candidates.as_ref().is_some_and(|ids| ids.len()>MAX_PROPOSALS) {
                    return Err("Choose a shortlist of at most ten willing hosts.".into());
                }
                request.builds.budget=params.kit_budget.unwrap_or(2);
                request.builds.objective=match params.build_objective.as_deref().unwrap_or("cells") {
                    "cells"=>BuildObjective::Cells,
                    "population"=>BuildObjective::Population,
                    "facilities"=>BuildObjective::Facilities,
                    _=>return Err("build_objective must be cells, population or facilities.".into()),
                };
                if params.local_service==Some(true) {
                    request.builds.service=ServiceObjective::Local;
                }
            } else if params.placement.is_some() || params.kit_budget.is_some() || params.build_objective.is_some() || params.local_service.is_some() {
                return Err("Build settings require compare_builds.".into());
            }
            request.risk_groups=params.risk_groups.unwrap_or_default();
            request.joint_outage=params.joint_outage.unwrap_or(false);
            if kind==ridgecast_engine::headless::AnalysisKind::GroupOutage && params.coverage_id.is_none(){
                return Err("Group outages require current two-way coverage_id for all active radios.".into());
            }
            if let Some(margin) = params.minimum_margin_db {
                request.minimum_margin_db = margin;
                request.overrides.minimum_margin_db = Some(margin);
            }
            if let Some(goal) = params.route_goal.as_deref() {
                request.route_goal =
                    ridgecast_engine::headless::RouteGoal::from_slug(goal).ok_or_else(|| {
                        format!(
                            "unknown route_goal {goal:?}; expected one of: {}",
                            ridgecast_engine::headless::RouteGoal::ALL
                                .iter()
                                .map(|goal| goal.slug())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
                request.overrides.route_goal=Some(request.route_goal);
            }
            if let Some(limit) = params.route_limit {
                request.route_limit = limit;
            }

            let id = session_id(&params.session_id);
            let handle = state.sessions.handle(&id)?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            let resolve = |name: &str| ridgecast_engine::headless::session::resolve_node_in(&session.mesh, name);
            for (reference, slot) in [
                (params.source.as_deref(), 0usize),
                (params.destination.as_deref(), 1),
                (params.failed_node.as_deref(), 2),
            ] {
                if let Some(reference) = reference {
                    let node = resolve(reference)?;
                    match slot {
                        0 => request.source = Some(node),
                        1 => request.destination = Some(node),
                        _ => request.failed_node = Some(node),
                    }
                }
            }

            request.phy_rate_bps = params.phy_rate_bps;
            request.overrides.phy_rate_bps=params.phy_rate_bps.map(Some);
            request.overrides.latency_ms_per_hop=if params.latency_unknown==Some(true) {Some(None)} else {params.latency_ms_per_hop.map(Some)};
            request.overrides.exact_contention=params.exact_contention;
            request.overrides.sweep_articulation_only=params.sweep_articulation_only;
            if let Some(mode)=params.independence_mode.as_deref() {
                request.overrides.disjoint_mode=Some(match mode {"edge"=>ridgecast_engine::analysis::disjoint::DisjointMode::Edge,"node"=>ridgecast_engine::analysis::disjoint::DisjointMode::Node,"risk"=>ridgecast_engine::analysis::disjoint::DisjointMode::Risk,_=>return Err("independence_mode must be edge, node or risk".into())});
            }
            if let Some(direction)=params.service_direction.as_deref() {
                request.overrides.direction=Some(match direction {"two_way"=>ridgecast_engine::analysis::sweep::ServiceDirection::TwoWay,"uplink"=>ridgecast_engine::analysis::sweep::ServiceDirection::Uplink,"downlink"=>ridgecast_engine::analysis::sweep::ServiceDirection::Downlink,_=>return Err("service_direction must be two_way, uplink or downlink".into())});
            }
            request.ignore_endpoint_risk=params.ignore_endpoint_risk.unwrap_or(true);
            request.risk_pool_cap=params.risk_pool_cap.unwrap_or(64);
            let candidates = params.candidates.as_deref().unwrap_or_default();
            if candidates.len() > ridgecast_engine::analysis::readiness::MAX_CANDIDATES {
                return Err("Select at most 512 candidate radios.".into());
            }
            for candidate in candidates {
                request.candidate_ids.push(resolve(candidate)?);
            }
            if let Some(placement)=params.placement {
                request.placement=placement.capture(&session.mesh.config.vector_overlays)?;
            }
            request.preflight(&session)?;
            if kind.uses_coverage() && let Some(raw) = params.coverage_id.as_deref() {
                request.coverage = Some(state.coverage.get(&coverage_id(raw))?);
                request.population = Some(state.engine.population().clone());
            }
            let compare_builds=kind==ridgecast_engine::headless::AnalysisKind::CompareBuilds;
            if let Some(coverage) = &request.coverage {
                if compare_builds {
                    // Large evidence and source checks run once, on the cancellable worker.
                    ridgecast_engine::analysis::build_options::check_storage(coverage.cells.len(),request.candidate_ids.len(),request.builds.budget).map_err(|e|e.to_string())?;
                    if !coverage.has_node_margins() || coverage.provenance.is_none() {
                        return Err("Compare builds needs current two-way coverage with per-node margins.".into());
                    }
                }else{coverage.validate_binding(&session, &state.engine)?;}
            }
            if params.as_job==Some(true) || matches!(kind,ridgecast_engine::headless::AnalysisKind::FacilityService|ridgecast_engine::headless::AnalysisKind::RankCandidates|ridgecast_engine::headless::AnalysisKind::GroupOutage|ridgecast_engine::headless::AnalysisKind::CompareBuilds) {
                // A job analyses a frozen copy, so later session edits (including a re-solve)
                // cannot change a running analysis; the lock is released before the job starts.
                let frozen=ridgecast_engine::headless::Session {id:session.id.clone(),origin:session.origin.clone(),dirty:session.dirty,migrated_on_load:session.migrated_on_load,
                    solve_generation:session.solve_generation,
                    mesh:if compare_builds {session.mesh.clone()}else{ridgecast_engine::graph::routing::MeshNetwork::from_state(session.mesh.to_state())}};
                drop(session);
                let worker_state=state.clone();
                let job=state.jobs.spawn("network_analysis",kind.slug(),move |context| {
                    let report=ridgecast_engine::headless::analyze::run_with_engine(&frozen,&request,&context.token(),&worker_state.engine)?;
                    context.check()?;
                    let value=serde_json::to_value(&report).map_err(|e|e.to_string())?;
                    if let ridgecast_engine::headless::analyze::AnalysisOutcome::CompareBuilds{report}=&report.outcome
                        && let Some(screen)=&report.placement
                    {
                        // Keep permission evidence bound to the same layer revision
                        // and authored sites through publication. Never wait for edits.
                        let handle=worker_state.sessions.handle(&frozen.id)?;
                        let live=handle.try_lock().map_err(|_|"The session is busy. Run Compare Builds again after edits finish.")?;
                        if live.mesh.topology_revision()!=frozen.mesh.topology_revision()
                            || !screen.current(&screen.settings,&live.mesh.config.vector_overlays,worker_state.engine.terrain())
                        {
                            return Err("Placement sites, layers or terrain changed. Run Compare Builds again.".into());
                        }
                    }
                    context.check()?;
                    Ok(value)
                })?;
                Ok(serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job stops this immutable, nonmutating analysis."}))
            } else {
                serde_json::to_value(ridgecast_engine::headless::analyze::run_with_engine(&session,&request,&ridgecast_engine::analysis::jobs::CancellationToken::new(),&state.engine)?).map_err(|e|e.to_string())
            }
        })
        .await
    }

    #[tool(
        description = "Inspect or atomically edit saved analysis profiles, named facilities and directed channel/radio/rate/delay assumptions. Omitted fields preserve existing values; no RF recalculation or disk write occurs. Call save_network to persist."
    )]
    async fn edit_analysis_inputs(
        &self,
        Parameters(params): Parameters<EditAnalysisInputsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let mut patch = ridgecast_engine::headless::analysis_inputs::AnalysisInputsPatch {
                clear_profile: params.clear_profile.unwrap_or(false),
                clear_inventory: params.clear_inventory.unwrap_or(false),
                ..Default::default()
            };
            patch.profile = params
                .analysis_profile
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("invalid profile: {e}"))?;
            patch.facilities = params
                .facilities
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("invalid facility inventory: {e}"))?;
            state.sessions.with_mut(&id, |session| {
                let mut pairs = std::collections::HashSet::new();
                for input in params.links.unwrap_or_default() {
                    let source = ridgecast_engine::headless::session::resolve_node_in(
                        &session.mesh,
                        &input.source,
                    )?;
                    let target = ridgecast_engine::headless::session::resolve_node_in(
                        &session.mesh,
                        &input.target,
                    )?;
                    if !pairs.insert((source, target)) {
                        return Err("each directed pair may appear once in one patch".into());
                    }
                    if input.remove == Some(true) {
                        patch.remove_pairs.push((source, target));
                        continue;
                    }
                    let mut link = session
                        .mesh
                        .config
                        .directed_link_assumptions
                        .iter()
                        .find(|link| link.source_id == source && link.target_id == target)
                        .cloned()
                        .unwrap_or(
                            ridgecast_engine::analysis::assumptions::DirectedLinkAssumption {
                                source_id: source,
                                target_id: target,
                                ..Default::default()
                            },
                        );
                    if let Some(v) = input.phy_rate_bps {
                        link.phy_rate_bps = Some(v);
                    }
                    if let Some(v) = input.latency_ms {
                        link.latency_ms = Some(v);
                    }
                    for (value, slot) in [
                        (input.channel_id, &mut link.channel_id),
                        (input.radio_id_from, &mut link.radio_id_from),
                        (input.radio_id_to, &mut link.radio_id_to),
                        (input.latency_provenance, &mut link.latency_provenance),
                    ] {
                        if let Some(value) = value {
                            *slot = (!value.trim().is_empty()).then_some(value);
                        }
                    }
                    for field in input.clear_fields.unwrap_or_default() {
                        match field.as_str() {
                            "phy_rate_bps" => link.phy_rate_bps = None,
                            "latency_ms" => link.latency_ms = None,
                            "channel_id" => link.channel_id = None,
                            "radio_id_from" => link.radio_id_from = None,
                            "radio_id_to" => link.radio_id_to = None,
                            "latency_provenance" => link.latency_provenance = None,
                            _ => return Err(format!("unknown clear_fields entry {field}")),
                        }
                    }
                    patch.links.push(link);
                }
                ridgecast_engine::headless::analysis_inputs::update(session, patch)
            })?
        })
        .await
    }
}

#[test]
fn service_area_clipping_mcp_preserves_rectangles() {
    use super::ServerOptions;
    use ridgecast_engine::analysis::fixtures::{service_report_network, service_report_run};
    use ridgecast_engine::headless::{EngineOptions, JobId, JobState, NetworkAccess};
    use ridgecast_engine::vector_layers::{VectorOverlay, parse_geojson};
    use serde_json::json;
    let cache = std::env::temp_dir().join(format!("ridgecast_area_parity_{}", std::process::id()));
    let server = RidgeCastServer::new(ServerOptions {
        engine: EngineOptions {
            access: NetworkAccess::Offline,
            workspace: Some(cache.clone()),
            cache_dir: Some(cache),
            ..Default::default()
        },
        ..Default::default()
    })
    .unwrap();
    let state = server.state();
    let id = state.sessions.create(None).unwrap();
    let coverage=state.sessions.with_mut(&id,|session|{
        service_report_network(session,&state.engine);
        session.mesh.config.vector_overlays.push(VectorOverlay{
            id:"district".into(),
            features:parse_geojson(r#"{"type":"Polygon","coordinates":[[[-78.754,43.248],[-78.746,43.248],[-78.746,43.252],[-78.754,43.252],[-78.754,43.248]]]}"#).unwrap().into(),..Default::default()
        });
        service_report_run(session,&state.engine,100.,false)
    }).unwrap();
    let cid = state.coverage.store(coverage).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let run = |params| {
        rt.block_on(server.find_coverage_gaps(Parameters(serde_json::from_value(params).unwrap())))
    };
    let mut request = json!({"session_id":id.as_str(),"coverage_id":cid.as_str(),"centre_lat":43.25,"centre_lon":-78.75,"radius_m":500.});
    let legacy = run(request.clone()).unwrap();
    assert!(legacy.0["gaps"].is_array());
    request["area_layer_id"] = json!("district");
    assert!(run(request).is_err());
    let job=run(json!({"session_id":id.as_str(),"coverage_id":cid.as_str(),"area_layer_id":"district","threshold_db":2.54})).unwrap();
    let job = JobId::from_client_string(job.0["job_id"].as_str().unwrap());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    loop {
        match state.jobs.report(&job).unwrap().state {
            JobState::Succeeded { result } => {
                assert_eq!(
                    result["area"]["service_study"]["minimum_margin_db_tenths"],
                    25
                );
                assert!(result["area"]["totals"]["served_km2"].as_f64().unwrap() > 0.);
                break;
            }
            JobState::Running { .. } => {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            other => panic!("{other:?}"),
        }
    }
}
