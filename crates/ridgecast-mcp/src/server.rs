//! The MCP server: tools mapped onto `ridgecast::headless`.
//!
//! This layer is deliberately thin. It parses arguments, resolves handles, moves
//! blocking work off the async runtime, and serialises the answer. Every decision
//! about *what* an operation means belongs in `ridgecast::headless`, so the
//! desktop application and this server cannot drift apart.
//!
//! # Blocking
//!
//! Almost nothing here is genuinely async. Terrain sampling, propagation and
//! network analysis are CPU- and I/O-bound synchronous code that can run for
//! minutes, so every call into the engine goes through
//! `RidgeCastServer::blocking`, which runs it on a plain OS thread (not
//! `tokio::task::spawn_blocking`; see that method for why). Calling the engine
//! directly from a handler would stall the runtime and stop the server answering
//! anything else, including a cancellation.

use crate::params::*;
use crate::paths::AllowedDirs;
use ridgecast::headless::{
    CoverageStore, Engine, EngineOptions, JobStore, Limitation, LimitationKind, LimitationLog,
    NetworkAccess, SessionId, SessionStore,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{ServerHandler, tool, tool_handler, tool_router};
use std::path::PathBuf;
use std::sync::Arc;

/// Everything the server owns, shared by every request.
pub struct ServerState {
    pub engine: Engine,
    pub sessions: SessionStore,
    pub jobs: JobStore,
    /// Finished coverage runs, retained so later operations can use their cells.
    pub coverage: CoverageStore,
    pub limitations: LimitationLog,
    pub allowed_dirs: AllowedDirs,
}

/// The MCP server.
#[derive(Clone)]
pub struct RidgeCastServer {
    state: Arc<ServerState>,
}

/// How the server was asked to start.
#[derive(Debug, Clone, Default)]
pub struct ServerOptions {
    pub allowed_dirs: Vec<PathBuf>,
    pub cache_dir: Option<PathBuf>,
    pub offline: bool,
    pub use_gpu: bool,
    /// Where the limitation log is written.
    pub limitation_log: Option<PathBuf>,
    /// Where workspace configuration is read from. `None` is the working directory.
    pub workspace: Option<PathBuf>,
}

impl RidgeCastServer {
    /// Builds the engine and stores. Fails if the cache or an `--allow-dir` cannot be resolved.
    ///
    /// Must be called outside any tokio runtime: engine start-up uses `reqwest::blocking`.
    pub fn new(options: ServerOptions) -> Result<Self, String> {
        let engine = Engine::new(EngineOptions {
            cache_dir: options.cache_dir,
            access: if options.offline {
                NetworkAccess::Offline
            } else {
                NetworkAccess::Online
            },
            use_gpu: options.use_gpu,
            workspace: options.workspace,
        })?;
        let limitations = LimitationLog::new(options.limitation_log.unwrap_or_else(|| {
            PathBuf::from(ridgecast::headless::limitations::DEFAULT_RELATIVE_PATH)
        }));
        let allowed_dirs = AllowedDirs::new(options.allowed_dirs)?;
        Ok(Self {
            state: Arc::new(ServerState {
                engine,
                sessions: SessionStore::new(),
                jobs: JobStore::new(),
                coverage: CoverageStore::new(),
                limitations,
                allowed_dirs,
            }),
        })
    }

    pub fn state(&self) -> &Arc<ServerState> {
        &self.state
    }

    /// Runs blocking engine work on a plain OS thread, off the async runtime.
    ///
    /// Deliberately `std::thread::spawn` rather than
    /// [`tokio::task::spawn_blocking`]. The engine reaches the network through
    /// `reqwest::blocking`, which builds and drops its own runtime and panics
    /// when it detects a surrounding tokio context — and a `spawn_blocking`
    /// thread still carries one. A thread spawned here carries none.
    ///
    /// One thread per call is fine: these operations run for seconds to minutes,
    /// so the cost of creating a thread does not register.
    async fn blocking<T, F>(&self, work: F) -> Result<T, ErrorData>
    where
        F: FnOnce(Arc<ServerState>) -> Result<T, String> + Send + 'static,
        T: Send + 'static,
    {
        let state = self.state.clone();
        let (finished, wait) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("ridgecast-tool".to_string())
            .spawn(move || {
                // A panic in engine code becomes a tool error rather than taking
                // the server down mid-session: this runs downloaded terrain and
                // user-authored networks through numeric models.
                let outcome =
                    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(state)));
                let _ = finished.send(outcome);
            })
            .map_err(|error| {
                ErrorData::internal_error(format!("could not start a worker thread: {error}"), None)
            })?;

        match wait.await {
            Ok(Ok(outcome)) => outcome.map_err(invalid_request),
            Ok(Err(_)) => Err(ErrorData::internal_error(
                "the operation panicked; see the server log on stderr".to_string(),
                None,
            )),
            Err(_) => Err(ErrorData::internal_error(
                "the operation ended without producing a result".to_string(),
                None,
            )),
        }
    }
}

impl RidgeCastServer {
    /// Runs blocking engine work and serialises its result for the wire.
    ///
    /// Tools answer with plain JSON rather than a typed `Json<T>` because that
    /// wrapper requires `schemars::JsonSchema`, and deriving it on the headless
    /// types would pull `schemars` into the desktop binary's dependency tree —
    /// the thing the separate MCP crate exists to prevent.
    async fn blocking_json<T, F>(&self, work: F) -> Result<Json<serde_json::Value>, ErrorData>
    where
        F: FnOnce(Arc<ServerState>) -> Result<T, String> + Send + 'static,
        T: serde::Serialize + Send + 'static,
    {
        let value = self.blocking(work).await?;
        serde_json::to_value(value).map(Json).map_err(|error| {
            ErrorData::internal_error(format!("could not serialise the result: {error}"), None)
        })
    }
}

/// The transmitters a coverage request actually covered.
///
/// An empty `nodes` means "every enabled node", which has to be expanded here so
/// the retained artifact records what was computed rather than an empty list.
fn node_ids_of(
    session: &ridgecast::headless::Session,
    request: &ridgecast::headless::CoverageRequest,
) -> Vec<ridgecast::graph::models::NodeId> {
    // Only an empty transmitter list means "every node". A run made entirely of
    // places computed no nodes at all, and saying it covered all of them would
    // be worse than saying none: the artifact is what later tools trust.
    if request.transmitters.is_empty() {
        return session
            .mesh
            .nodes()
            .filter(|node| node.enabled)
            .map(|node| node.id)
            .collect();
    }
    request
        .transmitters
        .iter()
        .filter_map(|transmitter| match transmitter {
            ridgecast::headless::CoverageTransmitter::Node(id) => Some(*id),
            ridgecast::headless::CoverageTransmitter::Place(_) => None,
        })
        .collect()
}

/// Builds the plain profile a chain search wants from a resolved endpoint.
///
/// `ChainSearch` needs both forms: the profile carries the name and position it
/// reports, the resolved form carries the radio parameters.
fn endpoint_profile(
    resolved: &ridgecast::graph::models::ResolvedNodeProfile,
) -> ridgecast::graph::models::NodeProfile {
    ridgecast::graph::models::NodeProfile {
        id: resolved.id,
        name: resolved.name.clone(),
        lat: resolved.lat,
        lon: resolved.lon,
        node_type: resolved.node_type.clone(),
        ..ridgecast::graph::models::NodeProfile::default()
    }
}

/// Turns a headless error into an MCP error.
///
/// These strings are written to be read by a model deciding what to do next, so
/// they are passed through unchanged rather than wrapped in a generic message.
fn invalid_request(message: String) -> ErrorData {
    ErrorData::invalid_request(message, None)
}

// Handles arrive from the client as plain strings. Rebuilding them cannot fail:
// an unknown handle is caught by the lookup that follows, which is where a "no
// such session" error reads correctly.
fn session_id(raw: &str) -> SessionId {
    SessionId::from_client_string(raw)
}

fn coverage_id(raw: &str) -> ridgecast::headless::CoverageId {
    ridgecast::headless::CoverageId::from_client_string(raw)
}

fn job_id(raw: &str) -> ridgecast::headless::JobId {
    ridgecast::headless::JobId::from_client_string(raw)
}

#[tool_router]
impl RidgeCastServer {
    // ---------------------------------------------------------------- sessions

