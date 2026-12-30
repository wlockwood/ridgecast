//! Complete outdoor P.1812-7 CPU implementation, with ITU-advised P.1812-6 troposcatter correction.
//! The separately named inspired model and its serialized identifier remain unchanged.

use super::propagation::ItmPolarization;
use serde::{Deserialize, Serialize};

/// Identifier of the implemented procedure; stored in settings and rejected if it differs, so a
/// saved file cannot silently run under a different algorithm.
pub const REVISION: &str = "itu-p1812-7-outdoor-crc-62e7b871-troposcatter6-v1";

/// Radio-climatic zone; `code` gives the integer the ITU procedure uses (2 is unused here).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RadioClimaticZone {
    Sea,
    CoastalLand,
    Inland,
}
impl RadioClimaticZone {
    pub const fn code(self) -> i32 {
        match self {
            Self::Sea => 1,
            Self::CoastalLand => 3,
            Self::Inland => 4,
        }
    }
}

/// User-supplied P.1812 environment. The `Option` fields default to `None` on purpose:
/// `validate` fails until the user states them, so no climate is ever guessed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct P1812Settings {
    pub revision: String,
    /// Radio-refractivity lapse rate DN, N-units per km.
    pub delta_n_n_per_km: Option<f64>,
    /// Sea-level surface refractivity N0, N-units.
    pub sea_level_refractivity_n: Option<f64>,
    /// Explicit uniform zone for application-generated profiles. No automatic coastal mapping.
    pub radio_climatic_zone: Option<RadioClimaticZone>,
    /// Percentage of time the loss is not exceeded; valid 1..50.
    pub time_percent: f64,
    /// Percentage of locations; valid 1..99.
    pub location_percent: f64,
    pub polarization: ItmPolarization,
    /// Spacing, metres, the backend resamples the profile to; valid 1..1000.
    pub prediction_resolution_m: f64,
    /// Distance from each terminal to the coast, km; `None` is passed to the backend as NaN.
    pub coast_distance_tx_km: Option<f64>,
    pub coast_distance_rx_km: Option<f64>,
}

impl Default for P1812Settings {
    fn default() -> Self {
        Self {
            revision: REVISION.into(),
            delta_n_n_per_km: None,
            sea_level_refractivity_n: None,
            radio_climatic_zone: None,
            time_percent: 50.0,
            location_percent: 50.0,
            polarization: ItmPolarization::Vertical,
            prediction_resolution_m: 100.0,
            coast_distance_tx_km: None,
            coast_distance_rx_km: None,
        }
    }
}
impl P1812Settings {
    /// Checks the settings are complete and within the ranges the ITU procedure defines.
    pub fn validate(&self) -> Result<(), String> {
        if self.revision != REVISION {
            return Err("Unknown complete P.1812 implementation revision".into());
        }
        if !self
            .delta_n_n_per_km
            .is_some_and(|v| (-100.0..=156.0).contains(&v))
        {
            return Err("Complete P.1812 requires explicit finite DN within -100..156 N/km".into());
        }
        if !self
            .sea_level_refractivity_n
            .is_some_and(|v| (0.0..=500.0).contains(&v))
        {
            return Err("Complete P.1812 requires explicit finite N0 within 0..500 N-units".into());
        }
        if self.radio_climatic_zone.is_none() {
            return Err("Complete P.1812 requires an explicit radio-climatic zone; sea/coasts are never inferred from terrain or NLCD".into());
        }
        if !(1.0..=50.0).contains(&self.time_percent)
            || !(1.0..=99.0).contains(&self.location_percent)
        {
            return Err(
                "Complete P.1812 time percentage must be 1..50 and location percentage 1..99"
                    .into(),
            );
        }
        if !(1.0..=1000.0).contains(&self.prediction_resolution_m) {
            return Err("Complete P.1812 prediction resolution must be 1..1000 m".into());
        }
        for distance in [self.coast_distance_tx_km, self.coast_distance_rx_km]
            .into_iter()
            .flatten()
        {
            if !(0.0..=3000.0).contains(&distance) {
                return Err(
                    "Complete P.1812 coast distances must be finite within 0..3000 km".into(),
                );
            }
        }
        Ok(())
    }
}

