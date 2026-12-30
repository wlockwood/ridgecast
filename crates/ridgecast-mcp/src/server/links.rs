use super::{RidgeCastServer, invalid_request, session_id};
use crate::params::{
    DescribeLinksParams, EvaluateLinkParams, SignalAtPointParams, SolveLinksParams,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = links_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Experimental. Preview channel and tone assignments across enabled radios. Use apply=true to update the open session and invalidate links. Poll job_status, then solve_links and save_network if desired."
    )]
    async fn plan_channels(
        &self,
        Parameters(params): Parameters<crate::params::ChannelPlanParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        let id = session_id(&params.session_id);
        let job = self
            .state
            .jobs
            .spawn("plan_channels", params.session_id, move |ctx| {
                let pool = serde_json::from_value(params.pool).map_err(|e| e.to_string())?;
                ridgecast_engine::headless::channels::run(
                    &state.sessions,
                    &id,
                    &pool,
                    params.apply,
                    &ctx.token(),
                )
            })
            .map_err(invalid_request)?;
        Ok(Json(serde_json::json!({"job_id":job})))
    }
    #[tool(
        description = "Evaluate one radio path end to end and return the full link budget: path \
                       loss, received level, fade margin in both directions, Fresnel clearance, \
                       the noise floor the margin is measured against, and which terrain data \
                       answered. Each end is either a node in an open session or a bare \
                       coordinate. A link is only usable if both directions close."
    )]
    async fn evaluate_link(
        &self,
        Parameters(params): Parameters<EvaluateLinkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let reference = match params.reference.as_deref().unwrap_or("noise_floor") {
                "noise_floor" => ridgecast_engine::headless::ReferenceLevel::NoiseFloor,
                "sensitivity" => ridgecast_engine::headless::ReferenceLevel::Sensitivity,
                other => {
                    return Err(format!(
                        "unknown reference {other:?}; expected noise_floor or sensitivity"
                    ));
                }
            };

            let mut template = ridgecast_engine::headless::link::default_receiver();
            if let Some(height) = params.endpoint_antenna_height_m {
                template.antenna_height_agl = height;
            }

            // The session supplies the frequency and the noise model as well as
            // the nodes, so a path evaluated "in" a network is evaluated the way
            // that network is configured.
            let session = params
                .session_id
                .as_deref()
                .map(|raw| state.sessions.handle(&session_id(raw)))
                .transpose()?;
            let held = session
                .as_ref()
                .map(|handle| {
                    handle
                        .lock()
                        .map_err(|_| "the session is poisoned; close and reopen it".to_string())
                })
                .transpose()?;
            let mesh = held.as_ref().map(|session| &session.mesh);

            let from = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "origin",
                &template,
            )?;
            let to = ridgecast_engine::headless::link::resolved_or_coordinate(
                mesh,
                params.to.node.as_deref(),
                params.to.coordinate(),
                "destination",
                &template,
            )?;
            let frequency_mhz = params
                .frequency_mhz
                .or_else(|| mesh.map(|mesh| mesh.frequency_mhz))
                .unwrap_or(910.525);
            let ambient_noise = mesh
                .map(|mesh| mesh.config.ambient_noise.clone())
                .unwrap_or_default();

            // Everything needed is now owned, so the session lock goes back
            // before the propagation work starts. That work builds a terrain
            // profile and can block on a tile download; holding the lock across
            // it would stall every other call on this network for the duration,
            // for no benefit, exactly as the coverage path avoids doing.
            drop(held);

            ridgecast_engine::headless::evaluate_link(
                &state.engine,
                &from,
                &to,
                frequency_mhz,
                reference,
                &ambient_noise,
            )
        })
        .await
    }

    #[tool(
        description = "Work out what a receiver at one location would hear from at most the \
                       nearest 24 enabled nodes in an open network, and which evaluated node \
                       serves it best. Configured node ranges can skip paths; evaluation_scope \
                       reports the eligible, considered, evaluated and omitted counts. A negative \
                       result applies only to successfully evaluated paths. This answers 'how much \
                       coverage can someone expect at this address' without computing a coverage \
                       map: only the paths to that single point are evaluated, so it takes \
                       seconds. The answer depends heavily on the assumed receiver, which is \
                       reported back with it."
    )]
    async fn signal_at_point(
        &self,
        Parameters(params): Parameters<SignalAtPointParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let mut receiver = ridgecast_engine::headless::link::default_receiver();
            if let Some(height) = params.receiver_antenna_height_m {
                if !(0.0..=1000.0).contains(&height) {
                    return Err(format!(
                        "receiver_antenna_height_m must lie within 0..1000; got {height}"
                    ));
                }
                receiver.antenna_height_agl = height;
            }
            if let Some(gain) = params.receiver_antenna_gain_dbi {
                receiver.antenna_gain_dbi = gain;
            }
            if let Some(power) = params.receiver_tx_power_dbm {
                receiver.tx_power_dbm = power;
            }

            // Unlike the link tools this needs the mesh throughout, so it takes
            // an owned copy and releases the lock rather than holding it: up to
            // MAX_NODES_PER_POINT link budgets follow, any of which can block on
            // a terrain download.
            let handle = state.sessions.handle(&session_id(&params.session_id))?;
            let mesh = {
                let session = handle
                    .lock()
                    .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
                ridgecast_engine::graph::routing::MeshNetwork::from_state(session.mesh.to_state())
            };
            ridgecast_engine::headless::signal_at_point(
                &state.engine,
                &mesh,
                params.lat,
                params.lon,
                &receiver,
                &|| false,
            )
        })
        .await
    }

    #[tool(
        description = "Solve every plausible link in an open network and store the result in the \
                       session, returning a job handle. A freshly opened network has no links: \
                       they are a result of running the propagation model over each pair, not \
                       something stored in the file. Every analysis needs this first. Expect \
                       minutes on a network of any size, and a LiDAR download before the solve if \
                       measured surfaces are enabled. Poll job_status."
    )]
    async fn solve_links(
        &self,
        Parameters(params): Parameters<SolveLinksParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        let id = session_id(&params.session_id);
        // Fail now if the handle is wrong, rather than making a job that cannot run.
        let node_count = state
            .sessions
            .with(&id, |session| session.mesh.nodes().count())
            .map_err(invalid_request)?;

        let worker_state = state.clone();
        let label = format!("{} ({node_count} nodes)", params.session_id);
        let job = state
            .jobs
            .spawn("solve_links", label, move |context| {
                let outcome = ridgecast_engine::headless::links::run_solve(
                    &worker_state.engine,
                    &worker_state.sessions,
                    &id,
                    &context,
                )?;
                serde_json::to_value(outcome).map_err(|error| error.to_string())
            })
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "next_step": "Poll job_status. When it succeeds the session holds the links and \
                          analyze_network can run.",
        })))
    }

    #[tool(
        description = "Describe a network's solved links as a whole: how many there are, how \
                       strong they are, which are closest to failing, the longest and shortest, \
                       and which nodes are best connected. Answers questions like 'how many links \
                       do we have', 'how strong are our links' and 'what is our most connected \
                       node' without dumping every link — a 70-node network has hundreds, and \
                       reading them is not the same as understanding them. Use \
                       analyze_network with critical_links for the links whose loss would split \
                       the network."
    )]
    async fn describe_links(
        &self,
        Parameters(params): Parameters<DescribeLinksParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let handle = state.sessions.handle(&session_id(&params.session_id))?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            ridgecast_engine::headless::links::describe_links(&session)
        })
        .await
    }
}
