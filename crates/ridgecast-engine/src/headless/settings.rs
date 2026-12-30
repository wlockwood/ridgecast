//! Reading and changing the modelling settings a prediction depends on.
//!
//! Every number RidgeCast reports rests on these: which propagation model ran,
//! whether clutter obstructed the path, whether measured LiDAR surfaces were
//! used. Two runs with different settings are not comparable, and nothing in a
//! result makes that obvious, so a caller needs to be able to read them as well
//! as set them.
//!
//! # Scope
//!
//! Calculations capture this Engine's settings and keep them for their lifetime.
//! Changes affect subsequent requests; compatibility entry points also receive
//! the process-wide defaults. [`describe`] reports the Engine's current settings.

use super::engine::Engine;
use crate::engine::landcover::{LandCoverClass, LandCoverConfig};
use crate::engine::propagation::{DsmSource, GroundPolicy, PropagationModel, PropagationSettings};

/// The settings currently in force.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SettingsReport {
    /// `itm`, `p1812` (inspired), or `itu_r_p1812_7_outdoor`.
    pub propagation_model: &'static str,
    /// Legacy approximation field, normalized to its fixed 50% median.
    /// Complete outdoor statistics are stored in `p1812_complete`.
    pub p1812_time_percent: f64,
    pub itm: crate::engine::propagation::ItmSettings,
    pub p1812_complete: Option<crate::engine::p1812_complete::P1812Settings>,
    /// Whether measured LiDAR surfaces are used where available.
    pub measured_surfaces_enabled: bool,
    pub dsm_source: Option<&'static str>,
    pub lidar_ground_policy: GroundPolicy,
    /// Whether land-cover clutter obstructs predictions at all.
    pub land_cover_clutter_enabled: bool,
    /// Clutter height in metres for the classes most likely to matter.
    pub notable_clutter_heights_m: Vec<ClutterHeight>,
    pub offline: bool,
    pub gpu_available: bool,
    pub cache_root: std::path::PathBuf,
    /// What these settings mean for a reader of the results.
    pub notes: Vec<String>,
}

/// One land-cover class and the clutter it implies.
#[derive(Clone, Debug, serde::Serialize)]
pub struct ClutterHeight {
    pub class_code: u8,
    pub class_label: &'static str,
    pub clutter_height_m: f64,
    pub clutter_density_percent: f64,
}

fn model_name(model: PropagationModel) -> &'static str {
    match model {
        PropagationModel::ItmLongleyRice => "itm",
        PropagationModel::ItuRP1812 => "p1812",
        PropagationModel::ItuRP1812Complete => "itu_r_p1812_7_outdoor",
    }
}

fn dsm_source_name(source: DsmSource) -> &'static str {
    match source {
        DsmSource::Usgs3dep => "usgs_3dep",
        DsmSource::NoaaDigitalCoast => "noaa_digital_coast",
    }
}

/// The classes worth reporting without listing all twenty.
///
/// Forest and developed land are where clutter changes an answer most, and they
/// are the settings someone is most likely to want to check or override.
const NOTABLE_CLASSES: [LandCoverClass; 5] = [
    LandCoverClass::EvergreenForest,
    LandCoverClass::DeciduousForest,
    LandCoverClass::MixedForest,
    LandCoverClass::DevelopedLowIntensity,
    LandCoverClass::DevelopedHighIntensity,
];

