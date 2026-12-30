//! Explicit co-channel scenarios. These never alter the legacy noise/SNR model.
use crate::analysis::jobs::CancellationToken;
use crate::graph::models::ResolvedNodeProfile;
use std::collections::HashSet;

/// Upper bound on named interferers per scenario; each costs a full terrain-path prediction.
pub const MAX_INTERFERERS: usize = 64;
/// Reported in every `ScenarioReport` so saved results can be matched to the model that made them.
pub const SCENARIO_VERSION: &str = "cochannel-cpu-v1";

/// How the selected background level relates to the named interferers; decides whether their
/// power is added to it (which would double-count if the floor already contains them).
#[derive(Clone, Copy, Debug, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum BackgroundPolicy {
    /// The selected floor already contains these transmissions: expose their
    /// contributions but do not add them a second time.
    SelectedFloorIncludesInterferers,
    /// Caller explicitly declares the selected measurement/model excludes them.
    SelectedFloorExcludesInterferers,
    /// Use receiver + incidental man-made noise, excluding measurements and the
    /// shared-band traffic prior. Named transmitters supply the traffic term.
    ModeledWithoutOccupancy,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CoChannelInterferer {
    pub id: String,
    pub name: String,
    pub transmitter: ResolvedNodeProfile,
    /// Explicit fraction of received power admitted by the receiver channel.
    /// This is co-channel overlap, not an adjacent-channel desense model.
    pub overlap_fraction: f64,
}

/// A user-authored set of named co-channel transmitters plus the background-accounting policy.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct CoChannelScenario {
    pub background_policy: BackgroundPolicy,
    pub interferers: Vec<CoChannelInterferer>,
}

impl CoChannelScenario {
    /// Rejects oversized scenarios, duplicate or empty IDs, bad coordinates, an overlap outside
    /// 0..=1, and non-finite radio inputs. Scenarios arrive from files and MCP callers, so this
    /// runs before any propagation work.
    pub fn validate(&self) -> Result<(), String> {
        if self.interferers.len() > MAX_INTERFERERS {
            return Err(format!(
                "co-channel scenarios are limited to {MAX_INTERFERERS} interferers"
            ));
        }
        let mut ids = HashSet::new();
        for source in &self.interferers {
            if source.id.trim().is_empty() || source.id.len() > 256 || !ids.insert(&source.id) {
                return Err("interferer IDs must be unique and contain 1..256 bytes".into());
            }
            if source.name.trim().is_empty() || source.name.len() > 1024 {
                return Err("interferers need a name of at most 1024 bytes".into());
            }
            crate::headless::query::validate_coordinate(
                source.transmitter.lat,
                source.transmitter.lon,
            )?;
            if !(0.0..=1.0).contains(&source.overlap_fraction)
                || !source.transmitter.tx_power_dbm.is_finite()
                || !source.transmitter.system_loss_db.is_finite()
                || !source.transmitter.antenna_height_agl.is_finite()
                || !source.transmitter.antenna_gain_dbi.is_finite()
            {
                return Err(format!(
                    "interferer {} has invalid overlap or radio inputs",
                    source.id
                ));
            }
        }
        Ok(())
    }
}

/// One interferer's predicted result. Both power fields are `None` when the overlap is zero
/// (no prediction is run) or the prediction failed, in which case `unavailable_reason` explains.
#[derive(Clone, Debug, serde::Serialize)]
pub struct InterfererContribution {
    pub id: String,
    pub name: String,
    pub overlap_fraction: f64,
    /// Predicted power at the receiver before applying `overlap_fraction`.
    pub received_power_dbm: Option<f64>,
    /// `received_power_dbm` scaled by `overlap_fraction`; this is what enters the sum.
    pub coupled_power_dbm: Option<f64>,
    pub unavailable_reason: Option<String>,
}

/// Outcome of `evaluate_scenario`. `legacy_snr_db` is the plain signal-minus-background figure the
/// non-scenario model reports, kept alongside `sinr_db` for comparison.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ScenarioReport {
    pub version: &'static str,
    pub background_policy: BackgroundPolicy,
    pub desired_signal_dbm: f64,
    pub selected_background_dbm: f64,
    pub legacy_snr_db: f64,
    /// `None` when a counted interferer's power could not be predicted, since the true total is
    /// then unknown; `sinr_db` is `None` with it.
    pub background_plus_interference_dbm: Option<f64>,
    pub sinr_db: Option<f64>,
    pub contributions: Vec<InterfererContribution>,
    pub assumptions: Vec<String>,
}

/// Stable logarithmic power sum, avoiding overflow for large finite dBm inputs.
pub fn sum_power_dbm(a: f64, b: f64) -> f64 {
    let peak = a.max(b);
    peak + 10.0 * (10.0_f64.powf((a - peak) / 10.0) + 10.0_f64.powf((b - peak) / 10.0)).log10()
}

