//! P.1812-inspired terrain-profile diffraction application mode.
//!
//! This allocation-light kernel computes free-space basic loss plus one
//! dominant-edge diffraction loss over an effective Earth. It is intentionally
//! labelled as an approximation: it does not implement the complete
//! delta-Bullington, troposcatter, anomalous-propagation, or variability
//! procedures from Recommendation ITU-R P.1812.

use crate::engine::propagation::ProfileResult;

/// Median effective Earth radius: k = 4/3 times the 6371 km mean radius, rounded.
const EFFECTIVE_EARTH_RADIUS_M: f64 = 8_500_000.0;

/// Basic transmission loss in dB for a terrain profile sampled every `step_m` metres from
/// transmitter to receiver (elevations in metres ASL, antenna heights AGL).
///
/// Frequency is clamped to 30..6000 MHz and confidence drops to 0.5 outside it. A profile with
/// fewer than two points or a non-positive step returns 0 dB with zero confidence, which callers
/// must treat as "no prediction". `_time_percent` is accepted for API parity and ignored: this
/// mode has no time variability.
pub fn calculate_path_loss(
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
    _time_percent: f64,
) -> ProfileResult {
    if profile.len() < 2 || !step_m.is_finite() || step_m <= 0.0 {
        return ProfileResult {
            path_loss_db: 0.0,
            confidence: 0.0,
            method: crate::engine::propagation::PredictionMethod::ItuRP1812,
        };
    }

    let frequency = freq_mhz.clamp(30.0, 6_000.0);
    let distance_m = step_m * (profile.len() - 1) as f64;
    let distance_km = (distance_m / 1_000.0).max(0.001);
    // Basic transmission loss in free space according to Recommendation ITU-R P.525-2, for d in
    // km and f in MHz. 32.44 is the constant every other free-space calculation in the engine
    // uses (ITM, the GPU shaders, the link budget); the exact value is 32.4478, so the choice
    // only matters in that all of them agree.
    let free_space = 32.44 + 20.0 * frequency.log10() + 20.0 * distance_km.log10();
    let diffraction =
        terrain_diffraction_loss_db(frequency, tx_height_m, rx_height_m, step_m, profile);

    ProfileResult {
        path_loss_db: free_space + diffraction,
        confidence: if (30.0..=6_000.0).contains(&freq_mhz) {
            1.0
        } else {
            0.5
        },
        method: crate::engine::propagation::PredictionMethod::ItuRP1812,
    }
}

/// Calculates the terrain-diffraction approximation from a bare-earth profile.
///
/// Endpoint clutter is accepted to keep the application-wide dispatch API
/// compatible with ITM, but it must not change terminal elevations: production
/// profiles are already bare earth and the supplied heights are physical AGL.
pub fn calculate_path_loss_with_terminal_clutter(
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    profile: &[f64],
    _terminal_clutter_m: (f64, f64),
    time_percent: f64,
) -> ProfileResult {
    calculate_path_loss(
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        profile,
        time_percent,
    )
}

/// Bullington-style terrain diffraction using the dominant equivalent edge,
/// including the P.1812 median effective-Earth curvature.
fn terrain_diffraction_loss_db(
    freq_mhz: f64,
    tx_height_m: f64,
    rx_height_m: f64,
    step_m: f64,
    profile: &[f64],
) -> f64 {
    if profile.len() <= 2 {
        return 0.0;
    }
    let total_m = step_m * (profile.len() - 1) as f64;
    let tx_asl = profile[0] + tx_height_m.max(1.0);
    let rx_asl = profile[profile.len() - 1] + rx_height_m.max(1.0);
    let wavelength_m = 299.792_458 / freq_mhz.max(1.0);

    // Fresnel-Kirchhoff parameter v of the worst obstacle; heights below 1 m are raised to 1 m
    // so degenerate terminals do not produce a grazing ray.
    let mut max_v = f64::NEG_INFINITY;
    for (index, &height) in profile.iter().enumerate().skip(1).take(profile.len() - 2) {
        let d1 = step_m * index as f64;
        let d2 = total_m - d1;
        let ray_height = tx_asl + (rx_asl - tx_asl) * d1 / total_m;
        let earth_bulge = d1 * d2 / (2.0 * EFFECTIVE_EARTH_RADIUS_M);
        let clearance = height + earth_bulge - ray_height;
        let v = clearance * (2.0 * (d1 + d2) / (wavelength_m * d1.max(1.0) * d2.max(1.0))).sqrt();
        max_v = max_v.max(v);
    }

    knife_edge_loss_db(max_v)
}

/// Single knife-edge loss J(v) in dB (ITU-R P.526 approximation); zero below v = -0.78.
fn knife_edge_loss_db(v: f64) -> f64 {
    if !v.is_finite() || v <= -0.78 {
        0.0
    } else {
        6.9 + 20.0 * (((v - 0.1).powi(2) + 1.0).sqrt() + v - 0.1).log10()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clear_flat_path_is_near_free_space() {
        let result = calculate_path_loss(911.0, 30.0, 10.0, 100.0, &vec![0.0; 101], 50.0);
        let fspl = 32.44 + 20.0 * 911.0_f64.log10() + 20.0 * 10.0_f64.log10();
        assert!((result.path_loss_db - fspl).abs() < 1.0);
    }

    #[test]
    fn obstructed_path_has_more_loss_than_clear_path() {
        let clear = vec![0.0; 101];
        let mut obstructed = clear.clone();
        obstructed[50] = 100.0;
        let a = calculate_path_loss(911.0, 10.0, 10.0, 100.0, &clear, 50.0);
        let b = calculate_path_loss(911.0, 10.0, 10.0, 100.0, &obstructed, 50.0);
        assert!(b.path_loss_db > a.path_loss_db + 10.0);
    }

    #[test]
    fn severe_obstruction_is_not_capped_by_a_scatter_shortcut() {
        let mut profile = vec![0.0; 101];
        // Deliberately extreme synthetic ridge: this catches any future
        // reintroduction of a fixed lower-loss cap in the diffraction path.
        profile[50] = 1_000_000.0;
        let result = calculate_path_loss(911.0, 10.0, 10.0, 100.0, &profile, 50.0);
        assert!(result.path_loss_db > 190.0, "{} dB", result.path_loss_db);
    }

    #[test]
    fn endpoint_clutter_does_not_move_terminals_on_a_bare_profile() {
        let profile = vec![100.0; 101];
        let without_clutter = calculate_path_loss_with_terminal_clutter(
            911.0,
            77.0,
            1.5,
            100.0,
            &profile,
            (0.0, 0.0),
            50.0,
        );
        let with_clutter_metadata = calculate_path_loss_with_terminal_clutter(
            911.0,
            77.0,
            1.5,
            100.0,
            &profile,
            (25.0, 25.0),
            50.0,
        );
        assert_eq!(
            without_clutter.path_loss_db,
            with_clutter_metadata.path_loss_db
        );
    }
}