// Bridge to the C++ port of the ITU reference code (`p1812_complete.h`). `Mechanisms` exposes
// the intermediate terms so tests can compare each against the ITU's published values.
#[cxx::bridge(namespace = "ridgecast_p1812")]
pub mod ffi {
    struct Mechanisms {
        beta0: f64,
        water_fraction: f64,
        free_space_db: f64,
        los_db: f64,
        diffraction_db: f64,
        diffraction_median_loss_db: f64,
        diffraction_loss_db: f64,
        troposcatter_db: f64,
        ducting_db: f64,
        combined_db: f64,
    }
    struct Inputs {
        frequency_ghz: f64,
        time_percent: f64,
        location_percent: f64,
        tx_lat: f64,
        tx_lon: f64,
        rx_lat: f64,
        rx_lon: f64,
        tx_height_agl_m: f64,
        rx_height_agl_m: f64,
        vertical: bool,
        prediction_resolution_m: f64,
        coast_tx_km: f64,
        coast_rx_km: f64,
        delta_n: f64,
        n0: f64,
    }
    // SAFETY: cxx checks the header signatures. The native wrapper borrows
    // the input slices only for this call and returns owned results.
    unsafe extern "C++" {
        include!("p1812_complete.h");
        fn calculate(
            inputs: &Inputs,
            distances_km: &[f64],
            ground_m: &[f64],
            clutter_m: &[f64],
            zones: &[i32],
        ) -> f64;
        fn mechanisms(
            inputs: &Inputs,
            distances_km: &[f64],
            ground_m: &[f64],
            clutter_m: &[f64],
            zones: &[i32],
        ) -> Mechanisms;
    }
}

/// One path's geometry and profile. All slices share one length: distances from the transmitter
/// in km (starting at 0), bare-earth elevation in metres, and clutter height in metres.
pub struct PathInputs<'a> {
    pub frequency_mhz: f64,
    pub endpoints: [(f64, f64); 2],
    pub tx_height_agl_m: f64,
    pub rx_height_agl_m: f64,
    pub distances_km: &'a [f64],
    pub bare_earth_m: &'a [f64],
    /// Required representative heights, including explicit zero for known bare terrain.
    pub clutter_m: &'a [f64],
    /// Optional mixed-zone profile. When absent, the explicit settings uniform zone is used.
    pub radio_zones: Option<&'a [i32]>,
}

