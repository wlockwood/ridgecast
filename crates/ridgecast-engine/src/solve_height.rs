//! Height solver for radio link profiles.
//!
//! Searches for the minimum transmitter and/or receiver antenna heights required
//! to achieve a specified first-Fresnel zone clearance (>= 60%) or a target fade margin.
//! The search executes on a background thread so the UI remains completely responsive.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;

use crate::engine::landcover::LandCoverConfig;
use crate::engine::parallel::{
    LinkEvaluation, LinkProfile, calculate_links_parallel_with_settings,
};
use crate::graph::models::{NodeId, ResolvedNodeProfile};

/// Specifies which endpoint antenna(s) may be varied during the height search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SolveHeightEndpoints {
    #[default]
    Source,
    Target,
    BothEqual,
    BothIndependent,
}

impl SolveHeightEndpoints {
    pub fn label(&self, src_name: &str, dst_name: &str) -> String {
        match self {
            Self::Source => format!("Source only ({})", src_name),
            Self::Target => format!("Target only ({})", dst_name),
            Self::BothEqual => "Both (equal height)".to_string(),
            Self::BothIndependent => "Both (independent)".to_string(),
        }
    }
}

/// Criterion for the antenna height solver.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SolveHeightTarget {
    Fresnel60,
    FadeMargin(f64),
}

/// Parameters controlling a height solve background job.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SolveHeightParams {
    pub endpoints: SolveHeightEndpoints,
    pub target: SolveHeightTarget,
    pub max_height_m: f64,
    pub effective_noise_or_sens: f64,
}

/// The result of an antenna height search.
#[derive(Debug, Clone, PartialEq)]
pub struct SolveHeightResult {
    pub source_height_m: f64,
    pub target_height_m: f64,
    pub resulting_margin_db: f64,
    pub resulting_clearance_pct: f64,
    pub solved: bool,
    pub message: String,
}

/// Interactive state for the height solver in the link profile window.
pub struct SolveHeightState {
    pub open: bool,
    pub endpoints: SolveHeightEndpoints,
    pub target_mode: usize, // 0: Fresnel60, 1: FadeMargin
    pub target_fade_margin_db: f64,
    pub max_height_m: f64,
    pub result: Option<SolveHeightResult>,
    pub applied: bool,
    pub running: bool,
    pub search_status: Option<String>,
    /// Shared with the worker, which polls it; set to stop an in-flight search.
    pub cancel: Arc<AtomicBool>,
    pub(crate) rx: Option<Receiver<SolveHeightResult>>,
    pub active_link: Option<(NodeId, NodeId)>,
}

impl Default for SolveHeightState {
    fn default() -> Self {
        Self {
            open: true,
            endpoints: SolveHeightEndpoints::Source,
            target_mode: 0,
            target_fade_margin_db: 15.0,
            max_height_m: 50.0,
            result: None,
            applied: false,
            running: false,
            search_status: None,
            cancel: Arc::new(AtomicBool::new(false)),
            rx: None,
            active_link: None,
        }
    }
}

impl SolveHeightState {
    /// Signals the worker to stop and drops the result channel, so a late result is discarded.
    pub fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.running = false;
        self.rx = None;
    }
}

/// Calculates the minimum first-Fresnel zone clearance ratio across the path.
///
/// A ratio >= 0.60 indicates >= 60% first-Fresnel clearance at all obstacle points.
///
/// Returns `-1.0` when either antenna sits at or below the local surface (so it can never pass
/// the 0.60 test), and `f64::NEG_INFINITY` when the profile analysis fails or is unavailable.
pub fn calculate_clearance_ratio(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    h_tx: f64,
    h_rx: f64,
) -> f64 {
    let endpoints = [src.clone(), dst.clone()];
    crate::link_profile::analyze_profile_summary(
        crate::link_profile::ProfileDiagnosticsRequest {
            evaluation: eval,
            endpoints: &endpoints,
            configured_heights_m: [h_tx, h_rx],
        },
        &|| false,
    )
    .ok()
    .and_then(|summary| {
        if summary
            .endpoints
            .iter()
            .any(|endpoint| endpoint.antenna_m <= endpoint.surface_m)
        {
            Some(-1.)
        } else {
            summary.minimum_clearance_ratio
        }
    })
    .unwrap_or(f64::NEG_INFINITY)
}

