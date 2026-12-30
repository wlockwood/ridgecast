//! Directional receiver references and budgets from frozen path data.
use crate::engine::parallel::LinkEvaluation;
use crate::graph::models::ResolvedNodeProfile;
use crate::link_profile::DirectionalBudget;

/// Inputs shared by both directions of `build_directional_budgets`. `canceled` is polled between
/// the slow steps (noise-floor lookup, reverse propagation).
pub struct BudgetContext<'a> {
    pub land_cover: &'a crate::engine::landcover::LandCoverManager,
    pub population: Option<&'a crate::engine::population::PopulationManager>,
    pub ambient_noise: &'a crate::engine::ambient_noise::AmbientNoiseConfig,
    pub reference: ReferenceLevel,
    pub canceled: &'a dyn Fn() -> bool,
}

/// Budgets for `[endpoints[0] -> endpoints[1], endpoints[1] -> endpoints[0]]` from one frozen
/// evaluation of the path. Each direction succeeds or fails on its own (for example, noise that
/// is unavailable for one receiver), so a caller can still show the other. Computes receiver
/// noise, which can be slow; keep off the UI thread.
pub fn build_directional_budgets(
    evaluation: &LinkEvaluation,
    endpoints: &[ResolvedNodeProfile; 2],
    context: BudgetContext<'_>,
) -> [Result<DirectionalBudget, String>; 2] {
    std::array::from_fn(|direction| {
        if (context.canceled)() {
            return Err("Budget calculation canceled".into());
        }
        let transmitter = &endpoints[direction];
        let receiver = &endpoints[1 - direction];
        let noise = match context.reference {
            ReferenceLevel::Sensitivity => None,
            ReferenceLevel::NoiseFloor => Some(crate::engine::ambient_noise::calculate_for_node(
                receiver,
                evaluation.freq_mhz,
                context.land_cover,
                context.population,
                context.ambient_noise,
                None,
                0,
            )),
        };
        let reference = match &noise {
            Some(floor) => floor
                .complete_noise_floor_dbm()
                .ok_or_else(|| match &floor.atmospheric {
                    Some(status @ crate::engine::atmospheric::AtmosphericStatus::Unavailable {..}) => format!("Requested atmospheric receiver noise is unavailable; select compatible measured floors or provide supported verified noise inputs. {status:?}"),
                    _ => "Requested receiver noise is unavailable or non-finite".to_string(),
                })?,
            None => receiver.rx_sensitivity_dbm,
        };
        if (context.canceled)() {
            return Err("Budget calculation canceled".into());
        }
        let (loss, clutter_loss) = directional_loss(evaluation, endpoints, direction)?;
        if !loss.is_finite() || !reference.is_finite() {
            return Err(
                "Propagation or receiver reference is unavailable for this direction".into(),
            );
        }
        let mut result = budget(
            evaluation,
            transmitter,
            receiver,
            reference,
            context.reference,
            loss,
            direction == 1,
        );
        result.clutter_loss_db = clutter_loss;
        if !result.received_level_dbm.is_finite() || !result.fade_margin_db.is_finite() {
            return Err("Non-finite radio budget".into());
        }
        Ok(DirectionalBudget {
            budget: result,
            noise,
        })
    })
}
/// How a receiver's reference level was chosen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReferenceLevel {
    /// A modeled or measured noise floor. The honest choice, and the default.
    NoiseFloor,
    /// The receiver's rated sensitivity, ignoring the local noise environment.
    /// Optimistic anywhere with man-made noise.
    Sensitivity,
}

/// The full budget for one direction of one path.
#[derive(Clone, Debug, serde::Serialize)]
pub struct PathBudget {
    pub from_name: String,
    pub to_name: String,
    /// Effective radiated power toward the far end, accounting for the antenna
    /// pattern, in dBm.
    pub eirp_toward_far_end_dbm: f64,
    pub calibration_db: f64,
    pub path_loss_db: f64,
    /// How much of the path loss is attributable to land-cover clutter.
    pub clutter_loss_db: f64,
    /// Receiver gain toward the near end, in dBi.
    pub receive_gain_dbi: f64,
    /// Received signal level at the far end, in dBm.
    pub received_level_dbm: f64,
    /// The level the signal is compared against, in dBm.
    pub reference_level_dbm: f64,
    pub reference_level_kind: ReferenceLevel,
    /// How far the received signal sits above the reference, in dB. Negative
    /// means the link does not close.
    pub fade_margin_db: f64,
    /// Whether this direction closes at all.
    pub closes: bool,
    /// Off-boresight angle from the transmitter toward the far end, in degrees.
    /// `None` for an omnidirectional antenna.
    pub transmit_off_axis_deg: Option<f64>,
}

