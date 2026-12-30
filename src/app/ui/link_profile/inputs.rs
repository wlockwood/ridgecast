use crate::app::units::UnitSystem;
use crate::engine::itm_dsm::SurfaceStatus;
use crate::link_profile::ProfileSnapshot;

pub(crate) struct SurfaceSummary {
    pub text: String,
    pub warning: bool,
}
pub(crate) fn surface_summary(status: &SurfaceStatus) -> SurfaceSummary {
    if !status.enabled {
        return SurfaceSummary {
            text: "LiDAR disabled; obstacle surface uses categorical land-cover clutter estimates"
                .into(),
            warning: false,
        };
    }
    if status.total_probes == 0 {
        return SurfaceSummary {
            text: "LiDAR surface availability Unknown: no profile probes were reported".into(),
            warning: true,
        };
    }
    let failures = status.failed_nodes > 0
        || status.failed_acquisitions > 0
        || !status.preparation_errors.is_empty();
    let fallback = status.policy_usable_probes < status.total_probes;
    let mut text = format!(
        "LiDAR surface usable at {} of {} profile probes",
        status.policy_usable_probes, status.total_probes
    );
    if fallback {
        text.push_str("; remaining samples use categorical clutter estimates");
    }
    if failures {
        text.push_str("; preparation failures reported");
    }
    if status.offline {
        text.push_str("; offline policy was active");
    }
    if status.downloads_canceled {
        text.push_str("; downloads were canceled");
    }
    if status.resource_limited {
        text.push_str("; resource limits prevented complete preparation");
    }
    SurfaceSummary {
        text,
        warning: fallback
            || failures
            || status.catalog_incomplete_surfaces > 0
            || status.resource_limited,
    }
}
pub(crate) fn compact_surface_badge(status: &SurfaceStatus) -> (String, bool) {
    let summary = surface_summary(status);
    if !status.enabled {
        return ("LiDAR off".into(), false);
    }
    if status.total_probes == 0 {
        return ("LiDAR Unknown".into(), true);
    }
    (
        format!(
            "LiDAR {}/{} probes",
            status.policy_usable_probes, status.total_probes
        ),
        summary.warning,
    )
}
pub(crate) fn show_surface_status(ui: &mut egui::Ui, summary: &SurfaceSummary) -> egui::Response {
    let response = if summary.warning {
        ui.colored_label(egui::Color32::from_rgb(244, 153, 66), &summary.text)
    } else {
        ui.label(&summary.text)
    };
    response.on_hover_text("Probe counts describe availability at sampled points, not survey confidence or an exact fraction of path length/area. DEM and LiDAR surface availability are different.")
}
fn inputs_disclosure(
    ui: &mut egui::Ui,
    label: &str,
    hint: &str,
    default_open: bool,
    body: impl FnOnce(&mut egui::Ui),
) {
    let id = ui.make_persistent_id(("link_profile_inputs", label));
    let mut open = ui
        .ctx()
        .data_mut(|data| data.get_temp::<bool>(id).unwrap_or(default_open));
    if ui
        .button(format!("{} {label}", if open { "▾" } else { "▸" }))
        .on_hover_text(hint)
        .clicked()
    {
        open = !open;
        ui.ctx().data_mut(|data| data.insert_temp(id, open));
    }
    if open {
        ui.indent(id, body);
    }
}
pub(crate) fn show_inputs(ui: &mut egui::Ui, snapshot: &ProfileSnapshot, units: UnitSystem) {
    ui.strong("Frozen profile inputs");
    ui.small("Retained with the accepted result. Refresh explicitly to include new data or changed settings.");
    let status = &snapshot.evaluation.surface_status;
    show_surface_status(ui, &surface_summary(status));
    ui.label(format!(
        "Elevation sources: {}",
        snapshot.evaluation.terrain_source_summary
    ));
    ui.label(format!(
        "Prediction: {} · {:.3} MHz",
        snapshot.evaluation.provenance.badge(),
        snapshot.input.frequency_mhz
    ));
    ui.label(format!(
        "Land-cover clutter: {}",
        if snapshot.input.land_cover.enabled {
            "enabled"
        } else {
            "disabled"
        }
    ));
    ui.add_space(4.0);
    inputs_disclosure(
        ui,
        "Endpoint radios & mounting",
        "Show the frozen radio parameters, mounting references and receiver figures for endpoints A and B.",
        false,
        |ui| {
            for (i, node) in [&snapshot.input.source, &snapshot.input.target]
                .into_iter()
                .enumerate()
            {
                ui.strong(format!(
                    "{} · {}",
                    if i == 0 { "A" } else { "B" },
                    node.name
                ))
                .on_hover_text(&node.name);
                ui.label(format!(
                    "Mounting {} {}",
                    units.height(node.antenna_height_agl),
                    super::annotations::reference_label(node.antenna_height_reference)
                ));
                ui.label(format!(
                    "System/configuration: {}",
                    if node.equipment_configuration_id.is_empty() {
                        "Unspecified"
                    } else {
                        &node.equipment_configuration_id
                    }
                ));
                ui.label(format!(
                    "TX {:.1} dBm · Gain {:.1} dBi · System loss {:.1} dB · Sensitivity {:.1} dBm",
                    node.tx_power_dbm,
                    node.antenna_gain_dbi,
                    node.system_loss_db,
                    node.rx_sensitivity_dbm
                ));
                ui.label(format!(
                    "Noise figure {:.1} dB · Noise bandwidth {:.0} Hz",
                    node.receiver_noise_figure_db, node.noise_equivalent_bandwidth_hz
                ));
            }
        },
    );
    inputs_disclosure(
        ui,
        "Receiver references & ambient noise",
        "Show directional receiver floor sources, environmental noise penalties and ambient-noise model settings.",
        false,
        |ui| {
            for (i, direction) in snapshot.budgets.iter().enumerate() {
                ui.strong(if i == 0 {
                    "A → B receiver B"
                } else {
                    "B → A receiver A"
                });
                match direction {
                    Ok(direction) => {
                        ui.label(format!(
                            "Received {:.1} dBm · Reference {:.1} dBm · Margin {:.1} dB",
                            direction.budget.received_level_dbm,
                            direction.budget.reference_level_dbm,
                            direction.budget.fade_margin_db
                        ));
                        if let Some(noise) = &direction.noise {
                            ui.label(format!(
                                "Source: {} · Model: {}",
                                match noise.noise_floor_source {
                                    crate::engine::ambient_noise::NoiseFloorSource::Modeled =>
                                        "modeled noise",
                                    crate::engine::ambient_noise::NoiseFloorSource::MeasuredOverride =>
                                        "measured total noise",
                                    crate::engine::ambient_noise::NoiseFloorSource::ReceiverFallback =>
                                        "receiver baseline",
                                },
                                noise.landcover_noise_model_version
                            ));
                            let penalty_note = if noise.noise_floor_source
                                == crate::engine::ambient_noise::NoiseFloorSource::MeasuredOverride
                            {
                                "describes the model; the measured floor is used instead"
                            } else {
                                "is already reflected in this floor; it is not subtracted again"
                            };
                            ui.label(format!(
                                "Environmental penalty {:.1} dB {penalty_note}.",
                                noise.environmental_noise_penalty_db
                            ));
                            for warning in noise.warnings.iter().take(16) {
                                ui.label(warning);
                            }
                            if let Some(atmospheric) = &noise.atmospheric {
                                ui.label(format!("Atmospheric noise: {atmospheric:?}"));
                            }
                        } else {
                            ui.label(
                                "Explicit rated sensitivity reference; ignores modeled local noise.",
                            );
                        }
                    }
                    Err(error) => {
                        ui.label(format!("Margin Unknown: {error}"));
                    }
                }
            }
            ui.label(format!(
                "Ambient-noise model: {} · Local/context radius: {}/{} · Population blend: {:.2}",
                snapshot.ambient_noise.model_version,
                units.distance(snapshot.ambient_noise.local_radius_m),
                units.distance(snapshot.ambient_noise.context_radius_m),
                snapshot.ambient_noise.population_blend
            ));
        },
    );
    inputs_disclosure(
        ui,
        "Surface & DEM preparation diagnostics",
        "Show probe availability counts, DEM source policy and preparation reports.",
        false,
        |ui| {
            ui.label(format!("Ground policy: {:?}", status.ground_policy));
            ui.label(format!(
                "Offline: {} · Acquisition requested: {} · Cache misses: {}",
                status.offline, status.acquisition_requested, status.cache_misses
            ));
            ui.label(format!(
                "DEM offline policy: {}",
                snapshot.terrain_config.downloads_offline
            ));
            ui.label(format!(
                "Observed ground: {} · Interpolated: {} · Estimated: {} · Missing: {}",
                status.observed_ground_probes,
                status.interpolated_ground_probes,
                status.estimated_ground_probes,
                status.missing_ground_probes
            ));
            ui.label(format!(
                "Observed surface: {} · Inferred: {} · Missing: {} · Registered raster probes: {}",
                status.observed_surface_probes,
                status.inferred_surface_probes,
                status.missing_surface_probes,
                status.registered_raster_probes
            ));
            ui.label(format!(
                "Rejected: {} · Failed source probes: {} · Incomplete catalogs: {}",
                status.rejected_probes,
                status.failed_source_probes,
                status.catalog_incomplete_surfaces
            ));
            let config = &snapshot.terrain_config;
            ui.label(format!(
                "DEM policy: local first {} · 3DEP {} · 3DEP mirror {} · GEDTM30 {} · GLO-30 {} · legacy fallback {}",
                config.local_dem_first,
                config.enable_3dep,
                config.enable_3dep_s3_mirror,
                config.enable_gedtm30,
                config.enable_glo30,
                config.enable_legacy_skadi_fallback
            ));
            ui.label(format!(
                "3DEP target {} · offsets 3DEP {} / GEDTM30 {} / GLO-30 {} · fallback elevation {}",
                units.height(config.three_dep_target_resolution_m),
                units.height(config.three_dep_vertical_offset_m),
                units.height(config.gedtm30_vertical_offset_m),
                units.height(config.glo30_vertical_offset_m),
                units.height(config.fallback_elevation_m)
            ));
            ui.label(format!(
                "Missing GLO-30 tiles treated as ocean: {}",
                config.assume_missing_glo30_tiles_are_ocean
            ));
            for source in config.local_dem_sources.iter().take(64) {
                ui.small(format!("Retained local DEM: {source:?}"));
            }
            if config.local_dem_sources.len() > 64 {
                ui.small(format!(
                    "{} more retained local DEM sources",
                    config.local_dem_sources.len() - 64
                ));
            }
            ui.small("Effective class colors identify land cover. Point-level measured/estimated provenance was not retained in this profile.");
            ui.separator();
            ui.strong("Preparation details");
            ui.label(format!(
                "Failed nodes: {} · Failed acquisitions: {} · Recovered nodes: {}",
                status.failed_nodes, status.failed_acquisitions, status.recovered_nodes
            ));
            egui::ScrollArea::vertical()
                .id_salt("link_profile_source_details")
                .max_height(180.)
                .show(ui, |ui| {
                    for detail in status.source_details.iter().take(64) {
                        ui.label(format!("{detail:?}"));
                    }
                    for error in status.preparation_errors.iter().take(64) {
                        ui.label(format!("{error:?}"));
                    }
                    for report in status.source_reports.iter().take(16) {
                        ui.label(format!(
                            "Source frame ({:.5}, {:.5}), bearing {:.3} rad, catalog complete: {}",
                            report.origin_lat,
                            report.origin_lon,
                            report.bearing_rad,
                            report.catalog_complete
                        ));
                        ui.label(format!("{:?}", report.preparation));
                        if report.omitted_failures > 0 {
                            ui.label(format!(
                                "{} additional failure details omitted",
                                report.omitted_failures
                            ));
                        }
                    }
                    if status.omitted_source_details
                        + status.omitted_source_reports
                        + status.omitted_preparation_errors
                        > 0
                    {
                        ui.label(format!(
                            "Omitted bounded details: {} sources, {} reports, {} errors",
                            status.omitted_source_details,
                            status.omitted_source_reports,
                            status.omitted_preparation_errors
                        ));
                    }
                });
        },
    );
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn link_profile_inputs_partial_surface() {
        let summary = surface_summary(&SurfaceStatus {
            enabled: true,
            total_probes: 90,
            policy_usable_probes: 1,
            ..Default::default()
        });
        assert!(summary.warning);
        assert!(summary.text.contains("1 of 90 profile probes"));
        assert!(summary.text.contains("categorical"));
        assert!(!summary.text.contains('%'));
        assert!(!summary.text.contains("confidence"));
        assert!(!summary.text.contains("DEM"));
    }
    #[test]
    fn link_profile_inputs_lidar_disabled() {
        let summary = surface_summary(&SurfaceStatus::default());
        assert!(summary.text.contains("disabled"));
        assert!(summary.text.contains("categorical"));
    }
    #[test]
    fn link_profile_inputs_zero_probes_is_unknown() {
        let summary = surface_summary(&SurfaceStatus {
            enabled: true,
            ..Default::default()
        });
        assert!(summary.warning);
        assert!(summary.text.contains("Unknown"));
    }
    #[test]
    fn link_profile_inputs_failure_without_offline_claim() {
        let summary = surface_summary(&SurfaceStatus {
            enabled: true,
            total_probes: 10,
            policy_usable_probes: 10,
            failed_nodes: 1,
            ..Default::default()
        });
        assert!(summary.warning);
        assert!(summary.text.contains("failures"));
        assert!(!summary.text.contains("offline"));
    }
}
