//! Pinned ITU P.372 software 14.3 atmospheric component, restricted to 20–30 MHz.
//! Coefficients and arithmetic come from ITU-R-HF revision 82017594a1c6cacfaa7e86954c4ae7b3a5825a3d.
//! This is atmospheric radio noise only; it does not model ionospheric propagation.

use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

pub const REVISION: &str = "itu-p372-software-14.3-82017594-atmospheric-v1";
pub const COEFFICIENT_SHA256: &str =
    "2506c1abd5b49e0ef08ca19917479d72956007f790285f9fb1384878dca8d665";
const COEFFICIENTS: &[u8] =
    include_bytes!("../../../../assets/radio_noise/itu-p372-14.3-atmospheric.bin");
/// `f64` values per month in the bundled table, in the reference software's layout
/// (longitude and latitude harmonics, then the Fam and decile polynomial coefficients).
const MONTH_VALUES: usize = 3264;

/// Opt-in selection of the atmospheric term: which month and UTC hour to evaluate. The revision
/// and hash pin the coefficient set so saved results stay reproducible; `validate` rejects any
/// other value.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AtmosphericNoiseSettings {
    pub revision: String,
    pub coefficient_sha256: String,
    pub prepared: bool,
    pub month: u8,
    pub utc_hour: u8,
}

impl AtmosphericNoiseSettings {
    /// Explicit preparation selects the bundled, verified coefficient set. No network I/O occurs.
    pub fn prepared(month: u8, utc_hour: u8) -> Self {
        Self {
            revision: REVISION.into(),
            coefficient_sha256: COEFFICIENT_SHA256.into(),
            prepared: true,
            month,
            utc_hour,
        }
    }

    /// `Err` carries a user-facing message when the settings do not name the bundled
    /// coefficient revision or the month/hour are out of range.
    pub fn validate(&self) -> Result<(), String> {
        if !self.prepared
            || self.revision != REVISION
            || self.coefficient_sha256 != COEFFICIENT_SHA256
        {
            return Err("Atmospheric noise requires explicit preparation of the bundled P.372 14.3 coefficient revision".into());
        }
        if !(1..=12).contains(&self.month) || self.utc_hour > 23 {
            return Err("Atmospheric noise month must be 1..12 and UTC hour 0..23".into());
        }
        Ok(())
    }
}

/// A P.372 atmospheric noise estimate for one place, time, and frequency. All levels are in dB
/// above kT0B (external noise factor, Fam), before the receiver's own noise figure.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AtmosphericEstimate {
    pub revision: String,
    pub coefficient_sha256: String,
    pub month: u8,
    pub utc_hour: u8,
    pub latitude_deg: f64,
    pub longitude_deg: f64,
    pub frequency_mhz: f64,
    /// Median external noise factor above kT0B, before receiver noise figure.
    pub median_fam_db: f64,
    /// Source software clamps decile curves to 20 MHz above that frequency.
    pub upper_decile_db: f64,
    pub lower_decile_db: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "status", rename_all = "snake_case")]
/// Outcome of asking for the atmospheric term: an estimate with its absolute level, or the
/// reason it could not be produced (which keeps the floor from being called complete).
pub enum AtmosphericStatus {
    Available {
        estimate: AtmosphericEstimate,
        noise_dbm: f64,
    },
    Unavailable {
        reason: String,
    },
}

/// The month tables, checksum-verified and decoded on first use. A failure is cached, so a
/// corrupt bundle reports the same error every time instead of retrying.
fn coefficients() -> Result<&'static [f64], String> {
    static DATA: OnceLock<Result<Vec<f64>, String>> = OnceLock::new();
    DATA.get_or_init(|| {
        use sha2::{Digest, Sha256};
        if COEFFICIENTS.len() != 12 * MONTH_VALUES * 8
            || format!("{:x}", Sha256::digest(COEFFICIENTS)) != COEFFICIENT_SHA256
        {
            return Err("Bundled atmospheric coefficient size or SHA-256 is invalid".into());
        }
        let data: Vec<f64> = COEFFICIENTS
            .as_chunks::<8>()
            .0
            .iter()
            .map(|&chunk| f64::from_le_bytes(chunk))
            .collect();
        if data.iter().any(|v| !v.is_finite()) {
            return Err("Atmospheric coefficient set contains non-finite data".into());
        }
        Ok(data)
    })
    .as_deref()
    .map_err(Clone::clone)
}

// Retain the official C software's historical angle constants for reference parity.
const DEG_TO_RAD: f64 = 0.0174532925;
const SOURCE_PI: f64 = std::f64::consts::PI;