/// Constructs a `LinkProfile` struct for evaluation at candidate heights `(h_tx, h_rx)`.
///
/// Heights are the node's configured heights in meters; for `Surface`-referenced nodes the
/// clutter height at that endpoint is added so the propagation model sees height above ground.
pub fn make_link_profile(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    h_tx: f64,
    h_rx: f64,
) -> LinkProfile {
    let tx_clutter = eval.clutter_profile.first().copied().unwrap_or(0.0);
    let rx_clutter = eval.clutter_profile.last().copied().unwrap_or(0.0);
    let tx_h_over = match src.antenna_height_reference {
        crate::graph::models::HeightReference::Ground => h_tx,
        crate::graph::models::HeightReference::Surface => h_tx + tx_clutter.max(0.0),
    };
    let rx_h_over = match dst.antenna_height_reference {
        crate::graph::models::HeightReference::Ground => h_rx,
        crate::graph::models::HeightReference::Surface => h_rx + rx_clutter.max(0.0),
    };
    let step_m = eval.distance_m / (eval.profile.len().max(2) - 1) as f64;
    LinkProfile {
        clutter_profile: Some(eval.clutter_profile.clone()),
        id: 0,
        freq_mhz: eval.freq_mhz,
        tx_height_m: tx_h_over,
        rx_height_m: rx_h_over,
        tx_height_agl_m: tx_h_over,
        rx_height_agl_m: rx_h_over,
        step_m,
        elevation_profile: eval.profile.clone(),
        tx_clutter_m: tx_clutter,
        rx_clutter_m: rx_clutter,
        tx_class: eval.landcover_classes.first().copied().unwrap_or(0),
        rx_class: eval.landcover_classes.last().copied().unwrap_or(0),
        endpoints: Some([(src.lat, src.lon), (dst.lat, dst.lon)]),
    }
}

/// Evaluates the fade margin (dB above `effective_noise_or_sens`) for a specific antenna height
/// pair, including antenna pattern gain along the candidate ray. Returns `f64::NEG_INFINITY` if
/// the propagation engine produces no result. Runs a full model evaluation; call from a worker.
pub fn calculate_margin_for_pair(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    h_tx: f64,
    h_rx: f64,
    effective_noise_or_sens: f64,
    land_cover_config: &LandCoverConfig,
) -> f64 {
    let profile = make_link_profile(eval, src, dst, h_tx, h_rx);
    let evaluated =
        calculate_links_parallel_with_settings(std::slice::from_ref(&profile), &eval.propagation);
    let Some(result) = evaluated.first() else {
        return f64::NEG_INFINITY;
    };
    let mut path_loss_db = result.path_loss_db;
    if land_cover_config.enabled && eval.propagation.uses_legacy_clutter_penalty() {
        let step_m = eval.distance_m / (eval.profile.len().max(2) - 1) as f64;
        path_loss_db += crate::engine::itm_dsm::clutter_excess_db_with_settings(
            &eval.propagation,
            path_loss_db,
            &eval.profile,
            &eval.clutter_profile,
            &eval.landcover_classes,
            crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
            match src.antenna_height_reference {
                crate::graph::models::HeightReference::Ground => h_tx,
                crate::graph::models::HeightReference::Surface => {
                    h_tx + eval
                        .clutter_profile
                        .first()
                        .copied()
                        .unwrap_or(0.0)
                        .max(0.0)
                }
            },
            match dst.antenna_height_reference {
                crate::graph::models::HeightReference::Ground => h_rx,
                crate::graph::models::HeightReference::Surface => {
                    h_rx + eval.clutter_profile.last().copied().unwrap_or(0.0).max(0.0)
                }
            },
            step_m,
            eval.freq_mhz,
            land_cover_config,
        );
    }
    let bearing_src_to_dst = crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon);
    let bearing_dst_to_src = crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon);
    let elevation = candidate_ray_elevation(eval, src, dst, h_tx, h_rx);
    let rsl = src.prediction_for_ray_dbm(bearing_src_to_dst, elevation) - path_loss_db
        + dst.gain_for_ray_dbi(bearing_dst_to_src, -elevation)
        - dst.system_loss_db;
    rsl - effective_noise_or_sens
}

/// Elevation angle of the straight ray between the two antenna tips at the candidate heights, in
/// degrees (positive up from the transmitter). Used to pick vertical-pattern gain.
fn candidate_ray_elevation(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    h_tx: f64,
    h_rx: f64,
) -> f64 {
    let mut src = src.clone();
    src.antenna_height_agl = h_tx;
    let mut dst = dst.clone();
    dst.antenna_height_agl = h_rx;
    crate::graph::models::ray_elevation_deg(
        eval.terrain_profile.first().copied().unwrap_or(f64::NAN)
            + src.height_agl_over(eval.clutter_profile.first().copied().unwrap_or(0.0)),
        eval.terrain_profile.last().copied().unwrap_or(f64::NAN)
            + dst.height_agl_over(eval.clutter_profile.last().copied().unwrap_or(0.0)),
        eval.distance_m,
    )
}

