//! Optional RF responses. Measured cuts describe a separable approximation to 3D gain.
mod formats;
pub use formats::{PatternFormat, import_pattern, parse_pattern};
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};

pub const MAX_PATTERN_BYTES: usize = 1_048_576;
pub const MAX_CUT_SAMPLES: usize = 4096;

/// Analytic vertical-plane taper: a parabola in dB (3 dB down at half the beamwidth)
/// capped at `maximum_attenuation_db`. Deserialization re-runs `new`'s validation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "VerticalResponseData")]
pub struct VerticalAntennaResponse {
    /// Full half-power width in degrees.
    pub beamwidth_deg: f64,
    pub maximum_attenuation_db: f64,
}

#[derive(Deserialize)]
struct VerticalResponseData {
    beamwidth_deg: f64,
    maximum_attenuation_db: f64,
}

impl TryFrom<VerticalResponseData> for VerticalAntennaResponse {
    type Error = String;
    fn try_from(value: VerticalResponseData) -> Result<Self, Self::Error> {
        Self::new(value.beamwidth_deg, value.maximum_attenuation_db)
    }
}

impl VerticalAntennaResponse {
    pub fn new(beamwidth_deg: f64, maximum_attenuation_db: f64) -> Result<Self, String> {
        if !beamwidth_deg.is_finite() || beamwidth_deg <= 0.0 || beamwidth_deg > 180.0 {
            return Err("Vertical full half-power width must lie in (0,180] degrees".into());
        }
        if !maximum_attenuation_db.is_finite() || maximum_attenuation_db < 3.0 {
            return Err("Vertical maximum attenuation must be finite and at least 3 dB".into());
        }
        Ok(Self {
            beamwidth_deg,
            maximum_attenuation_db,
        })
    }

    /// Gain relative to boresight in dB (zero or negative) at `offset_deg` degrees off
    /// the beam axis. NaN for a non-finite offset or an invalid (hand-built) response.
    pub fn offset_db(&self, offset_deg: f64) -> f64 {
        if Self::new(self.beamwidth_deg, self.maximum_attenuation_db).is_err()
            || !offset_deg.is_finite()
        {
            return f64::NAN;
        }
        -(12.0 * (offset_deg / self.beamwidth_deg).powi(2)).min(self.maximum_attenuation_db)
    }
}

/// One point of a pattern cut: angle off boresight and gain relative to the cut's peak.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternSample {
    /// Azimuth cuts use 0..360 clockwise; elevation cuts use -180..180, positive up.
    pub angle_deg: f64,
    pub relative_gain_db: f64,
}

/// Imported horizontal (and optional elevation) pattern cuts, each normalized to a
/// 0 dB peak. Deserialization validates, so a hand-edited file cannot yield a bad pattern.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(try_from = "PatternData")]
pub struct MeasuredAntennaPattern {
    pub name: String,
    pub azimuth: Vec<PatternSample>,
    pub elevation: Vec<PatternSample>,
}

#[derive(Deserialize)]
struct PatternData {
    name: String,
    azimuth: Vec<PatternSample>,
    #[serde(default)]
    elevation: Vec<PatternSample>,
}

impl TryFrom<PatternData> for MeasuredAntennaPattern {
    type Error = String;
    fn try_from(value: PatternData) -> Result<Self, String> {
        let result = Self {
            name: value.name,
            azimuth: value.azimuth,
            elevation: value.elevation,
        };
        result.validate()?;
        Ok(result)
    }
}

/// `periodic` selects azimuth rules (3+ samples in 0..360) over elevation rules (2+
/// samples in -180..180). Both need strictly increasing angles and a 0 dB peak.
fn validate_cut(samples: &[PatternSample], periodic: bool) -> Result<(), String> {
    if samples.len() > MAX_CUT_SAMPLES || samples.len() < if periodic { 3 } else { 2 } {
        return Err(format!(
            "A {} cut needs {}..{MAX_CUT_SAMPLES} samples",
            if periodic { "azimuth" } else { "elevation" },
            if periodic { 3 } else { 2 }
        ));
    }
    let mut previous = f64::NEG_INFINITY;
    let mut peak = f64::NEG_INFINITY;
    for sample in samples {
        if !sample.angle_deg.is_finite()
            || !sample.relative_gain_db.is_finite()
            || sample.angle_deg <= previous
            || if periodic {
                !(0.0..360.0).contains(&sample.angle_deg)
            } else {
                !(-180.0..=180.0).contains(&sample.angle_deg)
            }
            || !(-300.0..=0.0).contains(&sample.relative_gain_db)
        {
            return Err("Pattern requires finite, sorted, unique angles and normalized relative gains in -300..0 dB".into());
        }
        previous = sample.angle_deg;
        peak = peak.max(sample.relative_gain_db);
    }
    if peak.abs() > 1e-9 {
        return Err("Each stored cut must have a 0 dB peak".into());
    }
    Ok(())
}

