//! The MCP server: tools mapped onto `ridgecast_engine::headless`.
//!
//! This layer is deliberately thin. It parses arguments, resolves handles, moves
//! blocking work off the async runtime, and serialises the answer. Every decision
//! about *what* an operation means belongs in `ridgecast_engine::headless`, so the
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

use crate::paths::AllowedDirs;
use ridgecast_engine::headless::{
    CoverageStore, Engine, EngineOptions, JobStore, LimitationLog, SessionId, SessionStore,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::wrapper::Json;
use rmcp::model::ErrorData;
use rmcp::{ServerHandler, tool_handler};
use std::path::PathBuf;
use std::sync::Arc;

mod amateur;
mod analysis;
mod coverage;
mod export;
mod import;
mod jobs;
mod links;
mod meta;
mod network;
mod settings;
mod simulation;
mod sites;
mod terrain;

#[cfg(test)]
mod tests;

/// Everything the server owns, shared by every request.
pub struct ServerState {
    pub engine: Engine,
    pub sessions: SessionStore,
    pub optimizer: ridgecast_engine::headless::optimize::Cache,
    pub jobs: JobStore,
    /// Finished coverage runs, retained so later operations can use their cells.
    pub coverage: CoverageStore,
    simulations: simulation::TraceStore,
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
    pub engine: EngineOptions,
    /// Where the limitation log is written.
    pub limitation_log: Option<PathBuf>,
}

impl RidgeCastServer {
    /// Builds the engine and stores. Fails if the cache or an `--allow-dir` cannot be resolved.
    ///
    /// Must be called outside any tokio runtime: engine start-up uses `reqwest::blocking`.
    pub fn new(options: ServerOptions) -> Result<Self, String> {
        let engine = Engine::new(options.engine)?;
        let limitations = LimitationLog::new(options.limitation_log.unwrap_or_else(|| {
            PathBuf::from(ridgecast_engine::headless::limitations::DEFAULT_RELATIVE_PATH)
        }));
        let allowed_dirs = AllowedDirs::new(options.allowed_dirs)?;
        Ok(Self {
            state: Arc::new(ServerState {
                engine,
                sessions: SessionStore::new(),
                optimizer: Default::default(),
                jobs: JobStore::new(),
                coverage: CoverageStore::new(),
                simulations: Default::default(),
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

fn coverage_id(raw: &str) -> ridgecast_engine::headless::CoverageId {
    ridgecast_engine::headless::CoverageId::from_client_string(raw)
}

fn job_id(raw: &str) -> ridgecast_engine::headless::JobId {
    ridgecast_engine::headless::JobId::from_client_string(raw)
}

impl RidgeCastServer {
    fn tool_router() -> ToolRouter<Self> {
        Self::network_router()
            + Self::terrain_router()
            + Self::links_router()
            + Self::sites_router()
            + Self::analysis_router()
            + Self::simulation_router()
            + Self::coverage_router()
            + Self::export_router()
            + Self::import_router()
            + Self::amateur_router()
            + Self::settings_router()
            + Self::jobs_router()
            + Self::meta_router()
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