    #[tool(
        description = "Open a RidgeCast network file and return a session handle. Nothing is \
                       loaded automatically, so this is how work on an existing network starts. \
                       The file is read into memory and never written back unless save_network is \
                       called with an explicit path."
    )]
    async fn open_network(
        &self,
        Parameters(params): Parameters<OpenNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".json", ".yaml", ".yml"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = state.sessions.open(&path)?;
            let summary = state.sessions.with(&id, |session| session.summary())?;
            let mut value = serde_json::to_value(&summary).map_err(|error| error.to_string())?;
            if summary.migrated_on_load
                && let Some(object) = value.as_object_mut()
            {
                object.insert(
                    "note".to_string(),
                    serde_json::Value::String(
                        "This file used the older string node IDs and was migrated on load. \
                         Saving it will write the migrated form."
                            .to_string(),
                    ),
                );
            }
            Ok(value)
        })
        .await
    }

    #[tool(
        description = "Create a new empty network in memory and return a session handle. Nothing \
                       reaches disk until save_network is called."
    )]
    async fn create_network(
        &self,
        Parameters(params): Parameters<CreateNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = state.sessions.create(params.frequency_mhz)?;
            state.sessions.with(&id, |session| session.summary())
        })
        .await
    }

    #[tool(description = "List every network currently open in this server.")]
    async fn list_sessions(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| state.sessions.list()).await
    }

    #[tool(
        description = "Describe an open network: totals, extent, and optionally every node and \
                       calculated link. Use this to find node names and IDs before referring to \
                       them."
    )]
    async fn describe_network(
        &self,
        Parameters(params): Parameters<DescribeNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            state.sessions.with(&id, |session| {
                let mut value = serde_json::json!({
                    "summary": session.summary(),
                    "systems": ridgecast::headless::network::system_views(&session.mesh),
                });
                if params.include_nodes.unwrap_or(true) {
                    value["nodes"] = serde_json::to_value(
                        ridgecast::headless::network::node_views(&session.mesh),
                    )
                    .unwrap_or(serde_json::Value::Null);
                }
                if params.include_links.unwrap_or(false) {
                    value["links"] = serde_json::to_value(
                        ridgecast::headless::network::link_views(&session.mesh),
                    )
                    .unwrap_or(serde_json::Value::Null);
                }
                value
            })
        })
        .await
    }

    #[tool(
        description = "Write an open network to a file. Refuses to replace an existing file \
                       unless overwrite is true, so a guessed path cannot destroy someone's work."
    )]
    async fn save_network(
        &self,
        Parameters(params): Parameters<SaveNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".json", ".yaml", ".yml"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let written = state
                .sessions
                .save(&id, &path, params.overwrite.unwrap_or(false))?;
            Ok(serde_json::json!({
                "saved_to": written,
                "format": if ridgecast::network_file::path_is_json(&written) { "json" } else { "yaml" },
            }))
        })
        .await
    }

    #[tool(
        description = "Close a session and forget it. Reports whether it had unsaved changes, \
                       which are lost."
    )]
    async fn close_session(
        &self,
        Parameters(params): Parameters<SessionParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let had_unsaved = state.sessions.close(&id)?;
            Ok(serde_json::json!({
                "closed": params.session_id,
                "had_unsaved_changes": had_unsaved,
            }))
        })
        .await
    }

    #[tool(
        description = "Merge another saved RidgeCast network into an open one. Nodes are matched \
                       by name, so an incoming node whose name already exists is skipped rather \
                       than duplicated. Changes memory only."
    )]
    async fn merge_network(
        &self,
        Parameters(params): Parameters<MergeNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".json", ".yaml", ".yml"])
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            state.sessions.with_mut(&id, |session| {
                ridgecast::headless::network::merge_from_file(session, &path)
            })?
        })
        .await
    }

    // ------------------------------------------------------------------- nodes

    #[tool(
        description = "Add nodes to an open network. Every node is validated before any is \
                       added, so a bad entry does not leave the network half-edited. Changes \
                       memory only."
    )]
    async fn add_nodes(
        &self,
        Parameters(params): Parameters<AddNodesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let nodes: Vec<ridgecast::headless::NewNode> =
                params.nodes.into_iter().map(Into::into).collect();
            state.sessions.with_mut(&id, |session| {
                ridgecast::headless::network::add_nodes(session, nodes)
            })?
        })
        .await
    }

    #[tool(
        description = "Change one node in an open network. Only the fields given are altered. \
                       Reports each change in words. Changes memory only."
    )]
    async fn update_node(
        &self,
        Parameters(params): Parameters<UpdateNodeParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let patch = params.to_patch();
            let node_id = state.sessions.resolve_node(&id, &params.node)?;
            state.sessions.with_mut(&id, |session| {
                ridgecast::headless::network::update_node(session, node_id, &patch)
            })?
        })
        .await
    }

    #[tool(
        description = "Remove nodes from an open network, along with every link that touched \
                       them. Changes memory only."
    )]
    async fn remove_nodes(
        &self,
        Parameters(params): Parameters<RemoveNodesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let mut ids = Vec::with_capacity(params.nodes.len());
            for reference in &params.nodes {
                ids.push(state.sessions.resolve_node(&id, reference)?);
            }
            state.sessions.with_mut(&id, |session| {
                ridgecast::headless::network::remove_nodes(session, &ids)
            })?
        })
        .await
    }

    // ----------------------------------------------------------------- queries

    #[tool(
        description = "Read the terrain, land cover, measured surface and population density at \
                       one point. Downloads terrain if it is not cached, so the first call in a \
                       new area can take a while."
    )]
    async fn query_point(
        &self,
        Parameters(params): Parameters<QueryPointParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            ridgecast::headless::query::point_report(
                &state.engine,
                params.lat,
                params.lon,
                params.population_radius_m.unwrap_or(1_000.0),
            )
        })
        .await
    }

    #[tool(
        description = "Sample the ground between two points: elevation, land-cover class and \
                       clutter height at each step, plus the highest point along the way. This is \
                       terrain only and says nothing about whether a radio path would work; use \
                       evaluate_link for that."
    )]
    async fn terrain_profile(
        &self,
        Parameters(params): Parameters<TerrainProfileParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            ridgecast::headless::query::terrain_profile(
                &state.engine,
                (params.from_lat, params.from_lon),
                (params.to_lat, params.to_lon),
                params.samples,
            )
        })
        .await
    }

    #[tool(
        description = "Report how much terrain would have to be downloaded before an area can be \
                       worked on. Call this before starting a site scan over unfamiliar ground so \
                       the person can be told the cost instead of waiting in the dark."
    )]
    async fn terrain_readiness(
        &self,
        Parameters(params): Parameters<TerrainReadinessParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let bounds = params.area.resolve().map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let never_cancelled =
                std::sync::atomic::AtomicU64::new(ridgecast::repeater_path::ACTIVE);
            ridgecast::headless::query::terrain_readiness(&state.engine, bounds, &never_cancelled)
        })
        .await
    }

    // -------------------------------------------------------- link evaluation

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
                "noise_floor" => ridgecast::headless::ReferenceLevel::NoiseFloor,
                "sensitivity" => ridgecast::headless::ReferenceLevel::Sensitivity,
                other => {
                    return Err(format!(
                        "unknown reference {other:?}; expected noise_floor or sensitivity"
                    ));
                }
            };

            let mut template = ridgecast::headless::link::default_receiver();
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

            let from = ridgecast::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "origin",
                &template,
            )?;
            let to = ridgecast::headless::link::resolved_or_coordinate(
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

            ridgecast::headless::evaluate_link(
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
        description = "Start a bounded CPU co-channel interference scenario for one desired link and return a cancellable job. Reports legacy SNR, desired signal, selected background, each named transmitter's received/coupled power and scenario SINR separately. Explicit background policy prevents measured interference being counted twice. Poll job_status; adjacent-channel receiver desense is not modeled."
    )]
    async fn start_interference_scenario(
        &self,
        Parameters(params): Parameters<StartInterferenceScenarioParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            use ridgecast::engine::interference::{BackgroundPolicy, CoChannelInterferer, CoChannelScenario};
            let policy = match params.background_policy.as_str() {
                "selected_floor_includes_interferers" => BackgroundPolicy::SelectedFloorIncludesInterferers,
                "selected_floor_excludes_interferers" => BackgroundPolicy::SelectedFloorExcludesInterferers,
                "modeled_without_occupancy" => BackgroundPolicy::ModeledWithoutOccupancy,
                _ => return Err("unknown background_policy; declare whether the floor includes these interferers or use modeled_without_occupancy".into()),
            };
            if params.interferers.len() > ridgecast::engine::interference::MAX_INTERFERERS {
                return Err("co-channel scenarios are limited to 64 named interferers".into());
            }
            let id = session_id(&params.session_id);
            let request = state.sessions.with(&id, |session| {
                let template = ridgecast::headless::link::default_receiver();
                let resolve = |endpoint: &EndpointParam, label| ridgecast::headless::link::resolved_or_coordinate(Some(&session.mesh), endpoint.node.as_deref(), endpoint.coordinate(), label, &template);
                let from = resolve(&params.from, "desired transmitter")?;
                let to = resolve(&params.to, "scenario receiver")?;
                let mut interferers = Vec::new();
                for input in params.interferers {
                    let node = ridgecast::headless::session::resolve_node_in(&session.mesh, &input.node)?;
                    let transmitter = session.mesh.resolve_node(node).ok_or_else(|| format!("interferer node {node} is missing"))?;
                    interferers.push(CoChannelInterferer {id: node.to_string(), name: transmitter.name.clone(), transmitter, overlap_fraction: input.overlap_fraction});
                }
                let scenario = CoChannelScenario {background_policy: policy, interferers};
                scenario.validate()?;
                Ok::<_, String>(ridgecast::headless::interference::ScenarioRequest {desired_transmitter: from, receiver: to,
                    frequency_mhz: params.frequency_mhz.unwrap_or(session.mesh.frequency_mhz), ambient_noise: session.mesh.config.ambient_noise.clone(),
                    settings: ridgecast::headless::link::LinkEvaluationSettings::snapshot(&state.engine), scenario})
            })??;
            let worker_state = state.clone();
            let job = state.jobs.spawn("interference_scenario", "Named co-channel link scenario", move |context| {
                let result = ridgecast::headless::interference::run(&worker_state.engine, &request, &context.token())?;
                context.check()?;
                serde_json::to_value(result).map_err(|e| e.to_string())
            })?;
            Ok(serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job interrupts the scenario without editing the network."}))
        }).await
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
            let mut receiver = ridgecast::headless::link::default_receiver();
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
                ridgecast::graph::routing::MeshNetwork::from_state(session.mesh.to_state())
            };
            ridgecast::headless::signal_at_point(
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
        description = "Look up a US street address online through the Census geocoder, or use a \
                       two-letter US state code to get an approximate state center offline for \
                       orientation. For cities, businesses, parks and landmarks, use your own \
                       sources. Cite the source of any coordinates and have the person confirm \
                       them before a long run. Use actual site coordinates for radio predictions."
    )]
    async fn resolve_place(
        &self,
        Parameters(params): Parameters<ResolvePlaceParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let access = if state.engine.is_offline() {
                NetworkAccess::Offline
            } else {
                NetworkAccess::Online
            };
            Ok(ridgecast::headless::resolve_place(&params.query, access))
        })
        .await
    }

    // ------------------------------------------------------------ site finding

    #[tool(
        description = "Export candidates from a saved Site Finder JSON scan as CSV or GeoJSON, retaining original radio/model/provenance and evaluated origins. Explicit full/top_k/selected scope; returns a cancellable job handle."
    )]
    async fn export_site_candidates(
        &self,
        Parameters(params): Parameters<ExportSiteCandidatesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        use ridgecast::site_export::{CandidateExportFormat, CandidateExportScope};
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
            let scan = ridgecast::site_export::load_results_json(&source_path).map_err(|error| error.to_string())?;
            let control = ridgecast::export_job::ExportControl { flag: context.cancel_flag() };
            let count = ridgecast::site_export::export_candidates(&scan, &scope, format, &destination, &control).map_err(|error| error.to_string())?;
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
    async fn start_site_finder(
        &self,
        Parameters(params): Parameters<StartSiteFinderParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let bounds = params.area.resolve().map_err(invalid_request)?;
        let state = self.state.clone();

        // Everything that needs the session is read here, before the job starts,
        // so the job owns only plain data and cannot be affected by later edits.
        let (frequency_mhz, thresholds, radio, ambient_noise) = match params.session_id.as_deref() {
            Some(raw) => state
                .sessions
                .with(&session_id(raw), |session| {
                    let mut radio =
                        ridgecast::engine::site_assumptions::SiteFinderRadioAssumptions::default();
                    for (reference, profile) in [
                        (&params.transmitter_system_id, &mut radio.transmitter),
                        (&params.receiver_system_id, &mut radio.receiver),
                    ] {
                        if let Some(reference) = reference {
                            let id = ridgecast::headless::session::resolve_system_in(
                                &session.mesh,
                                reference,
                            )?;
                            let system = session
                                .mesh
                                .system_for_selection(&id)
                                .ok_or_else(|| format!("System profile {id:?} is unavailable"))?;
                            *profile = ridgecast::graph::models::NodeProfile::default()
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
                )
            }
        };

        let mut search = ridgecast::headless::SiteSearch::new(
            bounds,
            params.frequency_mhz.unwrap_or(frequency_mhz),
        );
        search.snr_good_db = thresholds.0;
        search.radio = radio;
        search.ambient_noise = ambient_noise;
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
                "highest" => ridgecast::engine::site_finder::SiteSampleMode::HexHighest,
                "centre" | "center" => ridgecast::engine::site_finder::SiteSampleMode::HexCenter,
                "average" => ridgecast::engine::site_finder::SiteSampleMode::HexAverage,
                "highest_land_cover" => {
                    ridgecast::engine::site_finder::SiteSampleMode::HexHighestLandCover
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
                .map(ridgecast::headless::sites::parse_served_threshold)
                .transpose()
                .map_err(invalid_request)?
                .unwrap_or_default();
            excluded_cells = artifact.usable_cells().count();
            search.existing_coverage = Some(ridgecast::headless::sites::exclude_existing(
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

        let estimated_cells = search.estimated_cells();
        let label = format!(
            "{:.0} m cells over {:.3},{:.3} to {:.3},{:.3}",
            search.resolution_m, bounds.min_lat, bounds.min_lon, bounds.max_lat, bounds.max_lon
        );
        // The job outlives this call, so it holds its own handle on the state
        // rather than borrowing the one used to register it.
        let worker_state = state.clone();
        let job = state
            .jobs
            .spawn("site_finder", label, move |context| {
                let outcome = ridgecast::headless::sites::run_search(
                    &worker_state.engine,
                    &search,
                    &context,
                )?;
                serde_json::to_value(outcome).map_err(|error| error.to_string())
            })
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "estimated_cells": estimated_cells,
            "excluded_served_cells": excluded_cells,
            "next_step": "Poll job_status with this job_id. A scan of this size typically takes \
                          minutes; terrain downloads happen first and are reported as a phase.",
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
            (Some(allowed), None) => ridgecast::headless::repeater::parse_allowed_classes(allowed)
                .map_err(invalid_request)?,
            (None, Some(excluded)) => {
                ridgecast::headless::repeater::allowed_classes_excluding(excluded)
                    .map_err(invalid_request)?
            }
            (None, None) => ridgecast::headless::repeater::default_allowed_classes(),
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

            let template_base = ridgecast::headless::link::default_receiver();
            let from = ridgecast::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "route start",
                &template_base,
            )
            .map_err(invalid_request)?;
            let to = ridgecast::headless::link::resolved_or_coordinate(
                mesh,
                params.to.node.as_deref(),
                params.to.coordinate(),
                "route end",
                &template_base,
            )
            .map_err(invalid_request)?;

            // A relay is a plain omnidirectional repeater, not a copy of an
            // endpoint that may be aimed at something or locked to a target.
            let mut template = from.clone();
            template.antenna_directional = false;
            template.antenna_azimuth_target_id = None;
            template.node_type = ridgecast::graph::models::NodeType::Repeater;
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
                supplied.push(ridgecast::repeater_path::SuppliedRepeaterCandidate {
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
                    let id = ridgecast::headless::session::resolve_node_in(mesh, reference)
                        .map_err(invalid_request)?;
                    let node = mesh.get_node(id).ok_or_else(|| {
                        invalid_request("Resolved candidate node is unavailable".to_string())
                    })?;
                    supplied.push(ridgecast::repeater_path::SuppliedRepeaterCandidate {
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
                    ridgecast::repeater_path::RepeaterCandidateMode::Corridor
                }
                "supplied" => ridgecast::repeater_path::RepeaterCandidateMode::Supplied(supplied),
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
                    |polygon| ridgecast::repeater_path::RepeaterExclusionPolygon {
                        id: polygon.id.clone(),
                        vertices: polygon
                            .vertices
                            .iter()
                            .map(|point| (point[0], point[1]))
                            .collect(),
                    },
                )
                .collect();
            ridgecast::headless::ChainSearch {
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
                let outcome = ridgecast::headless::repeater::run_search(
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

    // ------------------------------------------------------- links and analysis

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
                let outcome = ridgecast::headless::links::run_solve(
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
        description = "Find where a network falls short over a service area: the weak spots, \
                       ranked by size, each with its extent, population and nearest node. This \
                       is the question 'if I am trying to cover X, what are our weak spots right \
                       now' — different from how much is covered in total, and from where to put \
                       a new node. Needs a coverage_id spanning the area; ground the coverage \
                       never evaluated is reported as unknown rather than counted as a gap."
    )]
    async fn find_coverage_gaps(
        &self,
        Parameters(params): Parameters<FindCoverageGapsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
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
                .unwrap_or_else(|| ridgecast::headless::gaps::default_threshold(&session));
            ridgecast::headless::gaps::find_gaps(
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
        description = "Find nodes by name or area without listing the whole network. Use this \
                       rather than describe_network when you are looking for particular nodes: a \
                       large network is tens of kilobytes of JSON and reading it all to find one \
                       node wastes the context you need for the actual work."
    )]
    async fn find_nodes(
        &self,
        Parameters(params): Parameters<FindNodesParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let area: Option<ridgecast::headless::Bounds> = params.area.clone().map(Into::into);
            if let Some(area) = &area {
                area.validate()?;
            }
            let needle = params
                .name_contains
                .as_deref()
                .map(|text| text.trim().to_lowercase());
            let limit = params.limit.unwrap_or(50).clamp(1, 500);

            let handle = state.sessions.handle(&session_id(&params.session_id))?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;

            let matched: Vec<ridgecast::headless::NodeView> =
                ridgecast::headless::network::node_views(&session.mesh)
                    .into_iter()
                    .filter(|node| {
                        needle.as_ref().is_none_or(|needle| {
                            node.name.to_lowercase().contains(needle)
                                || node
                                    .shortname
                                    .as_deref()
                                    .is_some_and(|short| short.to_lowercase().contains(needle))
                        })
                    })
                    .filter(|node| {
                        area.as_ref().is_none_or(|area| {
                            node.lat >= area.min_lat
                                && node.lat <= area.max_lat
                                && node.lon >= area.min_lon
                                && node.lon <= area.max_lon
                        })
                    })
                    .collect();
            let total = matched.len();
            Ok(serde_json::json!({
                "matched": total,
                "returned": total.min(limit),
                "truncated": total > limit,
                "nodes": matched.into_iter().take(limit).collect::<Vec<_>>(),
            }))
        })
        .await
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
            ridgecast::headless::links::describe_links(&session)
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
                       best_unit coverage_id adds the population and coverage cells each \
                       failure costs, but does NOT change the order: rows stay ranked by \
                       topological severity, so the row that strands the most people may not \
                       be first. Read population_lost rather than the position."
    )]
    async fn analyze_network(
        &self,
        Parameters(params): Parameters<AnalyzeNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let kind = ridgecast::headless::AnalysisKind::from_slug(&params.analysis).ok_or_else(
                || {
                    format!(
                        "unknown analysis {:?}; expected one of: {}",
                        params.analysis,
                        ridgecast::headless::AnalysisKind::ALL
                            .iter()
                            .map(|kind| kind.slug())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )
                },
            )?;
            let mut request = ridgecast::headless::AnalysisRequest::new(kind);
            if let Some(margin) = params.minimum_margin_db {
                request.minimum_margin_db = margin;
                request.overrides.minimum_margin_db = Some(margin);
            }
            if let Some(goal) = params.route_goal.as_deref() {
                request.route_goal =
                    ridgecast::headless::RouteGoal::from_slug(goal).ok_or_else(|| {
                        format!(
                            "unknown route_goal {goal:?}; expected one of: {}",
                            ridgecast::headless::RouteGoal::ALL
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
            for (reference, slot) in [
                (params.source.as_deref(), 0usize),
                (params.destination.as_deref(), 1),
                (params.failed_node.as_deref(), 2),
            ] {
                if let Some(reference) = reference {
                    let node = state.sessions.resolve_node(&id, reference)?;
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
                request.overrides.disjoint_mode=Some(match mode {"edge"=>ridgecast::analysis::disjoint::DisjointMode::Edge,"node"=>ridgecast::analysis::disjoint::DisjointMode::Node,"risk"=>ridgecast::analysis::disjoint::DisjointMode::Risk,_=>return Err("independence_mode must be edge, node or risk".into())});
            }
            if let Some(direction)=params.service_direction.as_deref() {
                request.overrides.direction=Some(match direction {"two_way"=>ridgecast::analysis::sweep::ServiceDirection::TwoWay,"uplink"=>ridgecast::analysis::sweep::ServiceDirection::Uplink,"downlink"=>ridgecast::analysis::sweep::ServiceDirection::Downlink,_=>return Err("service_direction must be two_way, uplink or downlink".into())});
            }
            request.ignore_endpoint_risk=params.ignore_endpoint_risk.unwrap_or(true);
            request.risk_pool_cap=params.risk_pool_cap.unwrap_or(64);
            for candidate in params.candidates.as_deref().unwrap_or_default() {request.candidate_ids.push(state.sessions.resolve_node(&id,candidate)?);}
            if let Some(raw) = params.coverage_id.as_deref() {
                let artifact = state.coverage.get(&coverage_id(raw))?;
                if !artifact.has_node_margins() {
                    return Err(format!(
                        "coverage {raw} was computed with the {:?} merge mode, which does not \
                         retain per-node margins. Service loss cannot be measured from it: \
                         re-run start_coverage with merge_mode: \"best_unit\".",
                        artifact.merge_mode
                    ));
                }
                request.coverage = Some(artifact);
                // The engine's manager, which has its tiles loaded. Without it
                // the sweep reports population_lost as unmeasured rather than
                // inventing a zero.
                request.population = Some(state.engine.population().clone());
            }

            let handle = state.sessions.handle(&id)?;
            let session = handle
                .lock()
                .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
            if let Some(coverage) = &request.coverage { coverage.validate_binding(&session, &state.engine)?; }
            if params.as_job==Some(true) || matches!(kind,ridgecast::headless::AnalysisKind::FacilityService|ridgecast::headless::AnalysisKind::RankCandidates) {
                // A job analyses a frozen copy, so later session edits (including a re-solve)
                // cannot change a running analysis; the lock is released before the job starts.
                let frozen=ridgecast::headless::Session {id:session.id.clone(),origin:session.origin.clone(),dirty:session.dirty,migrated_on_load:session.migrated_on_load,
                    solve_generation:session.solve_generation,
                    mesh:ridgecast::graph::routing::MeshNetwork::from_state(session.mesh.to_state())};
                drop(session);
                let worker_state=state.clone();
                let job=state.jobs.spawn("network_analysis",kind.slug(),move |context| {
                    let report=ridgecast::headless::analyze::run_with_engine(&frozen,&request,&context.token(),&worker_state.engine)?;
                    context.check()?;
                    serde_json::to_value(report).map_err(|e|e.to_string())
                })?;
                Ok(serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job stops this immutable, nonmutating analysis."}))
            } else {
                serde_json::to_value(ridgecast::headless::analyze::run_with_engine(&session,&request,&ridgecast::analysis::jobs::CancellationToken::new(),&state.engine)?).map_err(|e|e.to_string())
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
            let mut patch = ridgecast::headless::analysis_inputs::AnalysisInputsPatch {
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
                    let source = ridgecast::headless::session::resolve_node_in(
                        &session.mesh,
                        &input.source,
                    )?;
                    let target = ridgecast::headless::session::resolve_node_in(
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
                        .unwrap_or(ridgecast::analysis::assumptions::DirectedLinkAssumption {
                            source_id: source,
                            target_id: target,
                            ..Default::default()
                        });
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
                ridgecast::headless::analysis_inputs::update(session, patch)
            })?
        })
        .await
    }

    // ---------------------------------------------------------------- coverage

    #[tool(
        description = "Generate a coverage map for one or more transmitters and return a job \
                       handle. Reports area and population reached per signal band, and the \
                       extent covered. This is the expensive operation: every cell needs a \
                       terrain profile, so expect minutes. For a single place, signal_at_point is \
                       seconds instead. Poll job_status."
    )]
    async fn start_coverage(
        &self,
        Parameters(params): Parameters<StartCoverageParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        let id = session_id(&params.session_id);

        let mut receiver = ridgecast::headless::link::default_receiver();
        if let Some(height) = params.receiver_antenna_height_m {
            if !(0.0..=1000.0).contains(&height) {
                return Err(invalid_request(format!(
                    "receiver_antenna_height_m must lie within 0..1000; got {height}"
                )));
            }
            receiver.antenna_height_agl = height;
        }
        if let Some(gain) = params.receiver_antenna_gain_dbi {
            receiver.antenna_gain_dbi = gain;
        }
        if let Some(power) = params.receiver_tx_power_dbm {
            receiver.tx_power_dbm = power;
        }

        let mut request = ridgecast::headless::CoverageRequest::new(receiver);
        if let Some(resolution) = params.resolution_m {
            request.resolution_m = resolution;
        }
        if let Some(range) = params.range_m {
            request.range_m = range;
        }
        if let Some(sweep) = params.angular_resolution_deg {
            request.angular_resolution_deg = sweep;
        }
        request.mode = match params.direction.as_deref().unwrap_or("tx") {
            "tx" => ridgecast::jobs::CoverageMode::TxCoverage,
            "rx" => ridgecast::jobs::CoverageMode::RxCoverage,
            "two_way" => ridgecast::jobs::CoverageMode::TwoWayCoverage,
            other => {
                return Err(invalid_request(format!(
                    "unknown direction {other:?}; expected tx, rx or two_way"
                )));
            }
        };
        request.merge_mode = match params.merge_mode.as_deref().unwrap_or("max_margin") {
            "max_margin" => ridgecast::jobs::CoverageMergeMode::MaxFadeMargin,
            "best_unit" => ridgecast::jobs::CoverageMergeMode::BestUnit,
            "redundancy" => ridgecast::jobs::CoverageMergeMode::Redundancy,
            "unique" => ridgecast::jobs::CoverageMergeMode::UniqueCoverage,
            other => {
                return Err(invalid_request(format!(
                    "unknown merge_mode {other:?}; expected max_margin, best_unit, redundancy or \
                     unique"
                )));
            }
        };
        request.accept_terrain_budget = params.accept_terrain_budget.unwrap_or(false);
        request.include_cells = params.include_cells.unwrap_or(false);

        // Node references resolve now, so a typo fails immediately rather than
        // becoming a job that fails later.
        let mut transmitters: Vec<ridgecast::headless::CoverageTransmitter> = Vec::new();
        if let Some(references) = &params.nodes {
            for reference in references {
                transmitters.push(ridgecast::headless::CoverageTransmitter::Node(
                    state
                        .sessions
                        .resolve_node(&id, reference)
                        .map_err(invalid_request)?,
                ));
            }
        }
        for point in params.points.iter().flatten() {
            transmitters.push(ridgecast::headless::CoverageTransmitter::Place(
                ridgecast::headless::PlaceTransmitter {
                    name: point.name.clone(),
                    lat: point.lat,
                    lon: point.lon,
                    antenna_height_m: point.antenna_height_m,
                    tx_power_dbm: point.tx_power_dbm,
                    antenna_gain_dbi: point.antenna_gain_dbi,
                },
            ));
        }
        request.transmitters = transmitters;

        // With no explicit transmitters the run covers every enabled node, so that is the
        // count to validate and size against.
        let node_count = if request.transmitters.is_empty() {
            state
                .sessions
                .with(&id, |session| {
                    session.mesh.nodes().filter(|node| node.enabled).count()
                })
                .map_err(invalid_request)?
        } else {
            request.transmitters.len()
        };
        request.validate(node_count).map_err(invalid_request)?;
        let estimated_cells = request.estimated_cells(node_count);

        let worker_state = state.clone();
        // The caller's own references, which is what it will recognise in a
        // job listing; the resolved IDs mean nothing to it.
        let mut named: Vec<String> = params.nodes.clone().unwrap_or_default();
        named.extend(params.points.iter().flatten().map(|p| p.name.clone()));
        // Naming the transmitters, not just counting them: several coverage
        // jobs often run at once while comparing candidate sites, and a list of
        // identical "1 node(s) at 250 m" labels leaves the caller matching
        // results back to places by job id alone, which is easy to get wrong.
        let label = match named.len() {
            0 => format!("{node_count} node(s) at {:.0} m", request.resolution_m),
            1..=3 => format!("{} at {:.0} m", named.join(", "), request.resolution_m),
            _ => format!(
                "{} and {} more at {:.0} m",
                named[..2].join(", "),
                named.len() - 2,
                request.resolution_m
            ),
        };
        let job = state
            .jobs
            .spawn("coverage", label, move |context| {
                // The session is read under its lock into an owned snapshot, then
                // released: the run takes minutes and must not block other work
                // on the same network.
                let handle = worker_state.sessions.handle(&id)?;
                let snapshot = {
                    let session = handle
                        .lock()
                        .map_err(|_| "the session is poisoned; close and reopen it".to_string())?;
                    ridgecast::headless::Session {
                        id: session.id.clone(),
                        origin: session.origin.clone(),
                        migrated_on_load: session.migrated_on_load,
                        dirty: session.dirty,
                        solve_generation: session.solve_generation,
                        mesh: ridgecast::graph::routing::MeshNetwork::from_state(
                            session.mesh.to_state(),
                        ),
                    }
                };
                let (mut outcome, cells) = ridgecast::headless::coverage::run_coverage(
                    &worker_state.engine,
                    &snapshot,
                    &request,
                    &context,
                )?;

                // Retained so exporting, ranking sites by coverage added, and the
                // coverage-index analyses can use these cells without paying for
                // the run again.
                let bounds = outcome.bounds;
                let provenance = outcome
                    .frozen_provenance
                    .take()
                    .ok_or("Coverage run did not retain its frozen input provenance")?;
                let coverage_id =
                    worker_state
                        .coverage
                        .store(ridgecast::headless::CoverageArtifact {
                            id: ridgecast::headless::CoverageId::placeholder(),
                            session_id: snapshot.id.clone(),
                            cells,
                            resolution_m: request.resolution_m,
                            range_m: request.range_m,
                            snr_good: snapshot.mesh.config.snr_color_good,
                            snr_fair: snapshot.mesh.config.snr_color_fair,
                            snr_marginal: snapshot.mesh.config.snr_color_marginal,
                            merge_mode: request.merge_mode,
                            node_ids: node_ids_of(&snapshot, &request),
                            created_unix: ridgecast::timestamp::now_unix_seconds(),
                            bounds,
                            provenance: Some(provenance),
                        })?;

                let mut value = serde_json::to_value(outcome).map_err(|error| error.to_string())?;
                if let Some(object) = value.as_object_mut() {
                    object.insert(
                        "coverage_id".to_string(),
                        serde_json::json!(coverage_id.as_str()),
                    );
                    object.insert(
                        "coverage_id_note".to_string(),
                        serde_json::json!(
                            "Pass this to export_gis, or to start_site_finder as \
                             exclude_coverage_from, to reuse these cells without recomputing."
                        ),
                    );
                }
                Ok(value)
            })
            .map_err(invalid_request)?;

        Ok(Json(serde_json::json!({
            "job_id": job,
            "estimated_cells": estimated_cells.round(),
            "next_step": "Poll job_status. Terrain downloads happen first and are reported as a \
                          phase.",
        })))
    }

    #[tool(
        description = "Work out how high the antennas have to be for a path to work: the inverse \
                       of evaluate_link. Aim for a fade margin or for 60% Fresnel clearance. \
                       Answers in seconds, because it reuses one terrain profile across every \
                       height it tries. The heights are what the radio needs; whether a structure \
                       that tall can be built there is a separate question."
    )]
    async fn solve_antenna_height(
        &self,
        Parameters(params): Parameters<SolveAntennaHeightParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let goal = match (params.target_margin_db, params.aim_for_fresnel) {
                (Some(_), Some(true)) => {
                    return Err(
                        "give either target_margin_db or aim_for_fresnel, not both".to_string()
                    );
                }
                (Some(margin), _) => ridgecast::headless::HeightGoal::FadeMargin(margin),
                (None, Some(true)) => ridgecast::headless::HeightGoal::Fresnel60,
                (None, _) => {
                    return Err(
                        "give target_margin_db, or aim_for_fresnel: true, so the solve has a target"
                            .to_string(),
                    );
                }
            };
            let mut request = ridgecast::headless::HeightSolveRequest::new(goal);
            if let Some(raise) = params.raise.as_deref() {
                request.raise =
                    ridgecast::headless::RaiseWhich::from_slug(raise).ok_or_else(|| {
                        format!(
                            "unknown raise {raise:?}; expected one of: {}",
                            ridgecast::headless::RaiseWhich::ALL
                                .iter()
                                .map(|which| which.slug())
                                .collect::<Vec<_>>()
                                .join(", ")
                        )
                    })?;
            }
            if let Some(ceiling) = params.max_height_m {
                request.max_height_m = ceiling;
            }
            request.reference = match params.reference.as_deref().unwrap_or("noise_floor") {
                "noise_floor" => ridgecast::headless::ReferenceLevel::NoiseFloor,
                "sensitivity" => ridgecast::headless::ReferenceLevel::Sensitivity,
                other => {
                    return Err(format!(
                        "unknown reference {other:?}; expected noise_floor or sensitivity"
                    ));
                }
            };

            let template = ridgecast::headless::link::default_receiver();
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

            let from = ridgecast::headless::link::resolved_or_coordinate(
                mesh,
                params.from.node.as_deref(),
                params.from.coordinate(),
                "origin",
                &template,
            )?;
            let to = ridgecast::headless::link::resolved_or_coordinate(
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

            ridgecast::headless::heights::solve(
                &state.engine,
                &from,
                &to,
                frequency_mhz,
                &request,
                &ambient_noise,
            )
        })
        .await
    }

    #[tool(
        description = "Inspect or explicitly prepare source-data readiness for a selected bounded offline task. Requirements geometry uses task=links with pairs/spacing_m, coverage with centers/range_m/resolution_m, or site_finder with bounds/range_m/resolution_m/refinement. Optional land_cover/population/ambient_noise/measured_surfaces/basemap_zooms; max_probes <=50000. Disk checks never contact providers; preparation is cancelable and rechecks samples. Returns a job; poll job_status."
    )]
    async fn start_offline_task(
        &self,
        Parameters(params): Parameters<OfflineTaskParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let request: ridgecast::offline_task::Requirements =
            serde_json::from_value(params.requirements)
                .map_err(|e| invalid_request(format!("Invalid offline task requirements: {e}")))?;
        request
            .plan(&ridgecast::export_job::ExportControl::default())
            .map_err(invalid_request)?;
        let state = self.state.clone();
        let worker = state.clone();
        let prepare = params.prepare_online.unwrap_or(false);
        let job = state
            .jobs
            .spawn(
                "offline_task",
                if prepare {
                    "Prepare selected source data"
                } else {
                    "Check selected source data"
                },
                move |context| {
                    let control = ridgecast::export_job::ExportControl {
                        flag: context.cancel_flag(),
                    };
                    let report = if prepare {
                        ridgecast::offline_task::prepare(
                            &request,
                            worker.engine.terrain(),
                            worker.engine.land_cover(),
                            worker.engine.population(),
                            &control,
                        )
                    } else {
                        ridgecast::offline_task::check(
                            &request,
                            worker.engine.terrain(),
                            worker.engine.land_cover(),
                            worker.engine.population(),
                            &control,
                        )
                    }?;
                    context.check()?;
                    serde_json::to_value(report).map_err(|e| e.to_string())
                },
            )
            .map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status. Source readiness is distinct from calculation-cache reuse; capped tasks are never ready."}),
        ))
    }

    #[tool(
        description = "List the coverage results this server is holding. A finished coverage run \
                       keeps its cells so they can be exported or reused without recomputing, \
                       within a memory budget that evicts the oldest first. Reports whether each \
                       result carries the per-node margins the coverage-index analyses need."
    )]
    async fn list_coverage(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| {
            Ok(serde_json::json!({
                "retained": state.coverage.list()?,
                "retained_cells": state.coverage.retained_cells(),
                "cell_budget": ridgecast::headless::artifacts::MAX_RETAINED_CELLS,
            }))
        })
        .await
    }

    #[tool(
        description = "Release a retained coverage result and free its memory. Worth doing after \
                       exporting a large run, so a later one is not evicted to make room."
    )]
    async fn drop_coverage(
        &self,
        Parameters(params): Parameters<CoverageIdParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let existed = state.coverage.drop_one(&coverage_id(&params.coverage_id))?;
            Ok(serde_json::json!({
                "coverage_id": params.coverage_id,
                "was_retained": existed,
                "retained_cells": state.coverage.retained_cells(),
            }))
        })
        .await
    }

    #[tool(
        description = "Persist retained numeric coverage, per-node/directional margins, unknown cells and immutable RF/network/source provenance to a versioned .rccov artifact. Explicit destination; atomic, bounded and cancelable worker job. Poll job_status."
    )]
    async fn save_coverage_artifact(
        &self,
        Parameters(params): Parameters<SaveCoverageArtifactParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, &[".rccov"])
            .map_err(invalid_request)?;
        let state = self.state.clone();
        let artifact = state
            .coverage
            .get(&coverage_id(&params.coverage_id))
            .map_err(invalid_request)?;
        let display_path = params.path.clone();
        let job = state.jobs.spawn("save_coverage_artifact", display_path.clone(), move |context| {
            let control = ridgecast::export_job::ExportControl { flag: context.cancel_flag() };
            ridgecast::headless::coverage_archive::save(&path, &artifact, params.overwrite.unwrap_or(false), &control)?;
            Ok(serde_json::json!({"path": display_path, "coverage_id": artifact.id, "saved": true}))
        }).map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status; cancel_job cancels publication."}),
        ))
    }
    #[tool(
        description = "Load a bounded integrity-checked .rccov artifact into this server's normal retention budget with a fresh coverage handle. Optionally bind to an exactly matching current network/model; otherwise historical standalone export is allowed and analysis validates binding later. Poll job_status."
    )]
    async fn load_coverage_artifact(
        &self,
        Parameters(params): Parameters<LoadCoverageArtifactParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, &[".rccov"])
            .map_err(invalid_request)?;
        let state = self.state.clone();
        let worker = state.clone();
        let job = state.jobs.spawn("load_coverage_artifact", params.path.clone(), move |context| {
            let control = ridgecast::export_job::ExportControl { flag: context.cancel_flag() };
            let mut artifact = ridgecast::headless::coverage_archive::load(&path, &control)?;
            if let Some(raw) = &params.session_id {
                let handle = worker.sessions.handle(&session_id(raw))?;
                let session = handle.lock().map_err(|_| "Session lock poisoned")?;
                artifact.validate_binding(&session, &worker.engine)?;
                artifact.session_id = session.id.clone();
            }
            context.check()?;
            let id = worker.coverage.store(artifact)?;
            Ok(serde_json::json!({"coverage_id": id, "historical": params.session_id.is_none()}))
        }).map_err(invalid_request)?;
        Ok(Json(
            serde_json::json!({"job_id":job,"next_step":"Poll job_status for the new coverage_id."}),
        ))
    }

    // ------------------------------------------------------------------ export

    #[tool(
        description = "Write a network, and optionally a coverage result, as GIS files: KML or \
                       KMZ for Google Earth, GeoJSON for web tools, GeoTIFF for a coverage \
                       raster. This is how an analysis leaves the conversation in a form someone \
                       else can open. Refuses to replace existing files unless told to. PNG and \
                       animated GIF are not available headless; use the desktop application."
    )]
    async fn export_gis(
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
                ridgecast::headless::ExportRequest::new(output_dir, params.base_filename.clone());
            // Naming any format replaces the GeoJSON default rather than adding to
            // it, so asking for KML alone does not also write GeoJSON.
            let named = [params.kml, params.kmz, params.geojson, params.geotiff]
                .iter()
                .any(|flag| flag.is_some());
            request.formats = ridgecast::headless::Formats {
                kml: params.kml.unwrap_or(false),
                kmz: params.kmz.unwrap_or(false),
                geojson: params.geojson.unwrap_or(!named),
                geotiff: params.geotiff.unwrap_or(false),
            };
            request.geotiff_mode = match params.geotiff_mode.as_deref().unwrap_or("colors") {
                "colors" | "colours" => ridgecast::gis_export::GeoTiffRasterMode::ColorCategories,
                "snr_db" => ridgecast::gis_export::GeoTiffRasterMode::SnrDb,
                "rx_power_dbm" => ridgecast::gis_export::GeoTiffRasterMode::RxPowerDbm,
                other => {
                    return Err(format!(
                        "unknown geotiff_mode {other:?}; expected colors, snr_db or rx_power_dbm"
                    ));
                }
            };
            request.overwrite = params.overwrite.unwrap_or(false);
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
            ridgecast::headless::export::export(&session, coverage.as_deref(), &request)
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
                params
                    .threshold_db
                    .unwrap_or_else(|| ridgecast::headless::gaps::default_threshold(&session))
            };

            let cells = ridgecast::headless::gaps::gap_cells(&coverage, area, threshold)?;
            let mut request = ridgecast::headless::GapExportRequest::new(
                output_dir,
                params.base_filename.clone(),
            );
            request.geotiff = params.geotiff.unwrap_or(false);
            request.overwrite = params.overwrite.unwrap_or(false);
            state
                .allowed_dirs
                .check_export_paths(&request.output_dir, &request.planned_paths()?)?;
            ridgecast::headless::export::export_gaps(&cells, threshold, &request)
        })
        .await
    }

    #[tool(
        description = "Write a retained coverage result on its own, as GeoJSON polygons or a \
                       GeoTIFF raster. Use this when the question is 'give me that coverage map'; \
                       export_gis is for when the network's nodes and links are wanted alongside \
                       it. Needs only a coverage_id, not a session."
    )]
    async fn export_coverage(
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
            let mut request = ridgecast::headless::CoverageExportRequest::new(
                output_dir,
                params.base_filename.clone(),
            );
            // Naming any format replaces the GeoJSON default rather than adding
            // to it, matching export_gis.
            let named = params.geojson.is_some() || params.geotiff.is_some();
            request.geojson = params.geojson.unwrap_or(!named);
            request.geotiff = params.geotiff.unwrap_or(false);
            request.geotiff_mode = match params.geotiff_mode.as_deref().unwrap_or("colors") {
                "colors" | "colours" => ridgecast::gis_export::GeoTiffRasterMode::ColorCategories,
                "snr_db" => ridgecast::gis_export::GeoTiffRasterMode::SnrDb,
                "rx_power_dbm" => ridgecast::gis_export::GeoTiffRasterMode::RxPowerDbm,
                other => {
                    return Err(format!(
                        "unknown geotiff_mode {other:?}; expected colors, snr_db or rx_power_dbm"
                    ));
                }
            };
            request.overwrite = params.overwrite.unwrap_or(false);

            state
                .allowed_dirs
                .check_export_paths(&request.output_dir, &request.planned_paths()?)?;
            let artifact = state.coverage.get(&coverage_id(&params.coverage_id))?;
            ridgecast::headless::export::export_coverage(&artifact, &request)
        })
        .await
    }

    #[tool(
        description = "Write every calculated link to a CSV, one row per directed link. Needs \
                       solve_links to have run."
    )]
    async fn export_links_csv(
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
            let rows = ridgecast::headless::export::export_links_csv(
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

    // --------------------------------------------------------- amateur licenses

    #[tool(
        description = "Report what the local FCC amateur license catalogue holds: how many \
                       licenses, how many are active, how many addresses have coordinates, and \
                       when it was imported. Answers offline and instantly."
    )]
    async fn amateur_catalogue_status(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| Ok(ridgecast::headless::amateur::status(&state.engine)))
            .await
    }

    #[tool(
        description = "Find licensed amateur operators in an area. Useful for planning: a \
                       licensed operator at a good address is a candidate site, and a cluster of \
                       them is a community worth covering. Note that a license address is where \
                       the licensee receives post, not where their antenna is, and that addresses \
                       without coordinates never appear here."
    )]
    async fn amateur_licenses_in_bounds(
        &self,
        Parameters(params): Parameters<LicensesInBoundsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let bounds = params.area.resolve().map_err(invalid_request)?;
        self.blocking_json(move |state| {
            ridgecast::headless::amateur::licenses_in_bounds(
                &state.engine,
                bounds,
                ridgecast::headless::LicenseFilter {
                    active_only: !params.include_inactive.unwrap_or(false),
                },
                params.limit.unwrap_or(100),
            )
        })
        .await
    }

    #[tool(description = "Look up one amateur callsign in the local FCC catalogue.")]
    async fn amateur_find_callsign(
        &self,
        Parameters(params): Parameters<FindCallsignParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let found =
                ridgecast::headless::amateur::find_callsign(&state.engine, &params.callsign)?;
            Ok(match found {
                Some(license) => serde_json::json!({ "found": true, "license": license }),
                None => serde_json::json!({
                    "found": false,
                    "note": format!(
                        "{} is not in the local catalogue. It may be unlicensed, the catalogue \
                         may be out of date, or the callsign may be mistyped.",
                        params.callsign.trim()
                    ),
                }),
            })
        })
        .await
    }

    #[tool(
        description = "Download the FCC amateur license archive and import it, replacing whatever \
                       is held. This is hundreds of megabytes and takes a while, so it returns a \
                       job handle. Only needed once, and again when the data is stale."
    )]
    async fn refresh_amateur_catalogue(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        let state = self.state.clone();
        if state.engine.is_offline() {
            return Err(invalid_request(
                "the server is running offline, so the catalogue cannot be downloaded".to_string(),
            ));
        }
        let worker_state = state.clone();
        let job = state
            .jobs
            .spawn("amateur_refresh", "FCC amateur catalogue", move |context| {
                let status = ridgecast::headless::amateur::refresh(&worker_state.engine, &context)?;
                serde_json::to_value(status).map_err(|error| error.to_string())
            })
            .map_err(invalid_request)?;
        Ok(Json(serde_json::json!({
            "job_id": job,
            "next_step": "Poll job_status. The download is large; the phase reports which stage \
                          it has reached.",
        })))
    }

    // ---------------------------------------------------------------- settings

    #[tool(
        description = "Report the modelling settings every prediction rests on: which propagation \
                       model, whether clutter obstructs, whether measured LiDAR surfaces are used, \
                       and whether downloads are on. Worth reading before trusting a comparison \
                       between two results, since nothing in a result itself shows which settings \
                       produced it."
    )]
    async fn describe_settings(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| Ok(ridgecast::headless::settings::describe(&state.engine)))
            .await
    }

    #[tool(
        description = "Change the modelling settings. These are process-wide, so a change affects \
                       everything the server does afterwards and makes earlier results \
                       incomparable — the response says so explicitly. Tell the person before \
                       changing a model out from under results they have already seen."
    )]
    async fn change_settings(
        &self,
        Parameters(params): Parameters<ChangeSettingsParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let clutter_heights_m = params
                .clutter_heights_m
                .as_ref()
                .map(|pairs| {
                    pairs
                        .iter()
                        .map(|pair| match pair.as_slice() {
                            // JSON numbers arrive as f64, so a fractional code is rejected rather
                            // than silently truncated to a different class.
                            [code, height]
                                if (0.0..=255.0).contains(code) && code.fract() == 0.0 =>
                            {
                                Ok((*code as u8, *height))
                            }
                            _ => Err(
                                "each clutter height must be a [class_code, height_m] pair with a \
                                 whole-number class code in 0..=255"
                                    .to_string(),
                            ),
                        })
                        .collect::<Result<Vec<_>, String>>()
                })
                .transpose()?;

            ridgecast::headless::settings::apply(
                &state.engine,
                &ridgecast::headless::SettingsChange {
                    itm: params.itm.clone().map(Into::into),
                    p1812_complete: params.p1812_complete.clone(),
                    propagation_model: params.propagation_model.clone(),
                    p1812_time_percent: params.p1812_time_percent,
                    measured_surfaces_enabled: params.measured_surfaces_enabled,
                    lidar_ground_policy: params.lidar_ground_policy,
                    land_cover_clutter_enabled: params.land_cover_clutter_enabled,
                    clutter_heights_m,
                    offline: params.offline,
                },
            )
        })
        .await
    }

    #[tool(
        description = "Opt in to pinned offline P.372 atmospheric noise at 20–30 MHz for a session. Explicit month and UTC hour are required; measurements retain precedence. Invalid inputs leave the network unchanged."
    )]
    async fn configure_atmospheric_noise(
        &self,
        Parameters(params): Parameters<AtmosphericNoiseParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            // Changing the noise model invalidates every solved link, so they are cleared below.
            let settings=if params.enabled {
                let value=ridgecast::engine::atmospheric::AtmosphericNoiseSettings::prepared(params.month.ok_or("month is required")?,params.utc_hour.ok_or("utc_hour is required")?);
                value.validate()?;Some(value)
            } else {None};
            let id=session_id(&params.session_id);
            state.sessions.with_mut(&id,|session| {
                session.mesh.config.ambient_noise.atmospheric=settings;
                session.mesh.clear_links();
                serde_json::json!({"ambient_noise":session.mesh.config.ambient_noise,"invalidates_results":true})
            })
        }).await
    }

    #[tool(
        description = "Create or edit a shared system profile: the radio settings nodes inherit. \
                       Reusing an existing id edits that profile and keeps whatever you do not \
                       name. Editing one changes every node that inherits from it, so check \
                       used_by_node_count in describe_network first."
    )]
    async fn upsert_system(
        &self,
        Parameters(params): Parameters<UpsertSystemParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let spec = ridgecast::headless::network::SystemSpec {
                id: params.id.clone(),
                name: params.name.clone(),
                tx_power_dbm: params.tx_power_dbm,
                rx_sensitivity_dbm: params.rx_sensitivity_dbm,
                antenna_gain_dbi: params.antenna_gain_dbi,
                antenna_height_m: params.antenna_height_m,
                antenna_height_reference: params.antenna_height_reference.clone(),
                system_loss_db: params.system_loss_db,
                antenna_azimuth_deg: params.antenna_azimuth_deg,
            };
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    ridgecast::headless::network::upsert_system(session, &spec)
                })?
        })
        .await
    }

    #[tool(
        description = "Remove a system profile. Refused while nodes still inherit from it: they \
                       would silently fall back to defaults, changing every prediction for them."
    )]
    async fn remove_system(
        &self,
        Parameters(params): Parameters<RemoveSystemParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    ridgecast::headless::network::remove_system(session, &params.id)
                })?
        })
        .await
    }

    #[tool(
        description = "Import a Radio Mobile network into an open session. Give the path prefix \
                       without an extension. Changes memory only."
    )]
    async fn import_radio_mobile(
        &self,
        Parameters(params): Parameters<ImportRadioMobileParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_rm_prefix_path(&params.path)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    ridgecast::headless::network::import_radio_mobile(session, &path)
                })?
        })
        .await
    }

    // -------------------------------------------------------------------- jobs

    #[tool(
        description = "Check a started operation: whether it is still running, how far it has \
                       got, and its result once finished. Poll this rather than waiting."
    )]
    async fn job_status(
        &self,
        Parameters(params): Parameters<JobParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| state.jobs.report(&job_id(&params.job_id)))
            .await
    }

    #[tool(description = "List the operations this server is running or has recently finished.")]
    async fn list_jobs(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| state.jobs.list()).await
    }

    #[tool(
        description = "Ask a running operation to stop. Cancellation is cooperative, so the job \
                       may report Running briefly afterwards."
    )]
    async fn cancel_job(
        &self,
        Parameters(params): Parameters<JobParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let was_running = state.jobs.cancel(&job_id(&params.job_id))?;
            Ok(serde_json::json!({
                "job_id": params.job_id,
                "was_running": was_running,
            }))
        })
        .await
    }

    // -------------------------------------------------------------------- meta

    #[tool(
        description = "Record something RidgeCast or this server could not do for a real \
                       request. Call this whenever you hit a wall, including when a place name \
                       cannot be resolved or a capability is missing: these entries are how the \
                       gaps get fixed. Appends to a Markdown log in the repository."
    )]
    async fn report_limitation(
        &self,
        Parameters(params): Parameters<ReportLimitationParams>,
        peer: rmcp::Peer<rmcp::RoleServer>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        // Credit whichever client connected (from its MCP `initialize`), not a fixed name.
        let reported_by = peer
            .peer_info()
            .map(|info| info.client_info.name.trim().to_string())
            .filter(|name| !name.is_empty());
        self.blocking_json(move |state| {
            let kind = LimitationKind::from_slug(&params.kind).ok_or_else(|| {
                format!(
                    "unknown kind {:?}; expected one of: {}",
                    params.kind,
                    LimitationKind::ALL
                        .iter()
                        .map(|kind| kind.slug())
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            })?;
            let limitation = Limitation {
                kind,
                summary: params.summary,
                request: params.request,
                attempted: params.attempted,
                missing: params.missing,
                suggestion: params.suggestion,
                reported_by,
            };
            let path = state.limitations.record(&limitation)?;
            Ok(serde_json::json!({
                "recorded_to": path,
                "total_entries": state.limitations.count(),
            }))
        })
        .await
    }

    #[tool(
        description = "Report what this server can and cannot do, where its caches are, and \
                       whether it is offline. Worth calling once at the start of a planning task \
                       so you do not attempt something unsupported."
    )]
    async fn server_capabilities(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| {
            Ok(serde_json::json!({
                "version": ridgecast::version::short(),
                "cache_root": state.engine.cache_root(),
                "allowed_directories": state.allowed_dirs.canonical_dirs(),
                "workspace": state.engine.workspace(),
                "workspace_config_files": state.engine.workspace_config_files(),
                "offline": state.engine.is_offline(),
                "offline_locked_by_operator": state.engine.offline_is_locked(),
                "gpu_available": state.engine.gpu().is_some(),
                "propagation_model": format!("{:?}", state.engine.propagation().model),
                "limitation_log": state.limitations.path(),
                "supported": [
                    "opening, creating, merging and saving networks",
                    "adding, editing and removing nodes",
                    "terrain, land cover and population queries at a point",
                    "terrain profiles between two points",
                    "US street-address lookup through the Census geocoder online and US state-center lookup by two-letter code for offline orientation",
                    "full link budgets with Fresnel clearance and modelled noise floors",
                    "signal strength at an arbitrary point from a whole network",
                    "candidate site search over an area, optionally graded by population",
                    "repeater chain proposals between two places",
                    "solving a network's links, and analysing reachability, critical sites and links, routes, N-1 failure sweeps and throughput",
                    "summarising a network's links: counts, margin spread, the most marginal, and node connectivity",
                    "locating and ranking the weak spots in a service area, and mapping them as an inverted coverage layer",
                    "coverage in either direction: transmit (forward) and receive (reverse) coverage",
                    "finding nodes by name or area without listing the whole network",
                    "coverage maps reporting area and population reached per signal band",
                    "coverage from a bare location as well as from a node, so candidate sites can be compared without editing the network",
                    "solving the antenna heights a path needs",
                    "exporting networks and coverage as KML, KMZ, GeoJSON, GeoTIFF or CSV",
                    "querying the local FCC amateur license catalogue",
                    "reading and changing the modelling settings",
                    "creating and editing shared system profiles",
                    "importing Radio Mobile networks",
                    "co-channel interference scenarios for one desired link (SINR per named transmitter)",
                    "checking and preparing offline source-data readiness for link, coverage or Site Finder tasks",
                    "saving coverage results as artifacts and loading them back",
                ],
                "not_yet_supported": [
                    "PNG and animated GIF export (they need a font rasterizer; use the desktop app)",
                    "Packet Delivery routes and delivery-probability estimates or maps (use the Advanced desktop Packet Delivery workbench)",
                    "LiDAR planning: choosing which measured-surface (DSM) tiles to fetch and \
                     staging them. Whether measured surfaces are used at all is a different \
                     thing and IS supported, via change_settings.measured_surfaces_enabled.",
                ],
                "caller_responsibilities": [
                    "Use resolve_place for online US street addresses and approximate US state \
                     centers from two-letter codes, including offline. Resolve other place names \
                     from your own sources. Cite the coordinate source and ask the person to \
                     confirm before a long run.",
                ],
                "guidance": "When something in not_yet_supported is needed, call \
                             report_limitation so the gap is recorded, and tell the person what \
                             you could not do rather than substituting a weaker answer.",
            }))
        })
        .await
    }
}