impl MeasuredAntennaPattern {
    pub fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.len() > 256 {
            return Err("Pattern name must contain 1..256 bytes".into());
        }
        validate_cut(&self.azimuth, true)?;
        if !self.elevation.is_empty() {
            validate_cut(&self.elevation, false)?;
        }
        Ok(())
    }

    /// Gain in dB relative to the peak at an azimuth offset from boresight (any angle;
    /// wrapped into 0..360).
    pub fn azimuth_offset_db(&self, offset_deg: f64) -> f64 {
        interpolate(&self.azimuth, offset_deg.rem_euclid(360.0), true)
    }

    /// Elevation-cut gain in dB, or `None` when no elevation cut was supplied (callers
    /// then fall back to the analytic vertical response).
    pub fn elevation_offset_db(&self, offset_deg: f64) -> Option<f64> {
        (!self.elevation.is_empty()).then(|| interpolate(&self.elevation, offset_deg, false))
    }
}

/// Most azimuth files sample a complete turn at constant spacing. Guess
/// the interval from the angle, then verify both knots. An irregular cut,
/// a shifted origin or floating-point rounding at a knot can miss the
/// interval, in which case the sorted search remains authoritative.
fn upper_knot(samples: &[PatternSample], angle: f64, periodic: bool) -> usize {
    if periodic && samples.len() >= 32 {
        let lo = (angle * (samples.len() as f64 / 360.0)) as usize;
        if lo < samples.len() - 1
            && samples[lo].angle_deg <= angle
            && angle < samples[lo + 1].angle_deg
        {
            return lo + 1;
        }
    }
    samples.partition_point(|sample| sample.angle_deg <= angle)
}

/// Piecewise linear interpolation in dB. Azimuth joins across north;
/// elevation holds the nearest endpoint outside the supplied angular span.
fn interpolate(samples: &[PatternSample], angle: f64, periodic: bool) -> f64 {
    if !angle.is_finite() || samples.len() < 2 {
        return f64::NAN;
    }
    let index = upper_knot(samples, angle, periodic);
    let (left_angle, right_angle, left_gain, right_gain) = if index == 0 || index == samples.len() {
        if !periodic {
            return if index == 0 {
                samples[0].relative_gain_db
            } else {
                samples[samples.len() - 1].relative_gain_db
            };
        }
        let first = &samples[0];
        let last = &samples[samples.len() - 1];
        let shift = if index == 0 { -360.0 } else { 0.0 };
        (
            last.angle_deg + shift,
            first.angle_deg + shift + 360.0,
            last.relative_gain_db,
            first.relative_gain_db,
        )
    } else {
        let left = &samples[index - 1];
        let right = &samples[index];
        (
            left.angle_deg,
            right.angle_deg,
            left.relative_gain_db,
            right.relative_gain_db,
        )
    };
    left_gain + (right_gain - left_gain) * (angle - left_angle) / (right_angle - left_angle)
}

/// Worker-only bounded CSV import: cut,angle_deg,relative_gain_db.
pub fn import_pattern_csv(
    path: &std::path::Path,
    cancel: &AtomicBool,
) -> Result<MeasuredAntennaPattern, String> {
    formats::read(path, PatternFormat::Csv, cancel)
}