/// Evaluates a batch of candidate pairs in parallel, returning fade margins in the same order as
/// `pairs`. Same math as `calculate_margin_for_pair`, amortizing the per-call setup.
pub fn batch_calculate_margins(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    pairs: &[(f64, f64)],
    effective_noise_or_sens: f64,
    land_cover_config: &LandCoverConfig,
) -> Vec<f64> {
    if pairs.is_empty() {
        return Vec::new();
    }
    let profiles: Vec<LinkProfile> = pairs
        .iter()
        .map(|&(h_tx, h_rx)| make_link_profile(eval, src, dst, h_tx, h_rx))
        .collect();

    let evaluated = calculate_links_parallel_with_settings(&profiles, &eval.propagation);
    let bearing_src_to_dst = crate::graph::models::bearing_deg(src.lat, src.lon, dst.lat, dst.lon);
    let bearing_dst_to_src = crate::graph::models::bearing_deg(dst.lat, dst.lon, src.lat, src.lon);
    let sys_loss = dst.system_loss_db;
    let step_m = eval.distance_m / (eval.profile.len().max(2) - 1) as f64;
    let legacy_clutter =
        land_cover_config.enabled && eval.propagation.uses_legacy_clutter_penalty();

    pairs
        .iter()
        .zip(evaluated.iter())
        .map(|(&(h_tx, h_rx), res)| {
            let mut loss = res.path_loss_db;
            if legacy_clutter {
                let tx_h_over = match src.antenna_height_reference {
                    crate::graph::models::HeightReference::Ground => h_tx,
                    crate::graph::models::HeightReference::Surface => {
                        h_tx + eval
                            .clutter_profile
                            .first()
                            .copied()
                            .unwrap_or(0.0)
                            .max(0.0)
                    }
                };
                let rx_h_over = match dst.antenna_height_reference {
                    crate::graph::models::HeightReference::Ground => h_rx,
                    crate::graph::models::HeightReference::Surface => {
                        h_rx + eval.clutter_profile.last().copied().unwrap_or(0.0).max(0.0)
                    }
                };
                loss += crate::engine::itm_dsm::clutter_excess_db_with_settings(
                    &eval.propagation,
                    loss,
                    &eval.profile,
                    &eval.clutter_profile,
                    &eval.landcover_classes,
                    crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                    tx_h_over,
                    rx_h_over,
                    step_m,
                    eval.freq_mhz,
                    land_cover_config,
                );
            }
            let elevation = candidate_ray_elevation(eval, src, dst, h_tx, h_rx);
            let rsl = src.prediction_for_ray_dbm(bearing_src_to_dst, elevation) - loss
                + dst.gain_for_ray_dbi(bearing_dst_to_src, -elevation)
                - sys_loss;
            rsl - effective_noise_or_sens
        })
        .collect()
}