/// Builds one direction's budget from an already-computed path loss.
///
/// `reverse` marks the receiver-to-transmitter direction of the evaluated path: the ray's
/// elevation angle flips sign so antenna elevation patterns see the right tilt. The ray is the
/// straight geometric one, not the refracted path.
pub fn budget(
    evaluation: &LinkEvaluation,
    transmitter: &ResolvedNodeProfile,
    receiver: &ResolvedNodeProfile,
    reference_level_dbm: f64,
    reference_level_kind: ReferenceLevel,
    path_loss_db: f64,
    reverse: bool,
) -> PathBudget {
    let toward_receiver = crate::graph::models::bearing_deg(
        transmitter.lat,
        transmitter.lon,
        receiver.lat,
        receiver.lon,
    );
    let toward_transmitter = crate::graph::models::bearing_deg(
        receiver.lat,
        receiver.lon,
        transmitter.lat,
        transmitter.lon,
    );
    let elevation = evaluation.geometric_ray_elevation_deg() * if reverse { -1.0 } else { 1.0 };
    let eirp = transmitter.eirp_for_ray(toward_receiver, elevation);
    let receive_gain_dbi = receiver.gain_for_ray_dbi(toward_transmitter, -elevation);
    let calibration_db = transmitter.calibration.map_or(0., |c| c.value());
    let received_level_dbm =
        eirp + calibration_db - path_loss_db + receive_gain_dbi - receiver.system_loss_db;
    let fade_margin_db = received_level_dbm - reference_level_dbm;
    PathBudget {
        from_name: transmitter.name.clone(),
        to_name: receiver.name.clone(),
        eirp_toward_far_end_dbm: eirp,
        calibration_db,
        path_loss_db,
        clutter_loss_db: evaluation.landcover_loss_db,
        receive_gain_dbi,
        received_level_dbm,
        reference_level_dbm,
        reference_level_kind,
        fade_margin_db,
        closes: fade_margin_db >= 0.0,
        transmit_off_axis_deg: transmitter.antenna_directional.then(|| {
            crate::graph::models::signed_angle_delta_deg(
                toward_receiver,
                transmitter.antenna_azimuth_deg,
            )
        }),
    }
}