/// Evaluates the reference tables for one 4-hour local-time block at a point. Returns
/// `[median Fam, upper decile, lower decile]` in dB. `lat` and `lon` are radians; `frequency`
/// is MHz. Index arithmetic mirrors the reference C software's table layout.
fn block_values(data: &[f64], block: usize, lat: f64, lon: f64, frequency: f64) -> [f64; 3] {
    let q = if lon < 0.0 {
        (lon + 2.0 * SOURCE_PI) / 2.0
    } else {
        lon / 2.0
    };
    // Longitude terms are identical across the 29 coefficient rows.
    let longitude_terms: [f64; 15] = std::array::from_fn(|k| ((k + 1) as f64 * q).sin());
    let mut zz = [0.0; 29];
    for (j, value) in zz.iter_mut().enumerate() {
        let mut sum = 0.0;
        for (k, term) in longitude_terms.iter().enumerate() {
            sum += term * data[(block * 16 + k) * 29 + j];
        }
        *value = sum + data[(block * 16 + 15) * 29 + j];
    }
    let q = lat + SOURCE_PI / 2.0;
    let mut base = 0.0;
    for (j, value) in zz.iter().enumerate() {
        base += ((j + 1) as f64 * q).sin() * value;
    }
    base += data[2784 + block * 2] + data[2784 + block * 2 + 1] * q;
    let hemisphere = block + if lat < 0.0 { 6 } else { 0 };
    let fam = &data[3096 + hemisphere * 14..3096 + hemisphere * 14 + 14];
    let mut cz = 0.0;
    let mut median = 0.0;
    for (k, u) in [-0.75, (8.0 * 2.0_f64.powf(frequency.log10()) - 11.0) / 4.0]
        .into_iter()
        .enumerate()
    {
        let mut pz = u * fam[0] + fam[1];
        let mut px = u * fam[7] + fam[8];
        for j in 2..7 {
            pz = u * pz + fam[j];
            px = u * px + fam[j + 7];
        }
        if k == 0 {
            cz = base * (2.0 - pz) - px;
        }
        median = cz * pz + px;
    }
    let mut result = [median, 0.0, 0.0];
    let x = frequency.min(20.0).log10();
    for j in 0..2 {
        let coeff = &data[2796 + (j * 12 + hemisphere) * 5..2796 + (j * 12 + hemisphere) * 5 + 5];
        let mut y = coeff[0];
        for value in &coeff[1..] {
            y = y * x + value;
        }
        result[j + 1] = y;
    }
    result
}