#[tool_handler(
    name = "ridgecast",
    instructions = "RidgeCast plans radio and mesh networks against real terrain.

Start by calling server_capabilities to see what is available. No network file is ever loaded automatically: call open_network with a path the person gave you, or create_network to start fresh.

Predictions depend on assumptions the person cares about - antenna height, transmit power, what the height is measured from - so state the ones you used when you report a result, and never quietly substitute a default for something they specified.

Terrain is downloaded on demand and can take minutes for a new area. Use terrain_readiness before working somewhere unfamiliar.

Editing a network changes memory only. Nothing reaches disk until save_network is called with a path, and replacing an existing file needs overwrite: true.

When you cannot do what was asked, call report_limitation and say so plainly. Do not offer a weaker answer as though it were the one requested."
)]
impl ServerHandler for RidgeCastServer {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_export_rejects_linked_final_targets_before_loading_artifact() {
        let root =
            std::env::temp_dir().join(format!("ridgecast_export_targets_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let allowed = root.join("allowed");
        let outside = root.join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let server = RidgeCastServer::new(ServerOptions {
            allowed_dirs: vec![allowed.clone()],
            offline: true,
            ..Default::default()
        })
        .unwrap();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for extension in ["geojson", "tif", "tfw"] {
            let target = outside.join(format!("sentinel.{extension}"));
            std::fs::write(&target, b"outside sentinel").unwrap();
            let link = allowed.join(format!("cov_coverage.{extension}"));
            #[cfg(windows)]
            let linked = std::os::windows::fs::symlink_file(&target, &link);
            #[cfg(unix)]
            let linked = std::os::unix::fs::symlink(&target, &link);
            if let Err(error) = linked {
                assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
                continue;
            }
            let error = extract_err(runtime.block_on(server.export_coverage(Parameters(
                ExportCoverageParams {
                    coverage_id: "missing-artifact".into(),
                    output_dir: allowed.to_string_lossy().into(),
                    base_filename: "cov".into(),
                    geojson: Some(true),
                    geotiff: Some(true),
                    geotiff_mode: None,
                    overwrite: Some(true),
                },
            ))));
            assert!(
                error.message.contains("outside allowed directories"),
                "{extension}: {}",
                error.message
            );
            assert_eq!(std::fs::read(&target).unwrap(), b"outside sentinel");
            std::fs::remove_file(link).unwrap();
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    fn extract_err<T>(res: Result<T, ErrorData>) -> ErrorData {
        match res {
            Err(e) => e,
            Ok(_) => panic!("expected ErrorData, got Ok"),
        }
    }

    #[test]
    fn server_enforces_path_containment_and_extensions() {
        let temp_dir =
            std::env::temp_dir().join(format!("ridgecast_srv_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&temp_dir);
        let allowed = temp_dir.join("allowed");
        let forbidden = temp_dir.join("forbidden");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&forbidden).unwrap();

        let server = RidgeCastServer::new(ServerOptions {
            allowed_dirs: vec![allowed.clone()],
            offline: true,
            ..Default::default()
        })
        .unwrap();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();

        rt.block_on(async {
            // Check server_capabilities reports allowed_directories
            let caps = server.server_capabilities().await.unwrap();
            let caps_obj = caps.0.as_object().unwrap();
            let reported_dirs = caps_obj
                .get("allowed_directories")
                .unwrap()
                .as_array()
                .unwrap();
            assert_eq!(reported_dirs.len(), 1);

            // 1. open_network rejecting forbidden directory
            let bad_file = forbidden.join("test.json");
            std::fs::write(&bad_file, "{}").unwrap();
            let err = extract_err(
                server
                    .open_network(Parameters(OpenNetworkParams {
                        path: bad_file.to_string_lossy().to_string(),
                    }))
                    .await,
            );
            assert!(
                err.message.contains("outside allowed directories"),
                "{}",
                err.message
            );

            // 2. open_network rejecting invalid extension
            let bad_ext_file = allowed.join("test.csv");
            std::fs::write(&bad_ext_file, "a,b,c").unwrap();
            let err = extract_err(
                server
                    .open_network(Parameters(OpenNetworkParams {
                        path: bad_ext_file.to_string_lossy().to_string(),
                    }))
                    .await,
            );
            assert!(err.message.contains("extension"), "{}", err.message);

            // 3. save_network rejecting wrong extension
            let bad_ext = allowed.join("evil.bat");
            let err = extract_err(
                server
                    .save_network(Parameters(SaveNetworkParams {
                        session_id: "s1".to_string(),
                        path: bad_ext.to_string_lossy().to_string(),
                        overwrite: None,
                    }))
                    .await,
            );
            assert!(err.message.contains("extension"), "{}", err.message);

            // 4. export_links_csv rejecting non-csv
            let bad_csv = allowed.join("evil.exe");
            let err = extract_err(
                server
                    .export_links_csv(Parameters(ExportLinksCsvParams {
                        session_id: "s1".to_string(),
                        path: bad_csv.to_string_lossy().to_string(),
                        overwrite: None,
                    }))
                    .await,
            );
            assert!(err.message.contains("extension"), "{}", err.message);

            // 5. device paths rejected outright
            let err = extract_err(
                server
                    .open_network(Parameters(OpenNetworkParams {
                        path: r"\\host\share\net.json".to_string(),
                    }))
                    .await,
            );
            assert!(err.message.contains("network paths"), "{}", err.message);

            // 6. coverage artifact extension allowlist
            let err = extract_err(
                server
                    .save_coverage_artifact(Parameters(SaveCoverageArtifactParams {
                        coverage_id: "cov1".to_string(),
                        path: allowed.join("out.json").to_string_lossy().to_string(),
                        overwrite: None,
                    }))
                    .await,
            );
            assert!(err.message.contains("extension"), "{}", err.message);

            // 7. create_network + save_network in allowed folder succeeds
            let create_res = server
                .create_network(Parameters(CreateNetworkParams {
                    frequency_mhz: Some(915.0),
                }))
                .await
                .unwrap();
            let session_id = create_res.0["session_id"].as_str().unwrap().to_string();

            let save_target = allowed.join("saved_mesh.json");
            let save_res = server
                .save_network(Parameters(SaveNetworkParams {
                    session_id: session_id.clone(),
                    path: save_target.to_string_lossy().to_string(),
                    overwrite: Some(true),
                }))
                .await
                .unwrap();
            assert_eq!(save_res.0["format"], "json");

            // 8. open_network on the saved file in allowed folder succeeds
            let open_res = server
                .open_network(Parameters(OpenNetworkParams {
                    path: save_target.to_string_lossy().to_string(),
                }))
                .await
                .unwrap();
            assert!(open_res.0["session_id"].is_string());
        });

        drop(rt);
        drop(server);
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}