/// Returns `(path_loss_db, clutter_loss_db)` for `direction` (0 = as evaluated, 1 = reverse).
/// The stored evaluation is for direction 0. Most models are reciprocal and reuse it, but
/// complete P.1812 depends on which end is the receiver, so direction 1 is recomputed with the
/// receiver at the start of the profile, and its clutter loss is the difference from a
/// bare-ground run of the same reverse path.
fn directional_loss(
    evaluation: &LinkEvaluation,
    endpoints: &[ResolvedNodeProfile; 2],
    direction: usize,
) -> Result<(f64, f64), String> {
    if evaluation.profile.len() < 2
        || evaluation.terrain_profile.len() != evaluation.profile.len()
        || evaluation.clutter_profile.len() != evaluation.profile.len()
    {
        return Err("Incomplete propagation profile".into());
    }
    let loss = if direction == 1
        && evaluation.propagation.model
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
    {
        crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
            &evaluation.propagation,
            evaluation.freq_mhz,
            evaluation.tx_height_m,
            evaluation.rx_height_m,
            evaluation.distance_m / (evaluation.profile.len() - 1) as f64,
            &evaluation.profile,
            crate::engine::propagation::TerminalContext {
                receiver_at_start: true,
                endpoints: Some([
                    (endpoints[0].lat, endpoints[0].lon),
                    (endpoints[1].lat, endpoints[1].lon),
                ]),
                clutter_profile: Some(&evaluation.clutter_profile),
                tx_height_agl_m: evaluation.tx_height_m,
                rx_height_agl_m: evaluation.rx_height_m,
                tx_clutter_m: evaluation.clutter_profile[0],
                rx_clutter_m: *evaluation.clutter_profile.last().unwrap_or(&0.),
            },
        )
        .path_loss_db
    } else {
        evaluation.path_loss_db
    };
    let clutter_loss = if direction == 1
        && evaluation.propagation.model
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
    {
        // Complete P.1812 includes directional terminal/clutter corrections.
        // Compare to a separately evaluated reverse bare-ground baseline.
        let zero = vec![0.; evaluation.terrain_profile.len()];
        let tx_height = endpoints[0].height_agl_over(0.);
        let rx_height = endpoints[1].height_agl_over(0.);
        let bare =
            crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                &evaluation.propagation,
                evaluation.freq_mhz,
                tx_height,
                rx_height,
                evaluation.distance_m / (evaluation.terrain_profile.len() - 1) as f64,
                &evaluation.terrain_profile,
                crate::engine::propagation::TerminalContext {
                    receiver_at_start: true,
                    endpoints: Some([
                        (endpoints[0].lat, endpoints[0].lon),
                        (endpoints[1].lat, endpoints[1].lon),
                    ]),
                    clutter_profile: Some(&zero),
                    tx_height_agl_m: tx_height,
                    rx_height_agl_m: rx_height,
                    tx_clutter_m: 0.,
                    rx_clutter_m: 0.,
                },
            )
            .path_loss_db;
        loss - bare
    } else {
        evaluation.landcover_loss_db
    };
    Ok((loss, clutter_loss))
}