/// Reports the settings in force, with notes on anything that makes results optimistic
/// or not comparable with other runs.
pub fn describe(engine: &Engine) -> SettingsReport {
    let propagation = engine.propagation();
    let land_cover = engine.land_cover_config();
    let measured = propagation.itm_dsm.enabled();

    let mut notes = vec![match propagation.model {
        PropagationModel::ItmLongleyRice => format!("ITM / Longley-Rice point-to-point mode 12, {}% confidence / {}% reliability loss non-exceedance. The GPU path supports only the legacy environment and statistics.", propagation.itm.confidence_percent, propagation.itm.reliability_percent),
        PropagationModel::ItuRP1812 => "P.1812-inspired terrain-diffraction approximation at fixed median; full mechanisms and time variability are absent. Its results are not comparable with the separately selectable complete outdoor backend.".into(),
        PropagationModel::ItuRP1812Complete => format!("Complete outdoor CPU backend {}; required DN/N0, zone, time/location, terminal coordinates and representative clutter are explicit. Existing inspired approximation is unchanged.",crate::engine::p1812_complete::REVISION),
    }];
    if !land_cover.enabled {
        notes.push(
            "Land-cover clutter is off, so trees and buildings do not obstruct any prediction. \
             Every result is optimistic, in forest and built-up areas substantially so."
                .to_string(),
        );
    }
    if !measured {
        notes.push(
            "Measured LiDAR surfaces are off, so clutter comes from land-cover categories rather \
             than from what is actually standing there."
                .to_string(),
        );
    }

    SettingsReport {
        propagation_model: model_name(propagation.model),
        p1812_time_percent: propagation.p1812_time_percent,
        itm: propagation.itm.clone(),
        p1812_complete: propagation.p1812_complete.clone(),
        measured_surfaces_enabled: measured,
        dsm_source: measured.then(|| dsm_source_name(propagation.itm_dsm.dsm_source)),
        lidar_ground_policy: propagation.itm_dsm.ground_policy,
        land_cover_clutter_enabled: land_cover.enabled,
        notable_clutter_heights_m: NOTABLE_CLASSES
            .iter()
            .map(|class| ClutterHeight {
                class_code: *class as u8,
                class_label: class.label(),
                clutter_height_m: land_cover.clutter_height(*class as u8),
                clutter_density_percent: land_cover.clutter_density(*class as u8),
            })
            .collect(),
        offline: engine.is_offline(),
        gpu_available: engine.gpu().is_some(),
        cache_root: engine.cache_root().to_path_buf(),
        notes,
    }
}

/// A change to the settings. Absent fields are left alone.
#[derive(Clone, Debug, Default)]
pub struct SettingsChange {
    /// Complete explicit environment and statistical settings; absent keeps the snapshot unchanged.
    pub itm: Option<crate::engine::propagation::ItmSettings>,
    pub p1812_complete: Option<crate::engine::p1812_complete::P1812Settings>,
    /// `itm`, `p1812` (inspired), or `itu_r_p1812_7_outdoor`.
    pub propagation_model: Option<String>,
    pub p1812_time_percent: Option<f64>,
    pub measured_surfaces_enabled: Option<bool>,
    /// `conservative_v1` or `legacy_minimum_return_v1`.
    pub lidar_ground_policy: Option<String>,
    pub land_cover_clutter_enabled: Option<bool>,
    /// Clutter height overrides, by land-cover class code.
    pub clutter_heights_m: Option<Vec<(u8, f64)>>,
    pub offline: Option<bool>,
}

impl SettingsChange {
    fn is_empty(&self) -> bool {
        self.propagation_model.is_none()
            && self.itm.is_none()
            && self.p1812_complete.is_none()
            && self.p1812_time_percent.is_none()
            && self.measured_surfaces_enabled.is_none()
            && self.lidar_ground_policy.is_none()
            && self.land_cover_clutter_enabled.is_none()
            && self.clutter_heights_m.is_none()
            && self.offline.is_none()
    }
}

