use super::{RidgeCastServer, invalid_request, session_id};
use crate::params::{
    AtmosphericNoiseParams, ChangeSettingsParams, ImportRadioMobileParams, RemoveSystemParams,
    UpsertSystemParams,
};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::ErrorData;
use rmcp::{tool, tool_router};

#[tool_router(router = settings_router, vis = "pub(super)")]
impl RidgeCastServer {
    #[tool(
        description = "Report the modelling settings every prediction rests on: which propagation \
                       model, whether clutter obstructs, whether measured LiDAR surfaces are used, \
                       and whether downloads are on. Worth reading before trusting a comparison \
                       between two results, since nothing in a result itself shows which settings \
                       produced it."
    )]
    async fn describe_settings(&self) -> Result<Json<serde_json::Value>, ErrorData> {
        self.blocking_json(|state| {
            Ok(ridgecast_engine::headless::settings::describe(
                &state.engine,
            ))
        })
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

            ridgecast_engine::headless::settings::apply(
                &state.engine,
                &ridgecast_engine::headless::SettingsChange {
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
                let value=ridgecast_engine::engine::atmospheric::AtmosphericNoiseSettings::prepared(params.month.ok_or("month is required")?,params.utc_hour.ok_or("utc_hour is required")?);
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
            let spec = ridgecast_engine::headless::network::SystemSpec {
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
                    ridgecast_engine::headless::network::upsert_system(session, &spec)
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
                    ridgecast_engine::headless::network::remove_system(session, &params.id)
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
            let groups = params.groups.unwrap_or_default();
            state
                .sessions
                .with_mut(&session_id(&params.session_id), |session| {
                    ridgecast_engine::headless::network::import_radio_mobile_into_groups(
                        session, &path, &groups,
                    )
                })?
        })
        .await
    }
}