/// Atmospheric noise at `coordinate` (lat, lon in degrees) for the month and UTC hour in
/// `settings`. Local time is approximated from longitude (15 degrees per hour) and the result
/// is interpolated in power between the current 4-hour block and the next. `Err` carries a
/// user-facing reason for invalid settings, a frequency outside 20-30 MHz, or a bad coordinate.
pub fn evaluate(
    settings: &AtmosphericNoiseSettings,
    coordinate: (f64, f64),
    frequency_mhz: f64,
) -> Result<AtmosphericEstimate, String> {
    settings.validate()?;
    if !(20.0..=30.0).contains(&frequency_mhz) {
        return Err("Atmospheric noise is supported only at 20..30 MHz".into());
    }
    let (lat, lon) = coordinate;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return Err("Atmospheric noise requires a finite receiver latitude and longitude".into());
    }
    let start = (usize::from(settings.month) - 1) * MONTH_VALUES;
    let data = &coefficients()?[start..start + MONTH_VALUES];
    let rlon = lon * DEG_TO_RAD;
    let local_hour =
        (i32::from(settings.utc_hour) + (rlon / (15.0 * DEG_TO_RAD)) as i32).rem_euclid(24);
    let block = local_hour as usize / 4;
    let now = block_values(data, block, lat * DEG_TO_RAD, rlon, frequency_mhz);
    let next = block_values(data, (block + 1) % 6, lat * DEG_TO_RAD, rlon, frequency_mhz);
    let fraction = f64::from(local_hour % 4) / 4.0;
    let interpolated = std::array::from_fn::<_, 3, _>(|i| {
        let power = 10.0_f64.powf(now[i] / 10.0);
        10.0 * (power + (10.0_f64.powf(next[i] / 10.0) - power) * fraction).log10()
    });
    Ok(AtmosphericEstimate {
        revision: REVISION.into(),
        coefficient_sha256: COEFFICIENT_SHA256.into(),
        month: settings.month,
        utc_hour: settings.utc_hour,
        latitude_deg: lat,
        longitude_deg: lon,
        frequency_mhz,
        median_fam_db: interpolated[0],
        upper_decile_db: interpolated[1],
        lower_decile_db: interpolated[2],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Frozen arithmetic from the pre-optimization implementation.
    fn reference_block_values(
        data: &[f64],
        block: usize,
        lat: f64,
        lon: f64,
        frequency: f64,
    ) -> [f64; 3] {
        let q = if lon < 0.0 {
            (lon + 2.0 * SOURCE_PI) / 2.0
        } else {
            lon / 2.0
        };
        let mut zz = [0.0; 29];
        for (j, value) in zz.iter_mut().enumerate() {
            let mut sum = 0.0;
            for k in 0..15 {
                sum += ((k + 1) as f64 * q).sin() * data[(block * 16 + k) * 29 + j];
            }
            *value = sum + data[(block * 16 + 15) * 29 + j];
        }
        let q = lat + SOURCE_PI / 2.0;
        let mut base = 0.0;
        for (j, value) in zz.iter().enumerate() {
            base += ((j + 1) as f64 * q).sin() * value;
        }
        base += data[2784 + block * 2] + data[2784 + block * 2 + 1] * q;
        let hemisphere = block + if lat < 0.0 { 6 } else { 0 };
        let fam = &data[3096 + hemisphere * 14..3096 + hemisphere * 14 + 14];
        let mut cz = 0.0;
        let mut median = 0.0;
        for (k, u) in [-0.75, (8.0 * 2.0_f64.powf(frequency.log10()) - 11.0) / 4.0]
            .into_iter()
            .enumerate()
        {
            let mut pz = u * fam[0] + fam[1];
            let mut px = u * fam[7] + fam[8];
            for j in 2..7 {
                pz = u * pz + fam[j];
                px = u * px + fam[j + 7];
            }
            if k == 0 {
                cz = base * (2.0 - pz) - px;
            }
            median = cz * pz + px;
        }
        let mut result = [median, 0.0, 0.0];
        let x = frequency.min(20.0).log10();
        for j in 0..2 {
            let coeff =
                &data[2796 + (j * 12 + hemisphere) * 5..2796 + (j * 12 + hemisphere) * 5 + 5];
            let mut y = coeff[0];
            for value in &coeff[1..] {
                y = y * x + value;
            }
            result[j + 1] = y;
        }
        result
    }
    #[test]
    fn hoisted_longitude_terms_preserve_every_result_bit() {
        let all = coefficients().unwrap();
        for month in 0..12 {
            let data = &all[month * MONTH_VALUES..(month + 1) * MONTH_VALUES];
            for block in 0..6 {
                for (lat, lon) in [
                    (-90.0, -180.0),
                    (-45.25, -122.7),
                    (0.0, 0.0),
                    (47.6, 179.9),
                    (90.0, 180.0),
                ] {
                    for frequency in [20.0, 25.0, 30.0] {
                        let actual = block_values(
                            data,
                            block,
                            lat * DEG_TO_RAD,
                            lon * DEG_TO_RAD,
                            frequency,
                        );
                        let expected = reference_block_values(
                            data,
                            block,
                            lat * DEG_TO_RAD,
                            lon * DEG_TO_RAD,
                            frequency,
                        );
                        assert_eq!(actual.map(f64::to_bits), expected.map(f64::to_bits));
                    }
                }
            }
        }
    }

    #[test]
    fn matches_independent_pinned_itu_c_seasons_locations_and_times() {
        for line in
            include_str!("../../../../tests/fixtures/atmospheric/itu-14.3-reference.csv").lines()
        {
            let values: Vec<f64> = line.split(',').map(|v| v.parse().unwrap()).collect();
            if values[4] < 20.0 {
                continue;
            }
            let result = evaluate(
                &AtmosphericNoiseSettings::prepared(values[0] as u8, values[1] as u8),
                (values[2], values[3]),
                values[4],
            )
            .unwrap();
            for (actual, expected) in [
                result.median_fam_db,
                result.upper_decile_db,
                result.lower_decile_db,
            ]
            .into_iter()
            .zip(&values[5..])
            {
                assert!(
                    (actual - expected).abs() < 1e-10,
                    "{line}: {actual} vs {expected}"
                );
            }
        }
    }
    #[test]
    fn requires_preparation_identity_geography_and_supported_range() {
        let mut settings = AtmosphericNoiseSettings::prepared(1, 0);
        for frequency in [19.99, 30.01, f64::NAN] {
            assert!(evaluate(&settings, (0.0, 0.0), frequency).is_err());
        }
        assert!(evaluate(&settings, (f64::NAN, 0.0), 25.0).is_err());
        settings.prepared = false;
        assert!(evaluate(&settings, (0.0, 0.0), 25.0).is_err());
        settings.prepared = true;
        settings.coefficient_sha256 = "wrong".into();
        assert!(evaluate(&settings, (0.0, 0.0), 25.0).is_err());
        for frequency in [20.0, 30.0] {
            assert!(
                evaluate(
                    &AtmosphericNoiseSettings::prepared(12, 23),
                    (-90.0, 180.0),
                    frequency
                )
                .is_ok()
            );
        }
    }
}
