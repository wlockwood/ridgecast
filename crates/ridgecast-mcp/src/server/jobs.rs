use super::{RidgeCastServer, invalid_request, job_id};
use crate::params::{JobParams, OfflineTaskParams};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = jobs_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Inspect or explicitly prepare source-data readiness for a selected bounded offline task. Requirements geometry uses task=links with pairs/spacing_m, coverage with centers/range_m/resolution_m, or site_finder with bounds/range_m/resolution_m/refinement. Optional land_cover/population/ambient_noise/measured_surfaces/site_water_classification/basemap_zooms. basemap_source is Road (default), Topographic, Satellite, or None; max_probes <=50000. Disk checks never contact providers; preparation is cancelable and rechecks samples. Returns a job; poll job_status."
    )]
    async fn start_offline_task(
        &self,
        Parameters(params): Parameters<OfflineTaskParams>,
    ) -> Result<Json<serde_json::Value>, ErrorData> {
        let request: ridgecast_engine::offline_task::Requirements =
            serde_json::from_value(params.requirements)
                .map_err(|e| invalid_request(format!("Invalid offline task requirements: {e}")))?;
        request
            .plan(&ridgecast_engine::export_job::ExportControl::default())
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
                    let control = ridgecast_engine::export_job::ExportControl {
                        flag: context.cancel_flag(),
                    };
                    let report = if prepare {
                        ridgecast_engine::offline_task::prepare(
                            &request,
                            worker.engine.terrain(),
                            worker.engine.land_cover(),
                            worker.engine.population(),
                            &control,
                        )
                    } else {
                        ridgecast_engine::offline_task::check(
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
        description = "Check a started operation: whether it is still running, how far it has \
                       got, and its result once finished. Poll this rather than waiting."
    )]
    pub(super) async fn job_status(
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
    pub(super) async fn cancel_job(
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
}