/// Parses CSV bytes into a validated pattern. Raw gains are re-referenced so each cut
/// peaks at 0 dB; azimuths in -180..0 are wrapped to 0..360. The `cancel` flag is
/// polled once per row.
pub fn parse_pattern_csv(
    bytes: &[u8],
    name: &str,
    cancel: &AtomicBool,
) -> Result<MeasuredAntennaPattern, String> {
    if bytes.len() > MAX_PATTERN_BYTES {
        return Err("Antenna CSV exceeds 1 MiB".into());
    }
    let mut reader = csv::ReaderBuilder::new()
        .trim(csv::Trim::All)
        .from_reader(bytes);
    let headers = reader.headers().map_err(|error| error.to_string())?;
    if headers.iter().collect::<Vec<_>>() != ["cut", "angle_deg", "relative_gain_db"] {
        return Err("CSV header must be cut,angle_deg,relative_gain_db".into());
    }
    let mut pattern = MeasuredAntennaPattern {
        name: name.to_owned(),
        azimuth: Vec::new(),
        elevation: Vec::new(),
    };
    for record in reader.records() {
        if cancel.load(Ordering::Relaxed) {
            return Err("Antenna import cancelled".into());
        }
        let record = record.map_err(|error| error.to_string())?;
        let angle_deg: f64 = record
            .get(1)
            .ok_or("Missing angle")?
            .parse()
            .map_err(|_| "Invalid angle")?;
        let gain: f64 = record
            .get(2)
            .ok_or("Missing gain")?
            .parse()
            .map_err(|_| "Invalid gain")?;
        if !angle_deg.is_finite() || !gain.is_finite() || !(-300.0..=100.0).contains(&gain) {
            return Err("CSV angles/gains must be finite; raw gains in -300..100 dB".into());
        }
        let (samples, normalized_angle) = match record.get(0) {
            Some("azimuth") if (-180.0..=360.0).contains(&angle_deg) => {
                (&mut pattern.azimuth, angle_deg.rem_euclid(360.0))
            }
            Some("elevation") if (-180.0..=180.0).contains(&angle_deg) => {
                (&mut pattern.elevation, angle_deg)
            }
            _ => {
                return Err(
                    "cut must be azimuth (-180..360 degrees) or elevation (-180..180 degrees)"
                        .into(),
                );
            }
        };
        if samples.len() == MAX_CUT_SAMPLES {
            return Err("Too many samples in cut".into());
        }
        samples.push(PatternSample {
            angle_deg: normalized_angle,
            relative_gain_db: gain,
        });
    }
    normalize(pattern)
}

fn normalize(mut pattern: MeasuredAntennaPattern) -> Result<MeasuredAntennaPattern, String> {
    for samples in [&mut pattern.azimuth, &mut pattern.elevation] {
        samples.sort_by(|left, right| left.angle_deg.total_cmp(&right.angle_deg));
        let peak = samples
            .iter()
            .map(|sample| sample.relative_gain_db)
            .fold(f64::NEG_INFINITY, f64::max);
        for sample in samples {
            sample.relative_gain_db -= peak;
        }
    }
    pattern.validate()?;
    Ok(pattern)
}

