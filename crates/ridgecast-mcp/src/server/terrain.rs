use super::{RidgeCastServer, invalid_request};
use crate::params::{
    QueryPointParams, ResolvePlaceParams, TerrainProfileParams, TerrainReadinessParams,
};
use ridgecast_engine::headless::NetworkAccess;
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = terrain_router, vis = "pub(super)")]
impl RidgeCastServer {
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
            ridgecast_engine::headless::query::point_report(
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
            ridgecast_engine::headless::query::terrain_profile(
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
                std::sync::atomic::AtomicU64::new(ridgecast_engine::repeater_path::ACTIVE);
            ridgecast_engine::headless::query::terrain_readiness(
                &state.engine,
                bounds,
                &never_cancelled,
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
            Ok(ridgecast_engine::headless::resolve_place(
                &params.query,
                access,
            ))
        })
        .await
    }
}