/// Applies a settings change and reports what moved.
///
/// Changing the propagation model or the clutter model invalidates every result
/// computed before it, which the outcome says plainly: a caller comparing a new
/// number against an old one would otherwise be comparing two different models.
pub fn apply(engine: &Engine, change: &SettingsChange) -> Result<SettingsOutcome, String> {
    if change.is_empty() {
        return Err("the change sets nothing; give at least one field".to_string());
    }
    // Refused before anything else is touched, so the rest of the change is not
    // half-applied around it.
    if change.offline == Some(false) && engine.offline_is_locked() {
        return Err(
            "downloads were turned off when this server was started, and only the \
                    person running it can turn them back on, by restarting it without the \
                    offline option. Nothing was changed."
                .to_string(),
        );
    }

    let mut propagation: PropagationSettings = engine.propagation();
    let mut land_cover: LandCoverConfig = engine.land_cover_config();
    let mut changes = Vec::new();
    let mut invalidates_results = false;

    if let Some(itm) = &change.itm {
        itm.validate()?;
        propagation.itm = itm.clone();
        changes.push(format!("ITM environment/polarization and {}% confidence / {}% reliability requested (mdvar=12)", itm.confidence_percent, itm.reliability_percent));
        invalidates_results = true;
    }

    if let Some(settings) = &change.p1812_complete {
        settings.validate()?;
        propagation.p1812_complete = Some(settings.clone());
        changes
            .push("Complete outdoor P.1812 environmental/statistical assumptions supplied".into());
        invalidates_results = true;
    }
    if let Some(model) = change.propagation_model.as_deref() {
        propagation.model = match model.trim().to_ascii_lowercase().as_str() {
            "itm" | "longley_rice" => PropagationModel::ItmLongleyRice,
            "p1812" | "itu_r_p1812" => PropagationModel::ItuRP1812,
            "itu_r_p1812_7_outdoor" => PropagationModel::ItuRP1812Complete,
            other => {
                return Err(format!(
                    "unknown propagation_model {other:?}; expected itm, p1812 or itu_r_p1812_7_outdoor"
                ));
            }
        };
        changes.push(format!(
            "propagation model set to {}",
            model_name(propagation.model)
        ));
        invalidates_results = true;
    }
    if let Some(percent) = change.p1812_time_percent {
        if !(1.0..=99.0).contains(&percent) {
            return Err(format!(
                "p1812_time_percent must lie within 1..99; got {percent}"
            ));
        }
        // The range check above is kept for callers' input, but the inspired approximation
        // only models the median, so the stored value is always 50 whatever was asked.
        propagation.p1812_time_percent = 50.0;
        changes.push("The inspired approximation uses fixed 50% median. Use p1812_complete.time_percent for genuine time variability.".into());
        invalidates_results = true;
    }
    if let Some(enabled) = change.measured_surfaces_enabled {
        // Both halves move together: a caller asking for "measured surfaces"
        // means the node neighbourhoods and the link corridors, not one of them.
        propagation.itm_dsm.land_cover_blobs = enabled;
        propagation.itm_dsm.link_corridors = enabled;
        changes.push(format!("measured LiDAR surfaces {}", on_off(enabled)));
        invalidates_results = true;
    }
    if let Some(enabled) = change.land_cover_clutter_enabled {
        land_cover.enabled = enabled;
        changes.push(format!("land-cover clutter {}", on_off(enabled)));
        invalidates_results = true;
    }
    if let Some(policy) = change.lidar_ground_policy.as_deref() {
        propagation.itm_dsm.ground_policy = match policy {
            "conservative_v1" => GroundPolicy::ConservativeV1,
            "legacy_minimum_return_v1" => GroundPolicy::LegacyMinimumReturnV1,
            _ => {
                return Err(
                    "lidar_ground_policy must be conservative_v1 or legacy_minimum_return_v1"
                        .into(),
                );
            }
        };
        changes.push(format!(
            "LiDAR ground policy set to {}",
            propagation.itm_dsm.ground_policy.label()
        ));
        invalidates_results = true;
    }
    if let Some(heights) = &change.clutter_heights_m {
        for (code, height) in heights {
            if !(0.0..=200.0).contains(height) {
                return Err(format!(
                    "a clutter height must lie within 0..200 m; got {height} for class {code}"
                ));
            }
            land_cover.clutter_heights.insert(*code, *height);
            changes.push(format!(
                "{} clutter height set to {height} m",
                LandCoverClass::from_value(*code).label()
            ));
        }
        invalidates_results = true;
    }
    // Every fallible check must run before the first `engine.set_*` below, so a refused
    // change leaves the engine untouched (see the complete-mode test).
    if propagation.model == PropagationModel::ItuRP1812Complete {
        propagation
            .p1812_complete
            .as_ref()
            .ok_or("Complete P.1812 requires explicit p1812_complete settings")?
            .validate()?;
    }
    if let Some(offline) = change.offline {
        engine.set_offline(offline);
        changes.push(format!(
            "downloads {}",
            if offline { "disabled" } else { "enabled" }
        ));
    }

    engine.set_land_cover_config(land_cover);
    // Commit the engine's default for future jobs. Running jobs retain their
    // explicit immutable propagation snapshots.
    engine.with_propagation(propagation, || {});

    Ok(SettingsOutcome {
        changes,
        invalidates_results,
        settings: describe(engine),
    })
}