/// Endpoint geometric ray elevation, positive above the local horizon. Bare
/// earth plus terminal AGL is used; no display wedge or terrain horizon fit.
/// Altitudes and distance are in metres; NaN for non-finite or negative input. The
/// distance is floored at 1 mm so coincident endpoints give +/-90 degrees, not NaN.
pub fn ray_elevation_deg(
    near_altitude_m: f64,
    far_altitude_m: f64,
    horizontal_distance_m: f64,
) -> f64 {
    if !near_altitude_m.is_finite()
        || !far_altitude_m.is_finite()
        || !horizontal_distance_m.is_finite()
        || horizontal_distance_m < 0.0
    {
        return f64::NAN;
    }
    (far_altitude_m - near_altitude_m)
        .atan2(horizontal_distance_m.max(0.001))
        .to_degrees()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CSV: &[u8] = b"cut,angle_deg,relative_gain_db\nazimuth,0,2\nazimuth,90,-4\nazimuth,180,-28\nazimuth,270,-4\nelevation,-10,-10\nelevation,0,2\nelevation,10,-10\n";

    #[test]
    fn fast_azimuth_brackets_match_binary_search_at_knots_and_across_gaps() {
        for count in [2, 31, 32, 360, 3600] {
            for irregular in [false, true] {
                let samples: Vec<_> = (0..count)
                    .map(|i| {
                        let portion = f64::from(i) / f64::from(count);
                        PatternSample {
                            angle_deg: if irregular {
                                0.1 + portion * portion * 359.8
                            } else {
                                portion * 360.0
                            },
                            relative_gain_db: -portion,
                        }
                    })
                    .collect();
                for angle in samples
                    .iter()
                    .flat_map(|k| [k.angle_deg.next_down(), k.angle_deg, k.angle_deg.next_up()])
                    .chain([0., 359.999, 360.])
                {
                    assert_eq!(
                        upper_knot(&samples, angle, true),
                        samples.partition_point(|k| k.angle_deg <= angle)
                    );
                }
            }
        }
    }

    #[test]
    fn planning_bench_measured_patterns() {
        let pattern = MeasuredAntennaPattern {
            name: "test".into(),
            azimuth: (0..3600)
                .map(|i| PatternSample {
                    angle_deg: f64::from(i) / 10.,
                    relative_gain_db: -f64::from(i % 90),
                })
                .collect(),
            elevation: vec![],
        };
        pattern.validate().unwrap();
        let sum = crate::performance::planning_probe("pattern_100k", 1, || {
            (0..100_000)
                .map(|i| pattern.azimuth_offset_db(f64::from(i) * 0.12345 - 360.))
                .sum::<f64>()
        });
        assert!((-4_600_000. ..-4_300_000.).contains(&sum));
    }

    #[test]
    fn parabolic_response_has_half_power_cap_and_tilt_sign() {
        let response = VerticalAntennaResponse::new(10.0, 20.0).unwrap();
        assert_eq!(response.offset_db(0.0), 0.0);
        assert_eq!(response.offset_db(5.0), -3.0);
        assert_eq!(response.offset_db(90.0), -20.0);
        let mut node = crate::graph::models::NodeProfile::default().resolve(None);
        node.antenna_vertical_response = Some(response);
        node.antenna_elevation_deg = -5.0;
        assert_eq!(node.pattern_offset_for_ray_db(0.0, -5.0), 0.0);
        assert_eq!(node.pattern_offset_for_ray_db(0.0, 0.0), -3.0);
        assert!((ray_elevation_deg(0.0, 100.0, 100.0) - 45.0).abs() < 1e-12);
        assert_eq!(ray_elevation_deg(100.0, 0.0, 100.0), -45.0);
    }

    #[test]
    fn measured_csv_normalizes_wraps_and_interpolates_independent_fixture() {
        let pattern = parse_pattern_csv(CSV, "fixture", &AtomicBool::new(false)).unwrap();
        assert_eq!(pattern.azimuth_offset_db(0.0), 0.0);
        assert_eq!(pattern.azimuth_offset_db(180.0), -30.0);
        assert_eq!(pattern.azimuth_offset_db(315.0), -3.0);
        assert_eq!(pattern.azimuth_offset_db(-45.0), -3.0);
        assert_eq!(pattern.elevation_offset_db(5.0), Some(-6.0));
        let restored: MeasuredAntennaPattern =
            serde_json::from_slice(&serde_json::to_vec(&pattern).unwrap()).unwrap();
        assert_eq!(pattern, restored);
    }

    #[test]
    fn measured_elevation_replaces_analytic_taper_and_horizontal_cut_replaces_cosine() {
        let mut node = crate::graph::models::NodeProfile::default().resolve(None);
        node.antenna_pattern = Some(
            parse_pattern_csv(CSV, "fixture", &AtomicBool::new(false))
                .unwrap()
                .into(),
        );
        node.antenna_vertical_response = Some(VerticalAntennaResponse::new(10.0, 30.0).unwrap());
        node.antenna_elevation_deg = 5.0;
        assert_eq!(node.pattern_offset_for_ray_db(180.0, 10.0), -36.0);
        assert_eq!(node.pattern_offset_for_ray_db(0.0, 5.0), 0.0);
    }

    #[test]
    fn malformed_oversized_and_cancelled_patterns_are_refused() {
        let cancel = AtomicBool::new(false);
        for csv in [
            b"cut,angle_deg,relative_gain_db\nazimuth,0,0\nazimuth,360,0\nazimuth,180,-3\n"
                .as_slice(),
            b"cut,angle_deg,relative_gain_db\nazimuth,NaN,0\n",
            b"cut,angle_deg,relative_gain_db\nazimuth,0,inf\n",
            b"angle_deg,relative_gain_db\n0,0\n",
        ] {
            assert!(parse_pattern_csv(csv, "bad", &cancel).is_err());
        }
        assert!(parse_pattern_csv(&vec![b' '; MAX_PATTERN_BYTES + 1], "bad", &cancel).is_err());
        cancel.store(true, Ordering::Relaxed);
        assert!(parse_pattern_csv(CSV, "cancelled", &cancel).is_err());
        assert!(VerticalAntennaResponse::new(0.0, 20.0).is_err());
        assert!(VerticalAntennaResponse::new(10.0, 2.9).is_err());
    }
}
