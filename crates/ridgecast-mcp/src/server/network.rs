use super::{RidgeCastServer, invalid_request, session_id};
use crate::params::{
    AddNodesParams, CreateNetworkParams, DescribeNetworkParams, FindNodesParams,
    MergeNetworkParams, OpenNetworkParams, RemoveNodesParams, SaveNetworkParams, SessionParams,
    UpdateNodeParams,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = network_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Open a RidgeCast network file and return a session handle. Nothing is \
                       loaded automatically, so this is how work on an existing network starts. \
                       The file is read into memory and never written back unless save_network is \
                       called with an explicit path."
    )]
    pub(super) async fn open_network(
        &self,
        Parameters(params): Parameters<OpenNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_read_path(&params.path, crate::paths::NETWORK_EXTENSIONS)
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
    pub(super) async fn create_network(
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
    pub(super) async fn describe_network(
        &self,
        Parameters(params): Parameters<DescribeNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            state.sessions.with(&id, |session| {
                let mut value = serde_json::json!({
                    "summary": session.summary(),
                    "systems": ridgecast_engine::headless::network::system_views(&session.mesh),
                    "vector_layers":
                        ridgecast_engine::headless::import::vector_layer_views(&session.mesh),
                });
                if params.include_nodes.unwrap_or(true) {
                    value["nodes"] = serde_json::to_value(
                        ridgecast_engine::headless::network::node_views(&session.mesh),
                    )
                    .unwrap_or(serde_json::Value::Null);
                }
                if params.include_links.unwrap_or(false) {
                    value["links"] = serde_json::to_value(
                        ridgecast_engine::headless::network::link_views(&session.mesh),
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
    pub(super) async fn save_network(
        &self,
        Parameters(params): Parameters<SaveNetworkParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let path = self
            .state
            .allowed_dirs
            .check_write_path(&params.path, crate::paths::NETWORK_EXTENSIONS)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let written = state
                .sessions
                .save(&id, &path, params.overwrite.unwrap_or(false))?;
            Ok(serde_json::json!({
                "saved_to": written,
                "format": if ridgecast_engine::network_file::path_is_json(&written) { "json" } else { "yaml" },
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
            .check_read_path(&params.path, crate::paths::NETWORK_EXTENSIONS)
            .map_err(invalid_request)?;
        self.blocking_json(move |state| {
            let id = session_id(&params.session_id);
            let groups = params.groups.unwrap_or_default();
            state.sessions.with_mut(&id, |session| {
                ridgecast_engine::headless::network::merge_from_file_into_groups(
                    session, &path, &groups,
                )
            })?
        })
        .await
    }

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
            let nodes: Vec<ridgecast_engine::headless::NewNode> =
                params.nodes.into_iter().map(Into::into).collect();
            state.sessions.with_mut(&id, |session| {
                ridgecast_engine::headless::network::add_nodes(session, nodes)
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
                ridgecast_engine::headless::network::update_node(session, node_id, &patch)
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
                ridgecast_engine::headless::network::remove_nodes(session, &ids)
            })?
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
            let area: Option<ridgecast_engine::headless::Bounds> =
                params.area.clone().map(Into::into);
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

            let matched: Vec<ridgecast_engine::headless::NodeView> =
                ridgecast_engine::headless::network::node_views(&session.mesh)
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
}
