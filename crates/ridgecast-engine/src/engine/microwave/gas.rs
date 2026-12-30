//! ITU-R P.676-13 Annex 1, equations 1–9, for homogeneous terrestrial paths.
use super::{
    Weather,
    spectrum::{OXYGEN, WATER},
};

/// Specific attenuation in dB/km. Pressure is dry air pressure in hPa.
/// Convert water vapour density from g/m³ to partial pressure in hPa.
pub(super) fn specific(f: f64, weather: Weather) -> f64 {
    let t = weather.temperature_c + 273.15;
    let theta = 300. / t;
    let p = weather.dry_hpa;
    let e = weather.vapour_g_m3 * t / 216.7;
    let line = |center: f64, width: f64, delta: f64| {
        let wing = |x: f64| (width - delta * x) / (x * x + width * width);
        f / center * (wing(center - f) + wing(center + f))
    };
    // Debye spectrum plus pressure-induced nitrogen absorption.
    let pressure = (p + e) * theta.powf(0.8);
    let d = 5.6e-4 * pressure;
    let mut dry = f
        * p
        * theta.powi(2)
        * (6.14e-5 / (d * (1. + (f / d).powi(2)))
            + 1.4e-12 * p * theta.powf(1.5) / (1. + 1.9e-5 * f.powf(1.5)));
    for &[center, a, b, c, j, k, l] in &OXYGEN {
        let strength = a * 1e-7 * p * theta.powi(3) * (b * (1. - theta)).exp();
        let width = c * 1e-4 * (p * theta.powf(0.8 - j) + 1.1 * e * theta);
        let delta = (k + l * theta) * 1e-4 * pressure;
        dry += strength * line(center, width.hypot(0.0015), delta);
    }
    let mut wet = 0.;
    for &[center, a, b, c, j, k, l] in &WATER {
        let strength = a * 0.1 * e * theta.powf(3.5) * (b * (1. - theta)).exp();
        let w = c * 1e-4 * (p * theta.powf(j) + k * e * theta.powf(l));
        let width = 0.535 * w + (0.217 * w * w + 2.1316e-12 * center * center / theta).sqrt();
        wet += strength * line(center, width, 0.);
    }
    0.182 * f * (dry + wet)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reproduces_itu_validation_workbook_points() {
        // ITU-Rpy P.676-12 validation, gamma_exact. The line data used at
        // these frequencies also apply in revision 13.
        for (f, expected) in [
            (12., 0.018234),
            (20., 0.108931),
            (60., 14.778317),
            (90., 0.380843),
            (130., 0.793354),
        ] {
            let gas = specific(f, Weather::default());
            assert!((gas - expected).abs() < 5.1e-7, "{f}: {gas}");
        }
    }
}
