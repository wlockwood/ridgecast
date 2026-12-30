use super::{RidgeCastServer, invalid_request};
use crate::params::{FindCallsignParams, LicensesInBoundsParams};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = amateur_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Report what the local FCC amateur license catalogue holds: how many \
                       licenses, how many are active, how many addresses have coordinates, and \
                       when it was imported. Answers offline and instantly."
    )]
    async fn amateur_catalogue_status(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| Ok(ridgecast_engine::headless::amateur::status(&state.engine)))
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
            ridgecast_engine::headless::amateur::licenses_in_bounds(
                &state.engine,
                bounds,
                ridgecast_engine::headless::LicenseFilter {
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
            let found = ridgecast_engine::headless::amateur::find_callsign(
                &state.engine,
                &params.callsign,
            )?;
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
                let status =
                    ridgecast_engine::headless::amateur::refresh(&worker_state.engine, &context)?;
                serde_json::to_value(status).map_err(|error| error.to_string())
            })
            .map_err(invalid_request)?;
        Ok(Json(serde_json::json!({
            "job_id": job,
            "next_step": "Poll job_status. The download is large; the phase reports which stage \
                          it has reached.",
        })))
    }
}