/// Basic transmission loss in dB for the path, exceeded for the settings' time and location
/// percentages. Inputs are fully validated first (the C++ side is never handed out-of-range
/// or malformed data); a backend result that is not finite is an `Err`, never a fallback value.
pub fn calculate(inputs: PathInputs<'_>, settings: &P1812Settings) -> Result<f64, String> {
    settings.validate()?;
    let n = inputs.bare_earth_m.len();
    if !(3..=20_000).contains(&n) || inputs.distances_km.len() != n || inputs.clutter_m.len() != n {
        return Err("Complete P.1812 needs 3..20000 matching bare-earth, distance and representative-clutter samples".into());
    }
    if !(30.0..=6000.0).contains(&inputs.frequency_mhz) {
        return Err("Complete P.1812 supports 30..6000 MHz".into());
    }
    for height in [inputs.tx_height_agl_m, inputs.rx_height_agl_m] {
        if !(1.0..=3000.0).contains(&height) {
            return Err("Complete P.1812 antenna height must be 1..3000 m above bare earth".into());
        }
    }
    for (lat, lon) in inputs.endpoints {
        if !(-80.0..=80.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
            return Err("Complete P.1812 requires endpoint coordinates within latitude ±80 and longitude ±180 degrees".into());
        }
    }
    if inputs.distances_km[0] != 0.0
        || !(0.0..=3000.0).contains(&inputs.distances_km[n - 1])
        || inputs
            .distances_km
            .windows(2)
            .any(|v| !v[0].is_finite() || !v[1].is_finite() || v[1] <= v[0])
    {
        return Err("Complete P.1812 distances must start at zero, strictly increase, and end within 3000 km".into());
    }
    if inputs.bare_earth_m.iter().any(|v| !v.is_finite())
        || inputs.clutter_m.iter().any(|v| !(0.0..=1000.0).contains(v))
    {
        return Err("Complete P.1812 ground must be finite and representative clutter finite within 0..1000 m".into());
    }
    let uniform;
    let zones = if let Some(zones) = inputs.radio_zones {
        if zones.len() != n || zones.iter().any(|v| ![1, 3, 4].contains(v)) {
            return Err("Complete P.1812 radio-climatic profile must match sample count and contain sea=1, coastal=3 or inland=4".into());
        }
        zones
    } else {
        uniform = vec![
            settings
                .radio_climatic_zone
                .ok_or("Missing P.1812 zone")?
                .code();
            n
        ];
        &uniform
    };
    let value = ffi::calculate(
        &ffi::Inputs {
            frequency_ghz: inputs.frequency_mhz / 1000.0,
            time_percent: settings.time_percent,
            location_percent: settings.location_percent,
            tx_lat: inputs.endpoints[0].0,
            tx_lon: inputs.endpoints[0].1,
            rx_lat: inputs.endpoints[1].0,
            rx_lon: inputs.endpoints[1].1,
            tx_height_agl_m: inputs.tx_height_agl_m,
            rx_height_agl_m: inputs.rx_height_agl_m,
            vertical: settings.polarization == ItmPolarization::Vertical,
            prediction_resolution_m: settings.prediction_resolution_m,
            coast_tx_km: settings.coast_distance_tx_km.unwrap_or(f64::NAN),
            coast_rx_km: settings.coast_distance_rx_km.unwrap_or(f64::NAN),
            delta_n: settings.delta_n_n_per_km.ok_or("Missing DN")?,
            n0: settings.sea_level_refractivity_n.ok_or("Missing N0")?,
        },
        inputs.distances_km,
        inputs.bare_earth_m,
        inputs.clutter_m,
        zones,
    );
    if !value.is_finite() {
        return Err("Complete P.1812 backend returned an unavailable prediction".into());
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn settings() -> P1812Settings {
        P1812Settings {
            delta_n_n_per_km: Some(45.0),
            sea_level_refractivity_n: Some(326.0),
            radio_climatic_zone: Some(RadioClimaticZone::Inland),
            ..Default::default()
        }
    }

    #[test]
    fn bridge_matches_itu_approved_mixed_zone_clutter_polarization_and_time_cases() {
        let directory = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join("tests/fixtures/p1812_complete");
        let mut cases = 0;
        let mut max_error = 0.0_f64;
        let mut mechanisms_verified = 0;
        for entry in std::fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(|v| v.to_str()) != Some("csv") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            let lines: Vec<&str> = text.lines().collect();
            let number = |line: usize| {
                lines[line]
                    .split(',')
                    .nth(1)
                    .unwrap()
                    .parse::<f64>()
                    .unwrap()
            };
            let endpoints = [(number(1), number(2)), (number(3), number(4))];
            let mut setting = settings();
            setting.delta_n_n_per_km = Some(number(21));
            setting.sea_level_refractivity_n = Some(number(22));
            let count = number(37) as usize;
            let mut distances = Vec::new();
            let mut ground = Vec::new();
            let mut clutter = Vec::new();
            let mut zones = Vec::new();
            for line in &lines[38..38 + count] {
                let values: Vec<&str> = line.split(',').collect();
                distances.push(values[0].parse().unwrap());
                ground.push(values[1].parse().unwrap());
                clutter.push(values[3].parse().unwrap());
                zones.push(values[4].parse().unwrap());
            }
            let start = lines
                .iter()
                .position(|line| line.starts_with("{Begin of Measurements}"))
                .unwrap()
                + 1;
            for line in &lines[start..] {
                if line.starts_with("{End of Measurements}") {
                    break;
                }
                let values: Vec<&str> = line.split(',').collect();
                let value = |i: usize| values[i].parse::<f64>().unwrap();
                setting.time_percent = value(14);
                setting.polarization = if value(4) == 2.0 {
                    ItmPolarization::Vertical
                } else {
                    ItmPolarization::Horizontal
                };
                let result = calculate(
                    PathInputs {
                        frequency_mhz: value(0),
                        endpoints,
                        tx_height_agl_m: value(1),
                        rx_height_agl_m: value(3),
                        distances_km: &distances,
                        bare_earth_m: &ground,
                        clutter_m: &clutter,
                        radio_zones: Some(&zones),
                    },
                    &setting,
                )
                .unwrap();
                if path.file_name().and_then(|v| v.to_str()) == Some("b2iseac.csv")
                    && setting.time_percent == 1.0
                {
                    let actual = ffi::mechanisms(
                        &ffi::Inputs {
                            frequency_ghz: value(0) / 1000.0,
                            time_percent: 1.0,
                            location_percent: 50.0,
                            tx_lat: endpoints[0].0,
                            tx_lon: endpoints[0].1,
                            rx_lat: endpoints[1].0,
                            rx_lon: endpoints[1].1,
                            tx_height_agl_m: value(1),
                            rx_height_agl_m: value(3),
                            vertical: false,
                            prediction_resolution_m: 100.0,
                            coast_tx_km: 500.0,
                            coast_rx_km: 500.0,
                            delta_n: setting.delta_n_n_per_km.unwrap(),
                            n0: setting.sea_level_refractivity_n.unwrap(),
                        },
                        &distances,
                        &ground,
                        &clutter,
                        &zones,
                    );
                    let reference: std::collections::HashMap<_, _> = include_str!(
                        "../../../../tests/fixtures/p1812_complete/itu-mechanisms-b2iseac-1.txt"
                    )
                    .lines()
                    .filter_map(|line| {
                        let fields: Vec<_> = line.split(',').collect();
                        Some((fields.first()?.trim(), fields.get(3)?.parse::<f64>().ok()?))
                    })
                    .collect();
                    for (name, calculated) in [
                        ("b0 (%)", actual.beta0),
                        ("w", actual.water_fraction),
                        ("Lbfs", actual.free_space_db),
                        ("Lb0p", actual.los_db),
                        ("Ldp (dB)", actual.diffraction_loss_db),
                        ("Lbd50 (dB)", actual.diffraction_median_loss_db),
                        ("Lbd (dB)", actual.diffraction_db),
                        ("Lbs (dB)", actual.troposcatter_db),
                        ("Lba (dB)", actual.ducting_db),
                        ("Lbc (dB)", actual.combined_db),
                    ] {
                        assert!(
                            (calculated - reference[name]).abs() < 1e-6,
                            "Independent ITU mechanism {name}: {calculated} vs {}",
                            reference[name]
                        );
                        mechanisms_verified += 1;
                    }
                }
                let error = (result - value(17)).abs();
                max_error = max_error.max(error);
                assert!(
                    error < 1e-6,
                    "{}: time {} error {error}",
                    path.display(),
                    setting.time_percent
                );
                cases += 1;
            }
        }
        assert_eq!(cases, 63);
        assert_eq!(mechanisms_verified, 10);
        eprintln!(
            "Complete P.1812 verified ten independent ITU mechanism values: beta0, water fraction, free space, LoS, statistical/median diffraction, corrected troposcatter, ducting and combination"
        );
        eprintln!("Complete P.1812 independent cases={cases}, maximum error={max_error:.12} dB");
    }

    #[test]
    fn rejects_missing_environment_and_invalid_profile_without_fallback() {
        assert!(P1812Settings::default().validate().is_err());
        let mut setting = settings();
        setting.time_percent = 51.0;
        assert!(setting.validate().is_err());
        setting = settings();
        setting.location_percent = 0.0;
        assert!(setting.validate().is_err());
        let ground = [0.0; 3];
        let clutter = [0.0; 3];
        let distances = [0.0, 0.5, 1.0];
        let input = |distances_km, clutter_m| PathInputs {
            frequency_mhz: 900.0,
            endpoints: [(40.0, -100.0), (40.01, -100.0)],
            tx_height_agl_m: 10.0,
            rx_height_agl_m: 10.0,
            distances_km,
            bare_earth_m: &ground,
            clutter_m,
            radio_zones: None,
        };
        assert!(
            calculate(input(&distances, &clutter), &settings())
                .unwrap()
                .is_finite()
        );
        assert!(calculate(input(&[0.0, 0.0, 1.0], &clutter), &settings()).is_err());
        assert!(calculate(input(&distances, &[0.0, f64::NAN, 0.0]), &settings()).is_err());
        assert!(calculate(input(&distances, &[]), &settings()).is_err());
    }

    #[test]
    fn genuine_time_location_and_clutter_inputs_change_predictions() {
        let mut settings = settings();
        let ground = [0.0, 100.0, 0.0, 100.0, 0.0];
        let distances = [0.0, 10.0, 20.0, 30.0, 40.0];
        let clutter = [0.0, 10.0, 15.0, 10.0, 10.0];
        let input = || PathInputs {
            frequency_mhz: 900.0,
            endpoints: [(40.0, -100.0), (40.36, -100.0)],
            tx_height_agl_m: 20.0,
            rx_height_agl_m: 2.0,
            distances_km: &distances,
            bare_earth_m: &ground,
            clutter_m: &clutter,
            radio_zones: None,
        };
        let median = calculate(input(), &settings).unwrap();
        settings.time_percent = 1.0;
        let time = calculate(input(), &settings).unwrap();
        assert!((time - median).abs() > 0.1);
        settings.time_percent = 50.0;
        settings.location_percent = 90.0;
        assert!((calculate(input(), &settings).unwrap() - median).abs() > 0.1);
    }
}
