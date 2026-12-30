use super::RidgeCastServer;
use crate::params::ReportLimitationParams;
use ridgecast_engine::headless::{Limitation, LimitationKind};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = meta_router, vis = "pub(super)")]
impl RidgeCastServer {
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
    pub(super) async fn server_capabilities(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| {
            Ok(serde_json::json!({
                "version": ridgecast_engine::version::short(),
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
                    "exporting coverage maps as PNG, JPEG, Google Earth KMZ or interactive HTML",
                    "querying the local FCC amateur license catalogue",
                    "reading and changing the modelling settings",
                    "creating and editing shared system profiles",
                    "importing Radio Mobile networks, legacy site lists and online node sources",
                    "importing vector layers (KML, KMZ, GeoJSON, GPX), antenna pattern cuts and legacy SRTM .BIL terrain",
                    "opening and writing project bundles (.rcbundle)",
                    "exporting CHIRP repeater CSVs, geojson.io links and Site Finder results files",
                    "co-channel interference scenarios for one desired link (SINR per named transmitter)",
                    "offline traffic simulation with synthetic received powers, paired trials and redacted traces",
                    "checking and preparing offline source-data readiness for link, coverage or Site Finder tasks",
                    "saving coverage results as artifacts and loading them back",
                ],
                "not_yet_supported": [
                    "Site Finder images and animated Height Study GIFs (coverage maps are available from export_coverage)",
                    "the desktop app's HTML exports: Interactive Map, Coverage Report and Height Study web page",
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