/// Combines the background and each interferer's predicted power into a `ScenarioReport`.
///
/// `received_power` is called once per interferer with nonzero overlap and returns that
/// transmitter's power at the receiver in dBm (propagation is the caller's job). If a counted
/// interferer fails or is non-finite the totals become `None` rather than silently omitting
/// it. Under `SelectedFloorIncludesInterferers` contributions are reported but not summed.
/// Returns `Err` for an invalid scenario, non-finite inputs, or cancellation.
pub fn evaluate_scenario(
    desired_signal_dbm: f64,
    background_dbm: f64,
    scenario: &CoChannelScenario,
    cancel: &CancellationToken,
    mut received_power: impl FnMut(&ResolvedNodeProfile) -> Result<f64, String>,
) -> Result<ScenarioReport, String> {
    cancel.check().map_err(|e| e.to_string())?;
    scenario.validate()?;
    if !desired_signal_dbm.is_finite() || !background_dbm.is_finite() {
        return Err("scenario signal and background must be finite dBm values".into());
    }
    let includes = scenario.background_policy == BackgroundPolicy::SelectedFloorIncludesInterferers;
    let mut total = Some(background_dbm);
    let mut contributions = Vec::new();
    for source in &scenario.interferers {
        cancel.check().map_err(|e| e.to_string())?;
        let mut row = InterfererContribution {
            id: source.id.clone(),
            name: source.name.clone(),
            overlap_fraction: source.overlap_fraction,
            received_power_dbm: None,
            coupled_power_dbm: None,
            unavailable_reason: None,
        };
        if source.overlap_fraction > 0.0 {
            match received_power(&source.transmitter) {
                Ok(dbm) if dbm.is_finite() => {
                    let coupled = dbm + 10.0 * source.overlap_fraction.log10();
                    row.received_power_dbm = Some(dbm);
                    row.coupled_power_dbm = Some(coupled);
                    if !includes {
                        total = total.map(|base| sum_power_dbm(base, coupled));
                    }
                }
                result => {
                    row.unavailable_reason = Some(
                        result
                            .err()
                            .unwrap_or_else(|| "nonfinite predicted interfering power".into()),
                    );
                    if !includes {
                        total = None;
                    }
                }
            }
        }
        contributions.push(row);
    }
    cancel.check().map_err(|e| e.to_string())?;
    Ok(ScenarioReport {
        version: SCENARIO_VERSION, background_policy: scenario.background_policy,
        desired_signal_dbm, selected_background_dbm: background_dbm,
        legacy_snr_db: desired_signal_dbm - background_dbm,
        background_plus_interference_dbm: total,
        sinr_db: total.map(|noise| desired_signal_dbm - noise), contributions,
        assumptions: vec![
            "CPU propagation and endpoint antenna gains predict each named transmitter at the receiver; powers sum in linear units.".into(),
            "Overlap fractions are explicit co-channel power coupling assumptions; no adjacent-channel desense is inferred.".into(),
            if includes { "Selected background is declared to contain these interferers; their powers are reported without being counted twice." }
            else { "Named interfering powers are added to a background explicitly declared to exclude them." }.into(),
        ],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scenario(count: usize, policy: BackgroundPolicy) -> CoChannelScenario {
        CoChannelScenario {
            background_policy: policy,
            interferers: (0..count)
                .map(|i| CoChannelInterferer {
                    id: i.to_string(),
                    name: format!("Source {i}"),
                    transmitter: crate::graph::models::NodeProfile::default().resolve(None),
                    overlap_fraction: 1.0,
                })
                .collect(),
        }
    }
    #[test]
    fn power_sums_match_zero_one_two_hand_calculated_sources() {
        let token = CancellationToken::new();
        for (count, expected_noise) in [
            (0, -100.0),
            (1, -96.98970004336019),
            (2, -95.22878745280337),
        ] {
            let report = evaluate_scenario(
                -70.0,
                -100.0,
                &scenario(count, BackgroundPolicy::SelectedFloorExcludesInterferers),
                &token,
                |_| Ok(-100.0),
            )
            .unwrap();
            assert!(
                (report.background_plus_interference_dbm.unwrap() - expected_noise).abs() < 1e-10
            );
            assert!((report.sinr_db.unwrap() - (-70.0 - expected_noise)).abs() < 1e-10);
        }
    }
    #[test]
    fn measurements_missing_paths_overlap_and_cancellation_are_explicit() {
        let token = CancellationToken::new();
        let report = evaluate_scenario(
            -70.0,
            -90.0,
            &scenario(2, BackgroundPolicy::SelectedFloorIncludesInterferers),
            &token,
            |_| Ok(-95.0),
        )
        .unwrap();
        assert_eq!(report.sinr_db, Some(20.0));
        let mut input = scenario(1, BackgroundPolicy::SelectedFloorExcludesInterferers);
        assert!(
            evaluate_scenario(-70.0, -100.0, &input, &token, |_| Err(
                "terrain unavailable".into()
            ))
            .unwrap()
            .sinr_db
            .is_none()
        );
        input.interferers[0].overlap_fraction = 0.0;
        assert_eq!(
            evaluate_scenario(-70.0, -100.0, &input, &token, |_| panic!(
                "zero overlap must not run terrain"
            ))
            .unwrap()
            .sinr_db,
            Some(30.0)
        );
        token.cancel();
        assert!(evaluate_scenario(-70.0, -100.0, &input, &token, |_| Ok(-100.0)).is_err());
    }
}