/// Reuse receiver references captured with the accepted profile. Height changes
/// cannot silently refresh environmental noise from a newly populated cache.
pub fn budgets_with_retained_references(
    evaluation: &LinkEvaluation,
    endpoints: &[ResolvedNodeProfile; 2],
    retained: &[Result<DirectionalBudget, String>; 2],
    canceled: &dyn Fn() -> bool,
) -> [Result<DirectionalBudget, String>; 2] {
    std::array::from_fn(|direction| {
        if canceled() {
            return Err("Budget calculation canceled".into());
        }
        let prior = retained[direction].as_ref().map_err(Clone::clone)?;
        let (loss, clutter_loss) = directional_loss(evaluation, endpoints, direction)?;
        if !loss.is_finite() {
            return Err("Propagation unavailable for this direction".into());
        }
        let mut result = budget(
            evaluation,
            &endpoints[direction],
            &endpoints[1 - direction],
            prior.budget.reference_level_dbm,
            prior.budget.reference_level_kind,
            loss,
            direction == 1,
        );
        result.clutter_loss_db = clutter_loss;
        if !result.received_level_dbm.is_finite() || !result.fade_margin_db.is_finite() {
            return Err("Non-finite radio budget".into());
        }
        Ok(DirectionalBudget {
            budget: result,
            noise: prior.noise.clone(),
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::download_tracker::TestOfflineScope;
    fn evaluated() -> (
        tempfile::TempDir,
        LinkEvaluation,
        [ResolvedNodeProfile; 2],
        std::sync::Arc<crate::engine::landcover::LandCoverManager>,
    ) {
        let (scratch, input, terrain, land_cover) = crate::link_eval::preparation_tests::fixture();
        let evaluation = crate::link_eval::evaluate_link_profile_with_settings(
            &input.source,
            &input.target,
            input.frequency_mhz,
            &terrain,
            &land_cover,
            &input.land_cover,
            &input.propagation,
        )
        .unwrap();
        (
            scratch,
            evaluation,
            [input.source, input.target],
            land_cover,
        )
    }
    #[test]
    fn link_profile_asymmetric_receiver_floors() {
        // Receiver noise samples land cover even when propagation clutter
        // is off. Keep the empty synthetic cache through both directions.
        let _offline = TestOfflineScope::new();
        let (_scratch, evaluation, mut endpoints, land_cover) = evaluated();
        endpoints[0].receiver_noise_figure_db = 20.;
        endpoints[1].receiver_noise_figure_db = 4.;
        let results = build_directional_budgets(
            &evaluation,
            &endpoints,
            BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &Default::default(),
                reference: ReferenceLevel::NoiseFloor,
                canceled: &|| false,
            },
        );
        let forward = results[0].as_ref().unwrap();
        let reverse = results[1].as_ref().unwrap();
        assert!(
            (reverse.budget.reference_level_dbm - forward.budget.reference_level_dbm - 16.).abs()
                < 0.001
        );
        assert_ne!(
            forward.budget.reference_level_dbm,
            endpoints[1].rx_sensitivity_dbm
        );
        assert_eq!(
            forward.budget.received_level_dbm - forward.budget.reference_level_dbm,
            forward.budget.fade_margin_db
        );
    }
    #[test]
    fn link_profile_missing_noise_keeps_geometry() {
        let _offline = TestOfflineScope::new();
        let (_scratch, evaluation, endpoints, land_cover) = evaluated();
        let ambient_noise = crate::engine::ambient_noise::AmbientNoiseConfig {
            atmospheric: Some(
                crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 12),
            ),
            ..Default::default()
        };
        let results = build_directional_budgets(
            &evaluation,
            &endpoints,
            BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &ambient_noise,
                reference: ReferenceLevel::NoiseFloor,
                canceled: &|| false,
            },
        );
        assert!(results.iter().all(Result::is_err));
        assert!(results[0].as_ref().unwrap_err().contains("atmospheric"));
        let geometry = crate::link_profile::analyze_profile(
            crate::link_profile::ProfileDiagnosticsRequest {
                evaluation: &evaluation,
                endpoints: &endpoints,
                configured_heights_m: [
                    endpoints[0].antenna_height_agl,
                    endpoints[1].antenna_height_agl,
                ],
            },
            &|| false,
        )
        .unwrap();
        assert_eq!(geometry.direct_ray_clear, Some(true));
        assert!(!geometry.samples.is_empty());
    }
    #[test]
    fn link_profile_reverse_model_failure_is_directional() {
        let (_scratch, mut evaluation, endpoints, land_cover) = evaluated();
        // A prepared forward artifact remains usable independently of an
        // unsupported reverse model/environment contract.
        evaluation.propagation.model =
            crate::engine::propagation::PropagationModel::ItuRP1812Complete;
        evaluation.propagation.p1812_complete = None;
        let results = build_directional_budgets(
            &evaluation,
            &endpoints,
            BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &Default::default(),
                reference: ReferenceLevel::Sensitivity,
                canceled: &|| false,
            },
        );
        assert!(results[0].is_ok());
        assert!(results[1].is_err());
    }

    #[test]
    fn directional_loss_rejects_incomplete_terrain_profile() {
        let (_scratch, mut evaluation, endpoints, land_cover) = evaluated();
        evaluation.terrain_profile.clear();
        let results = build_directional_budgets(
            &evaluation,
            &endpoints,
            BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &Default::default(),
                reference: ReferenceLevel::Sensitivity,
                canceled: &|| false,
            },
        );
        assert!(results.iter().all(Result::is_err));
    }
    #[test]
    fn link_profile_budget_does_not_read_cached_network_link() {
        let _offline = TestOfflineScope::new();
        let (_scratch, evaluation, endpoints, land_cover) = evaluated();
        let result = build_directional_budgets(
            &evaluation,
            &endpoints,
            BudgetContext {
                land_cover: &land_cover,
                population: None,
                ambient_noise: &Default::default(),
                reference: ReferenceLevel::NoiseFloor,
                canceled: &|| false,
            },
        );
        // No persisted graph edge or cached graph noise row is supplied.
        assert!(result.iter().all(Result::is_ok));
        let mut changed = evaluation.clone();
        changed.path_loss_db += 7.;
        let proposed = budgets_with_retained_references(&changed, &endpoints, &result, &|| false);
        for i in 0..2 {
            assert_eq!(
                proposed[i].as_ref().unwrap().budget.reference_level_dbm,
                result[i].as_ref().unwrap().budget.reference_level_dbm
            );
            assert!(
                (proposed[i].as_ref().unwrap().budget.fade_margin_db
                    - result[i].as_ref().unwrap().budget.fade_margin_db
                    + 7.)
                    .abs()
                    < 0.001
            );
        }
    }
}