fn on_off(enabled: bool) -> &'static str {
    if enabled { "enabled" } else { "disabled" }
}

/// What a settings change did.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SettingsOutcome {
    /// One line per change, in plain language.
    pub changes: Vec<String>,
    /// Whether results computed before this are still comparable.
    pub invalidates_results: bool,
    /// The settings now in force.
    pub settings: SettingsReport,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_change_is_refused_rather_than_silently_doing_nothing() {
        let engine = test_engine();
        let error = apply(&engine, &SettingsChange::default()).unwrap_err();
        assert!(error.contains("sets nothing"), "{error}");
    }

    #[test]
    fn ground_policy_settings_are_reported_and_snapshot_reads_work_inside_operations() {
        let engine = test_engine();
        let change = SettingsChange {
            lidar_ground_policy: Some("legacy_minimum_return_v1".into()),
            ..Default::default()
        };
        let outcome = apply(&engine, &change).unwrap();
        assert!(outcome.invalidates_results);
        assert_eq!(
            outcome.settings.lidar_ground_policy,
            GroundPolicy::LegacyMinimumReturnV1
        );
        let captured =
            engine.with_propagation(PropagationSettings::default(), || engine.propagation());
        assert_eq!(captured.itm_dsm.ground_policy, GroundPolicy::ConservativeV1);
        assert!(
            apply(
                &engine,
                &SettingsChange {
                    lidar_ground_policy: Some("unknown".into()),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert_eq!(
            describe(&engine).lidar_ground_policy,
            GroundPolicy::ConservativeV1
        );
    }

    #[test]
    fn an_unknown_model_names_the_real_ones() {
        let engine = test_engine();
        let change = SettingsChange {
            propagation_model: Some("freespace".to_string()),
            ..SettingsChange::default()
        };
        let error = apply(&engine, &change).unwrap_err();
        assert!(error.contains("itm"), "{error}");
        assert!(error.contains("p1812"), "{error}");
    }

    #[test]
    fn switching_the_model_is_reported_as_invalidating_earlier_results() {
        let engine = test_engine();
        let change = SettingsChange {
            propagation_model: Some("p1812".to_string()),
            ..SettingsChange::default()
        };
        let outcome = apply(&engine, &change).unwrap();
        assert!(outcome.invalidates_results);
        assert_eq!(outcome.settings.propagation_model, "p1812");
        // Two models are not comparable, and a reader has to be told.
        assert!(
            outcome
                .settings
                .notes
                .iter()
                .any(|note| note.contains("not comparable")),
            "{:?}",
            outcome.settings.notes
        );
        // Put it back so the rest of this test runs against the engine's default model.
        apply(
            &engine,
            &SettingsChange {
                propagation_model: Some("itm".to_string()),
                ..SettingsChange::default()
            },
        )
        .unwrap();
    }

    #[test]
    fn complete_mode_requires_explicit_valid_environment_before_mutation() {
        let engine = test_engine();
        let before = engine.propagation();
        let invalid = SettingsChange {
            propagation_model: Some("itu_r_p1812_7_outdoor".into()),
            offline: Some(false),
            ..Default::default()
        };
        assert!(apply(&engine, &invalid).is_err());
        assert_eq!(engine.propagation(), before);
        assert!(
            engine.is_offline(),
            "invalid settings changed download state"
        );
        let settings = crate::engine::p1812_complete::P1812Settings {
            delta_n_n_per_km: Some(45.0),
            sea_level_refractivity_n: Some(326.0),
            radio_climatic_zone: Some(crate::engine::p1812_complete::RadioClimaticZone::Inland),
            ..Default::default()
        };
        let change = SettingsChange {
            p1812_complete: Some(settings),
            ..invalid
        };
        let outcome = apply(&engine, &change).unwrap();
        assert_eq!(outcome.settings.propagation_model, "itu_r_p1812_7_outdoor");
        assert!(outcome.invalidates_results);
        assert!(!engine.is_offline());
    }

    #[test]
    fn an_engine_started_offline_cannot_be_switched_online() {
        let engine = test_engine();
        engine.lock_offline_for_tests();
        let before = engine.propagation();
        let change = SettingsChange {
            propagation_model: Some("p1812".into()),
            offline: Some(false),
            ..SettingsChange::default()
        };
        let error = apply(&engine, &change).unwrap_err();
        assert!(error.contains("Nothing was changed"), "{error}");
        assert!(engine.is_offline());
        assert_eq!(
            engine.propagation(),
            before,
            "the rest of the change was applied"
        );

        // Staying offline, or changing something else, is still allowed.
        let change = SettingsChange {
            offline: Some(true),
            ..SettingsChange::default()
        };
        apply(&engine, &change).unwrap();
        assert!(engine.is_offline());
    }

    #[test]
    fn an_out_of_range_time_percentage_is_refused() {
        let engine = test_engine();
        for percent in [0.0, 100.0, -5.0] {
            let change = SettingsChange {
                p1812_time_percent: Some(percent),
                ..SettingsChange::default()
            };
            assert!(apply(&engine, &change).is_err(), "{percent} was accepted");
        }
    }

    #[test]
    fn an_absurd_clutter_height_is_refused() {
        let engine = test_engine();
        let change = SettingsChange {
            clutter_heights_m: Some(vec![(LandCoverClass::EvergreenForest as u8, 900.0)]),
            ..SettingsChange::default()
        };
        assert!(apply(&engine, &change).is_err());
    }

    #[test]
    fn a_clutter_override_takes_effect_and_is_reported_by_class_name() {
        let engine = test_engine();
        let code = LandCoverClass::EvergreenForest as u8;
        let change = SettingsChange {
            clutter_heights_m: Some(vec![(code, 31.0)]),
            ..SettingsChange::default()
        };
        let outcome = apply(&engine, &change).unwrap();
        assert!(
            outcome.changes.iter().any(|line| line.contains("31 m")),
            "{:?}",
            outcome.changes
        );
        let reported = outcome
            .settings
            .notable_clutter_heights_m
            .iter()
            .find(|entry| entry.class_code == code)
            .expect("evergreen forest is reported");
        assert!((reported.clutter_height_m - 31.0).abs() < 1e-9);
    }

    #[test]
    fn turning_clutter_off_is_called_out_as_optimistic() {
        let engine = test_engine();
        let outcome = apply(
            &engine,
            &SettingsChange {
                land_cover_clutter_enabled: Some(false),
                ..SettingsChange::default()
            },
        )
        .unwrap();
        assert!(!outcome.settings.land_cover_clutter_enabled);
        assert!(
            outcome
                .settings
                .notes
                .iter()
                .any(|note| note.contains("optimistic")),
            "{:?}",
            outcome.settings.notes
        );
    }

    #[test]
    fn the_report_names_the_classes_most_likely_to_change_an_answer() {
        let engine = test_engine();
        let report = describe(&engine);
        let labels: Vec<&str> = report
            .notable_clutter_heights_m
            .iter()
            .map(|entry| entry.class_label)
            .collect();
        assert!(
            labels.iter().any(|label| label.contains("Forest")),
            "{labels:?}"
        );
        assert!(
            labels.iter().any(|label| label.contains("Developed")),
            "{labels:?}"
        );
    }

    fn test_engine() -> super::super::engine::TestEngine {
        super::super::engine::TestEngine::new()
    }
}