/// Runs the height search on a background worker thread.
///
/// Candidates are tested in ascending order and the first one that satisfies the target wins, so
/// the result is the lowest tested heights, not an interpolated optimum. Heights are searched
/// from 1 m up to `max_height_m` in fixed steps (0.5 m up to 60 m, then 1 m; the two-antenna
/// grid uses 1 m up to 40 m, then 2 m, to bound its quadratic size). `cancel` is polled between
/// candidates or batches. If nothing satisfies the target, the best candidate is returned with
/// `solved == false`.
pub fn solve_height_worker(
    eval: &LinkEvaluation,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    params: SolveHeightParams,
    land_cover_config: &LandCoverConfig,
    cancel: Arc<AtomicBool>,
) -> SolveHeightResult {
    let tx_curr = src.antenna_height_agl;
    let rx_curr = dst.antenna_height_agl;
    let min_h = 1.0;
    let max_h = params.max_height_m.max(min_h);

    let pairs: Vec<(f64, f64)> = match params.endpoints {
        SolveHeightEndpoints::Source => {
            let step = if max_h <= 60.0 { 0.5 } else { 1.0 };
            let mut v = Vec::new();
            let mut h = min_h;
            while h <= max_h + 1e-6 {
                v.push((h, rx_curr));
                h += step;
            }
            v
        }
        SolveHeightEndpoints::Target => {
            let step = if max_h <= 60.0 { 0.5 } else { 1.0 };
            let mut v = Vec::new();
            let mut h = min_h;
            while h <= max_h + 1e-6 {
                v.push((tx_curr, h));
                h += step;
            }
            v
        }
        SolveHeightEndpoints::BothEqual => {
            let step = if max_h <= 60.0 { 0.5 } else { 1.0 };
            let mut v = Vec::new();
            let mut h = min_h;
            while h <= max_h + 1e-6 {
                v.push((h, h));
                h += step;
            }
            v
        }
        SolveHeightEndpoints::BothIndependent => {
            let step = if max_h <= 40.0 { 1.0 } else { 2.0 };
            let mut v = Vec::new();
            let mut h1 = min_h;
            while h1 <= max_h + 1e-6 {
                let mut h2 = min_h;
                while h2 <= max_h + 1e-6 {
                    v.push((h1, h2));
                    h2 += step;
                }
                h1 += step;
            }
            // Order by total height, then by smallest imbalance, then lower source, so the
            // first hit is the cheapest and most balanced pair.
            v.sort_by(|a, b| {
                let sum_a = a.0 + a.1;
                let sum_b = b.0 + b.1;
                sum_a
                    .partial_cmp(&sum_b)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| {
                        let diff_a = (a.0 - a.1).abs();
                        let diff_b = (b.0 - b.1).abs();
                        diff_a
                            .partial_cmp(&diff_b)
                            .unwrap_or(std::cmp::Ordering::Equal)
                    })
                    .then_with(|| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal))
            });
            v
        }
    };

    if pairs.is_empty() {
        return SolveHeightResult {
            source_height_m: tx_curr,
            target_height_m: rx_curr,
            resulting_margin_db: 0.0,
            resulting_clearance_pct: 0.0,
            solved: false,
            message: "No candidate heights to evaluate.".to_string(),
        };
    }

    match params.target {
        SolveHeightTarget::Fresnel60 => {
            let mut best_ratio = f64::NEG_INFINITY;
            let mut best_pair = pairs[0];

            for (idx, &(h_tx, h_rx)) in pairs.iter().enumerate() {
                if idx % 100 == 0 && cancel.load(Ordering::Relaxed) {
                    // Same as the FadeMargin path: a cancelled search reports the heights the
                    // nodes already have, never an arbitrary half-searched candidate.
                    return SolveHeightResult {
                        source_height_m: tx_curr,
                        target_height_m: rx_curr,
                        resulting_margin_db: 0.0,
                        resulting_clearance_pct: 0.0,
                        solved: false,
                        message: "Search canceled.".to_string(),
                    };
                }

                let ratio = calculate_clearance_ratio(eval, src, dst, h_tx, h_rx);
                if ratio > best_ratio {
                    best_ratio = ratio;
                    best_pair = (h_tx, h_rx);
                }

                if ratio >= 0.60 {
                    let margin = calculate_margin_for_pair(
                        eval,
                        src,
                        dst,
                        h_tx,
                        h_rx,
                        params.effective_noise_or_sens,
                        land_cover_config,
                    );
                    return SolveHeightResult {
                        source_height_m: h_tx,
                        target_height_m: h_rx,
                        resulting_margin_db: margin,
                        resulting_clearance_pct: ratio * 100.0,
                        solved: true,
                        message: format!(
                            "Lowest satisfying tested heights: TX {:.1} m, RX {:.1} m with {:.0}% Fresnel clearance and {:.1} dB fade margin.",
                            h_tx,
                            h_rx,
                            ratio * 100.0,
                            margin
                        ),
                    };
                }
            }

            let best_margin = calculate_margin_for_pair(
                eval,
                src,
                dst,
                best_pair.0,
                best_pair.1,
                params.effective_noise_or_sens,
                land_cover_config,
            );
            SolveHeightResult {
                source_height_m: best_pair.0,
                target_height_m: best_pair.1,
                resulting_margin_db: best_margin,
                resulting_clearance_pct: best_ratio * 100.0,
                solved: false,
                message: format!(
                    "Could not achieve ≥60% clearance within max height ({:.1} m). Best clearance: {:.0}% (margin: {:.1} dB) at TX {:.1} m, RX {:.1} m.",
                    params.max_height_m,
                    best_ratio * 100.0,
                    best_margin,
                    best_pair.0,
                    best_pair.1
                ),
            }
        }
        SolveHeightTarget::FadeMargin(target_margin_db) => {
            let mut best_margin = f64::NEG_INFINITY;
            let mut best_pair = pairs[0];
            // Margins are computed in parallel batches; the chunk is also the cancel granularity.
            let chunk_size = 50;

            for chunk in pairs.chunks(chunk_size) {
                if cancel.load(Ordering::Relaxed) {
                    return SolveHeightResult {
                        source_height_m: tx_curr,
                        target_height_m: rx_curr,
                        resulting_margin_db: 0.0,
                        resulting_clearance_pct: 0.0,
                        solved: false,
                        message: "Search canceled.".to_string(),
                    };
                }

                let margins = batch_calculate_margins(
                    eval,
                    src,
                    dst,
                    chunk,
                    params.effective_noise_or_sens,
                    land_cover_config,
                );

                for (&(h_tx, h_rx), &margin) in chunk.iter().zip(margins.iter()) {
                    if margin > best_margin {
                        best_margin = margin;
                        best_pair = (h_tx, h_rx);
                    }

                    if margin >= target_margin_db {
                        let ratio = calculate_clearance_ratio(eval, src, dst, h_tx, h_rx);
                        return SolveHeightResult {
                            source_height_m: h_tx,
                            target_height_m: h_rx,
                            resulting_margin_db: margin,
                            resulting_clearance_pct: ratio * 100.0,
                            solved: true,
                            message: format!(
                                "Lowest satisfying tested heights: TX {:.1} m, RX {:.1} m with {:.1} dB fade margin and {:.0}% Fresnel clearance.",
                                h_tx,
                                h_rx,
                                margin,
                                ratio * 100.0
                            ),
                        };
                    }
                }
            }

            let best_ratio = calculate_clearance_ratio(eval, src, dst, best_pair.0, best_pair.1);
            SolveHeightResult {
                source_height_m: best_pair.0,
                target_height_m: best_pair.1,
                resulting_margin_db: best_margin,
                resulting_clearance_pct: best_ratio * 100.0,
                solved: false,
                message: format!(
                    "Could not achieve {:.1} dB fade margin within max height ({:.1} m). Best margin: {:.1} dB (clearance: {:.0}%) at TX {:.1} m, RX {:.1} m.",
                    target_margin_db,
                    params.max_height_m,
                    best_margin,
                    best_ratio * 100.0,
                    best_pair.0,
                    best_pair.1
                ),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::{HeightReference, NodeType};

    fn make_test_node(id: NodeId, lat: f64, lon: f64, height: f64) -> ResolvedNodeProfile {
        ResolvedNodeProfile {
            radio: Default::default(),
            calibration: None,
            antenna_vertical_response: None,
            antenna_pattern: None,
            id,
            name: format!("Node {}", id),
            lat,
            lon,
            node_type: NodeType::Repeater,
            tx_power_dbm: 30.0,
            rx_sensitivity_dbm: -100.0,
            receiver_noise_figure_db: 4.0,
            noise_equivalent_bandwidth_hz: 200_000.0,
            equipment_configuration_id: String::new(),
            noise_floor_mode: crate::engine::ambient_noise::NoiseFloorMode::Automatic,
            measured_noise_floors: Vec::new(),
            antenna_gain_dbi: 6.0,
            antenna_height_agl: height,
            antenna_height_reference: HeightReference::Ground,
            system_loss_db: 1.0,
            antenna_directional: false,
            antenna_azimuth_deg: 0.0,
            antenna_azimuth_target_id: None,
            antenna_front_to_back_db: 0.0,
            antenna_elevation_deg: 0.0,
            coverage_range_m: None,
            coverage_resolution_m: 30.0,
            coverage_angular_resolution_deg: 1.0,
        }
    }

    fn make_test_eval(
        distance_m: f64,
        freq_mhz: f64,
        terrain: Vec<f64>,
        clutter: Vec<f64>,
    ) -> LinkEvaluation {
        LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 110.0,
            distance_m,
            profile: terrain.clone(),
            terrain_profile: terrain,
            clutter_profile: clutter,
            landcover_classes: vec![0; 5],
            landcover_loss_db: 0.0,
            tx_height_m: 10.0,
            rx_height_m: 10.0,
            freq_mhz,
            fallback_samples: 0,
            terrain_source_summary: "Test DEM".to_string(),
            provenance: crate::engine::propagation::PredictionProvenance::new(
                crate::engine::propagation::PredictionMethod::ItmLongleyRice,
            ),
        }
    }

    #[test]
    fn test_calculate_clearance_ratio_flat_ground() {
        let src = make_test_node(1, 47.0, -122.0, 20.0);
        let dst = make_test_node(2, 47.05, -122.0, 20.0);
        let eval = make_test_eval(
            5000.0,
            915.0,
            vec![100.0, 100.0, 100.0, 100.0, 100.0],
            vec![0.0; 5],
        );

        // At 915 MHz over 5km, the 1st Fresnel zone radius at midpoint is ~20.24m.
        // With 10m antennas (clearance ~9.63m), clearance ratio is ~47.6% (< 60%).
        let ratio_10m = calculate_clearance_ratio(&eval, &src, &dst, 10.0, 10.0);
        assert!(
            ratio_10m < 0.60,
            "Expected 10m antennas to yield < 60% clearance, got {ratio_10m}"
        );

        // With 20m antennas (clearance ~19.63m), clearance ratio is ~97% (> 60%).
        let ratio_20m = calculate_clearance_ratio(&eval, &src, &dst, 20.0, 20.0);
        assert!(
            ratio_20m > 0.60,
            "Expected 20m antennas to yield > 60% clearance, got {ratio_20m}"
        );
    }

    #[test]
    fn test_calculate_clearance_ratio_with_obstacle() {
        let src = make_test_node(1, 47.0, -122.0, 2.0);
        let dst = make_test_node(2, 47.05, -122.0, 2.0);
        // Middle point has a 30m ridge obstructing the line of sight
        let eval = make_test_eval(
            5000.0,
            915.0,
            vec![100.0, 100.0, 130.0, 100.0, 100.0],
            vec![0.0; 5],
        );

        let ratio_low = calculate_clearance_ratio(&eval, &src, &dst, 2.0, 2.0);
        assert!(
            ratio_low < 0.60,
            "Low antennas should be blocked by ridge, got {ratio_low}"
        );

        // Over a 30m ridge on a 5km path at 915 MHz, Fresnel radius is ~20.24m.
        // Achieving >=60% clearance (12.14m above ridge + bulge) requires antenna height > 42.5m.
        let ratio_high = calculate_clearance_ratio(&eval, &src, &dst, 50.0, 50.0);
        assert!(
            ratio_high > 0.60,
            "Tall antennas (50m) should clear the ridge, got {ratio_high}"
        );
    }

    #[test]
    fn cancelled_search_reports_current_heights_for_either_target() {
        let src = make_test_node(1, 47.0, -122.0, 3.0);
        let dst = make_test_node(2, 47.05, -122.0, 4.0);
        let eval = make_test_eval(5000.0, 915.0, vec![100.0; 5], vec![0.0; 5]);
        let lcc = LandCoverConfig::default();
        for target in [
            SolveHeightTarget::Fresnel60,
            SolveHeightTarget::FadeMargin(15.0),
        ] {
            let params = SolveHeightParams {
                endpoints: SolveHeightEndpoints::BothEqual,
                target,
                max_height_m: 50.0,
                effective_noise_or_sens: -100.0,
            };
            let cancel = Arc::new(AtomicBool::new(true));
            let result = solve_height_worker(&eval, &src, &dst, params, &lcc, cancel);
            assert!(!result.solved);
            assert_eq!((result.source_height_m, result.target_height_m), (3.0, 4.0));
        }
    }

    #[test]
    fn test_solve_height_worker_fresnel() {
        let src = make_test_node(1, 47.0, -122.0, 2.0);
        let dst = make_test_node(2, 47.05, -122.0, 2.0);
        let eval = make_test_eval(
            5000.0,
            915.0,
            vec![100.0, 100.0, 115.0, 100.0, 100.0],
            vec![0.0; 5],
        );
        let cancel = Arc::new(AtomicBool::new(false));
        let lcc = LandCoverConfig::default();

        let params = SolveHeightParams {
            endpoints: SolveHeightEndpoints::BothEqual,
            target: SolveHeightTarget::Fresnel60,
            max_height_m: 50.0,
            effective_noise_or_sens: -100.0,
        };

        let result = solve_height_worker(&eval, &src, &dst, params, &lcc, cancel);

        assert!(
            result.solved,
            "Expected solver to find height, got: {:?}",
            result
        );
        assert!(
            result.source_height_m >= 10.0,
            "Expected height >= 10m to clear 15m obstacle"
        );
        assert!(
            result.resulting_clearance_pct >= 60.0,
            "Expected clearance >= 60%"
        );
    }
}
