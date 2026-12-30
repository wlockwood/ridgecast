use super::sampling::{
    SiteOrigin, SiteSampleMode, TargetLandCoverAcquisition, prepare_terrain_for_candidates,
    sample_elevation_with_prepared, sample_land_cover_classes, sample_profile_with_prepared,
    sample_target_profile_on_demand, target_profile_sample_count,
};
use super::scan::{SiteScanPublication, SiteSender, in_parallel_pool, send_site_update};
use super::scoring::{ReferenceReceiver, SiteNoiseModel};
use super::{
    SiteFinderRadioAssumptions, SiteTargetDirection, TargetPointsAssumptions, TargetScoringMode,
};
use crate::engine::terrain::{RasterBounds, TerrainManager};
use crate::jobs::{SiteFinderResult, SiteFinderUpdate};
use rayon::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Bounding box of terrain a Target Points scan needs: the scan bounds (or `points` when
/// non-empty) unioned with every target coordinate, padded by `padding_m` on every side.
pub fn required_terrain_bounds_for_targets(
    scan_bounds: (f64, f64, f64, f64),
    points: Option<&[(f64, f64)]>,
    targets: &[(f64, f64)],
    padding_m: f64,
) -> RasterBounds {
    let (mut west, mut south, mut east, mut north) =
        (scan_bounds.0, scan_bounds.1, scan_bounds.2, scan_bounds.3);
    if let Some(points) = points
        && !points.is_empty()
    {
        west = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::INFINITY, f64::min);
        east = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::NEG_INFINITY, f64::max);
        south = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::INFINITY, f64::min);
        north = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::NEG_INFINITY, f64::max);
    }
    for &(lat, lon) in targets {
        if lat.is_finite() && lon.is_finite() {
            west = west.min(lon);
            east = east.max(lon);
            south = south.min(lat);
            north = north.max(lat);
        }
    }
    let pad_m = padding_m.max(0.0);
    let latitude_padding = pad_m / 111_320.0;
    let outer_latitude = (south.abs().max(north.abs()) + latitude_padding).min(89.0);
    let longitude_padding = pad_m / (111_320.0 * outer_latitude.to_radians().cos().abs().max(0.01));
    RasterBounds {
        west: (west - longitude_padding).clamp(-180.0, 180.0),
        south: (south - latitude_padding).clamp(-90.0, 90.0),
        east: (east + longitude_padding).clamp(-180.0, 180.0),
        north: (north + latitude_padding).clamp(-90.0, 90.0),
    }
}

/// A small rectangular preload is faster on local scans. Wider or wrapped paths are
/// acquired from their exact profile positions, because enclosing them in a single
/// rectangle could request unrelated terrain across a continent or the date line.
pub(super) fn compact_target_preload(
    bounds: (f64, f64, f64, f64),
    points: Option<&[(f64, f64)]>,
    targets: &[(f64, f64)],
    padding_m: f64,
) -> Option<RasterBounds> {
    let area = required_terrain_bounds_for_targets(bounds, points, targets, padding_m);
    let longitude_tiles = area.east.floor() - area.west.floor() + 1.0;
    let latitude_tiles = area.north.floor() - area.south.floor() + 1.0;
    (area.west > -180.0 && area.east < 180.0 && longitude_tiles * latitude_tiles <= 16.0)
        .then_some(area)
}

/// Per-target contribution to the candidate's raw score for `mode` given `thresholds_db`
/// (`[good, fair, marginal]`) and total `target_count`.
pub fn target_margin_contribution(
    margin_db: f64,
    mode: TargetScoringMode,
    thresholds_db: [f64; 3],
    target_count: usize,
) -> f64 {
    let [good, _fair, marginal] = thresholds_db;
    match mode {
        TargetScoringMode::Balanced => {
            if margin_db <= marginal {
                0.0
            } else if margin_db <= good {
                margin_db - marginal
            } else {
                (good - marginal) + 0.01 * (margin_db - good)
            }
        }
        TargetScoringMode::Minimum => margin_db,
        TargetScoringMode::Mean => {
            if target_count == 0 {
                0.0
            } else {
                margin_db / target_count as f64
            }
        }
        TargetScoringMode::UsableSum => (margin_db - marginal).max(0.0),
    }
}

/// Aggregates per-target fade margins (dB) into one raw candidate score according to `mode`.
pub fn score_target_margins(
    margins: &[f64],
    mode: TargetScoringMode,
    thresholds_db: [f64; 3],
) -> f64 {
    if margins.is_empty() {
        return 0.0;
    }
    match mode {
        TargetScoringMode::Minimum => margins.iter().copied().fold(f64::INFINITY, f64::min),
        TargetScoringMode::Balanced | TargetScoringMode::Mean | TargetScoringMode::UsableSum => {
            margins
                .iter()
                .map(|&margin| {
                    target_margin_contribution(margin, mode, thresholds_db, margins.len())
                })
                .sum()
        }
    }
}

pub(super) struct TargetPointsScanParams<'a> {
    pub(super) test_points: &'a [(f64, f64)],
    pub(super) sf_res: f64,
    pub(super) frequency_mhz: f64,
    pub(super) thresholds_db: [f64; 3],
    pub(super) tm: &'a TerrainManager,
    pub(super) lcm: &'a crate::engine::landcover::LandCoverManager,
    pub(super) lc_snapshot: Option<&'a crate::engine::landcover::LoadedLandCoverSnapshot>,
    pub(super) target_acquisition: Option<&'a TargetLandCoverAcquisition>,
    pub(super) lcc: &'a crate::engine::landcover::LandCoverConfig,
    pub(super) use_land_cover_clutter: bool,
    pub(super) sample_mode: SiteSampleMode,
    pub(super) noise_model: Option<&'a SiteNoiseModel>,
    pub(super) radio: &'a SiteFinderRadioAssumptions,
    pub(super) propagation: &'a crate::engine::propagation::PropagationSettings,
    pub(super) target_config: &'a TargetPointsAssumptions,
    pub(super) execution_pool: Option<&'a rayon::ThreadPool>,
    pub(super) cancel_flag: &'a AtomicU64,
    pub(super) version: u64,
    pub(super) tx: &'a SiteSender,
    pub(super) wake: &'a crate::jobs::Wake,
    pub(super) publication: Option<&'a mut SiteScanPublication>,
    pub(super) compact_target_area: bool,
    pub(super) site_origin: &'a (
            dyn Fn(f64, f64, Option<&crate::engine::terrain::PreparedTerrain>) -> SiteOrigin + Sync
        ),
}

pub(super) struct TargetPointsScanOutcome {
    pub(super) results: Vec<SiteFinderResult>,
    pub(super) excluded_below_min: usize,
    pub(super) excluded_unavailable: usize,
}

enum TargetCandidateOutcome {
    Qualified(SiteFinderResult),
    BelowMinMargin,
    Unavailable,
}

fn target_site_noise_floor(
    model: Option<&SiteNoiseModel>,
    radio: &crate::graph::models::ResolvedNodeProfile,
    position: (f64, f64),
    frequency_mhz: f64,
    cancel: &AtomicU64,
    version: u64,
) -> f64 {
    let Some(model) = model else {
        return radio.rx_sensitivity_dbm;
    };
    let mut model = model.clone();
    model.receiver_radio = Some(radio.clone());
    model.receiver = ReferenceReceiver {
        sensitivity_dbm: radio.rx_sensitivity_dbm,
        noise_equivalent_bandwidth_hz: radio.noise_equivalent_bandwidth_hz,
        noise_figure_db: Some(radio.receiver_noise_figure_db),
    };
    crate::engine::download_tracker::with_download_trigger(
        crate::engine::download_tracker::DownloadTrigger::SiteFinder,
        || {
            if model.config.atmospheric.is_some() || !radio.measured_noise_floors.is_empty() {
                model.receiver_location_floor_dbm(position, frequency_mhz, Some(cancel), version)
            } else {
                model.noise_floor_dbm(position.0, position.1, frequency_mhz, Some(cancel), version)
            }
        },
    )
}

pub(super) fn evaluate_target_points_scan(
    mut params: TargetPointsScanParams<'_>,
) -> Option<TargetPointsScanOutcome> {
    let TargetPointsScanParams {
        test_points,
        sf_res,
        frequency_mhz,
        thresholds_db,
        tm,
        lcm,
        lc_snapshot,
        target_acquisition,
        lcc,
        use_land_cover_clutter,
        sample_mode,
        noise_model,
        radio,
        propagation,
        target_config,
        execution_pool,
        cancel_flag,
        version,
        tx,
        wake,
        compact_target_area,
        site_origin,
        ..
    } = params;

    // A candidate template is evaluated independently on each target's
    // carrier. Share receiver-noise queries between targets on the same band.
    let mut bands = Vec::new();
    let band_index: Vec<_> = target_config
        .targets
        .iter()
        .map(|t| {
            let mhz = t.receiver.radio.mhz(frequency_mhz);
            bands.iter().position(|&b| b == mhz).unwrap_or_else(|| {
                bands.push(mhz);
                bands.len() - 1
            })
        })
        .collect();
    let direction = target_config.direction;
    let target_noise_floors: Vec<f64> = target_config
        .targets
        .iter()
        .map(|target| {
            if !direction.downlink() {
                return 0.0;
            }
            if cancel_flag.load(Ordering::Relaxed) != version {
                return f64::NAN;
            }
            target_site_noise_floor(
                noise_model,
                &target.receiver,
                (target.lat, target.lon),
                target.receiver.radio.mhz(frequency_mhz),
                cancel_flag,
                version,
            )
        })
        .collect();
    if cancel_flag.load(Ordering::Relaxed) != version {
        return None;
    }

    let complete_model =
        propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete;
    let legacy_clutter = propagation.uses_legacy_clutter_penalty();
    let can_fspl_gate = propagation.supports_optimistic_fspl_gate();
    let target_can_fspl_gate: Vec<bool> = target_config
        .targets
        .iter()
        .map(|target| {
            can_fspl_gate
                && !radio.transmitter.has_elevation_response()
                && radio.transmitter.antenna_pattern.is_none()
                && !target.receiver.has_elevation_response()
                && target.receiver.antenna_pattern.is_none()
        })
        .collect();
    let target_directional: Vec<bool> = target_config
        .targets
        .iter()
        .map(|target| {
            radio.transmitter.has_directional_pattern() || target.receiver.has_directional_pattern()
        })
        .collect();
    let [snr_good, snr_fair, snr_marg] = thresholds_db;
    let total_points = test_points.len();
    if target_noise_floors.iter().any(|floor| !floor.is_finite()) {
        return Some(TargetPointsScanOutcome {
            results: Vec::new(),
            excluded_below_min: 0,
            excluded_unavailable: total_points,
        });
    }
    let mut evaluated = 0usize;
    let mut pending = Vec::new();
    let mut all_results = Vec::new();
    let mut excluded_below_min = 0usize;
    let mut excluded_unavailable = 0usize;
    let mut last_send = Instant::now();
    let target_coords: Vec<(f64, f64)> = target_config
        .targets
        .iter()
        .map(|target| (target.lat, target.lon))
        .collect();
    let path_extras = if compact_target_area {
        target_coords.as_slice()
    } else {
        &[]
    };
    let scan_terrain =
        prepare_terrain_for_candidates(tm, test_points, path_extras, sf_res, cancel_flag, version);
    if cancel_flag.load(Ordering::Relaxed) != version {
        return None;
    }

    let tx_eirp = radio.transmitter.prediction_dbm();
    let mut candidate_receiver = radio.transmitter.clone();
    candidate_receiver.measured_noise_floors.clear();
    candidate_receiver.noise_floor_mode = crate::engine::ambient_noise::NoiseFloorMode::ModeledOnly;
    for chunk in test_points.chunks(64) {
        if cancel_flag.load(Ordering::Relaxed) != version {
            return None;
        }
        let batch_terrain = if scan_terrain.is_none() {
            prepare_terrain_for_candidates(tm, chunk, path_extras, sf_res, cancel_flag, version)
        } else {
            None
        };
        if cancel_flag.load(Ordering::Relaxed) != version {
            return None;
        }
        let active_terrain = scan_terrain.as_ref().or(batch_terrain.as_ref());
        let outcomes: Vec<TargetCandidateOutcome> = in_parallel_pool(execution_pool, || {
            chunk
                .par_iter()
                .map(|&(lat, lon)| {
                    if cancel_flag.load(Ordering::Relaxed) != version {
                        return TargetCandidateOutcome::Unavailable;
                    }
                    let origin = site_origin(lat, lon, active_terrain);
                    let mut candidate_floors=Vec::with_capacity(bands.len());
                    for &mhz in &bands{
                    let candidate_floor = if direction.uplink() {
                        target_site_noise_floor(
                            noise_model,
                            &candidate_receiver,
                            (origin.lat, origin.lon),
                            mhz,
                            cancel_flag,
                            version,
                        )
                    } else {
                        0.0
                    };
                    if !candidate_floor.is_finite() {
                        return TargetCandidateOutcome::Unavailable;
                    }
                    candidate_floors.push(candidate_floor);
                    }
                    let mut worker = None;
                    let target_count = target_config.targets.len();
                    let mut distances_m = Vec::with_capacity(target_count);
                    let mut eval_order: Vec<(usize, f64)> = Vec::with_capacity(target_count);
                    for (target_index, target) in target_config.targets.iter().enumerate() {
                        let frequency_mhz=bands[band_index[target_index]];
                        let candidate_floor=candidate_floors[band_index[target_index]];
                        let floor = target_noise_floors[target_index];
                        let distance_m = crate::engine::terrain::haversine_distance_m(
                            origin.lat,
                            origin.lon,
                            target.lat,
                            target.lon,
                        );
                        distances_m.push(distance_m);
                        let fspl_db = (20.0 * (distance_m.max(1.0) / 1000.0).log10()
                            + 20.*frequency_mhz.log10()+32.44)
                            .max(0.0);
                        let downlink_ceiling = tx_eirp + target.receiver.antenna_gain_dbi
                            - target.receiver.system_loss_db - floor - fspl_db;
                        let uplink_ceiling = target.receiver.prediction_dbm() + radio.transmitter.antenna_gain_dbi
                            - radio.transmitter.system_loss_db - candidate_floor - fspl_db;
                        let ceiling_db = match direction {
                            SiteTargetDirection::Downlink => downlink_ceiling,
                            SiteTargetDirection::Uplink => uplink_ceiling,
                            SiteTargetDirection::TwoWay => downlink_ceiling.min(uplink_ceiling),
                        };
                        if let Some(min_req) = target_config.min_fade_margin_db
                            && target_can_fspl_gate[target_index]
                            && ceiling_db
                                < min_req - crate::engine::link_budget::FREE_SPACE_GATE_MARGIN_DB
                        {
                            return TargetCandidateOutcome::BelowMinMargin;
                        }
                        eval_order.push((target_index, ceiling_db));
                    }
                    if target_config.min_fade_margin_db.is_some() && eval_order.len() > 1 {
                        // Evaluate the hardest (lowest free-space ceiling) target first so
                        // failing candidates bail before sampling easier targets.
                        eval_order.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
                    }

                    let mut margins: Vec<Option<f64>> = vec![None; target_count];
                    let mut target_records: Vec<Option<crate::jobs::TargetPointMargin>> =
                        vec![None; target_count];
                    let mut count_good = 0u32;
                    let mut count_fair = 0u32;
                    let mut count_marg = 0u32;
                    let mut count_none = 0u32;
                    let mut count_unavailable = 0u32;

                    for (target_index, _) in eval_order {
                        if cancel_flag.load(Ordering::Relaxed) != version {
                            return TargetCandidateOutcome::Unavailable;
                        }
                        let target = &target_config.targets[target_index];
                        let frequency_mhz=bands[band_index[target_index]];
                        let candidate_floor=candidate_floors[band_index[target_index]];
                        let floor = target_noise_floors[target_index];
                        let distance_m = distances_m[target_index];
                        let margins_for_loss = |downlink_loss: Option<f64>, uplink_loss: Option<f64>| {
                            let downlink = downlink_loss.filter(|loss| loss.is_finite()).map(|loss| {
                                tx_eirp - loss + target.receiver.antenna_gain_dbi
                                    - target.receiver.system_loss_db - floor
                            });
                            let uplink = uplink_loss.filter(|loss| loss.is_finite()).map(|loss| {
                                target.receiver.prediction_dbm() - loss + radio.transmitter.antenna_gain_dbi
                                    - radio.transmitter.system_loss_db - candidate_floor
                            });
                            (downlink, uplink)
                        };
                        let (downlink, uplink) = if distance_m < 1.0 {
                            let elev_ok = origin.elev_override.is_some() || {
                                let s = sample_elevation_with_prepared(
                                    tm,
                                    active_terrain,
                                    &mut worker,
                                    origin.lat,
                                    origin.lon,
                                );
                                s.source != crate::engine::terrain::ElevationSource::Fallback
                                    && s.elevation_m.is_finite()
                            };
                            let mut clutter_m = 0.0;
                            let mut class_code = 0u8;
                            let lc_ok = if use_land_cover_clutter {
                                let classes = sample_land_cover_classes(
                                    lcm,
                                    lc_snapshot,
                                    target_acquisition,
                                    origin.lat,
                                    origin.lon,
                                    origin.lat,
                                    origin.lon,
                                    1,
                                    cancel_flag,
                                    version,
                                );
                                class_code = classes
                                    .as_deref()
                                    .and_then(|vals| vals.first().copied())
                                    .unwrap_or(0);
                                if class_code == 0 {
                                    false
                                } else {
                                    clutter_m = lcc.clutter_height(class_code);
                                    true
                                }
                            } else {
                                true
                            };
                            if elev_ok && lc_ok {
                                let mut pl = (32.44
                                    + 20.0 * frequency_mhz.log10()
                                    + 20.0 * 0.001_f64.log10())
                                .max(0.0);
                                if use_land_cover_clutter && legacy_clutter {
                                    let tx_clut = if origin.on_canopy { 0.0 } else { clutter_m };
                                    let tx_agl = radio.transmitter.height_agl_over(tx_clut);
                                    let rx_agl = target.receiver.height_agl_over(clutter_m);
                                    if tx_agl < tx_clut {
                                        pl += (tx_clut - tx_agl)
                                            * lcc.clutter_attenuation_rate(class_code);
                                    }
                                    if rx_agl < clutter_m {
                                        pl += (clutter_m - rx_agl)
                                            * lcc.clutter_attenuation_rate(class_code);
                                    }
                                }
                                margins_for_loss(
                                    direction.downlink().then_some(pl),
                                    direction.uplink().then_some(pl),
                                )
                            } else {
                                (None, None)
                            }
                        } else {
                            let point_count = target_profile_sample_count(distance_m);
                            let samples =
                                crate::engine::download_tracker::with_download_trigger(
                                    crate::engine::download_tracker::DownloadTrigger::SiteFinder,
                                    || {
                                        if compact_target_area {
                                            sample_profile_with_prepared(
                                                tm, active_terrain, origin.lat, origin.lon,
                                                target.lat, target.lon, point_count, cancel_flag, version,
                                            )
                                        } else {
                                            sample_target_profile_on_demand(
                                                tm, (origin.lat, origin.lon), (target.lat, target.lon),
                                                point_count, || cancel_flag.load(Ordering::Relaxed) == version,
                                            )
                                        }
                                    },
                                );
                            if samples.len() < 2
                                || samples.iter().any(|sample| {
                                    sample.source
                                        == crate::engine::terrain::ElevationSource::Fallback
                                        || !sample.elevation_m.is_finite()
                                })
                            {
                                (None, None)
                            } else {
                                let mut profile: Vec<f64> =
                                    samples.into_iter().map(|s| s.elevation_m).collect();
                                if let Some(elev) = origin.elev_override {
                                    profile[0] = elev;
                                }
                                let ground_start = profile[0];
                                let ground_end = profile[profile.len() - 1];
                                let mut clutter = Vec::new();
                                let mut classes = Vec::new();
                                let mut lc_ok = true;
                                if use_land_cover_clutter {
                                    if let Some(sampled_classes) = sample_land_cover_classes(
                                        lcm,
                                        lc_snapshot,
                                        target_acquisition,
                                        origin.lat,
                                        origin.lon,
                                        target.lat,
                                        target.lon,
                                        profile.len(),
                                        cancel_flag,
                                        version,
                                    ) {
                                        classes = sampled_classes;
                                        if classes.len() == profile.len() && !classes.contains(&0) {
                                            clutter = classes
                                                .iter()
                                                .map(|&c| lcc.clutter_height(c))
                                                .collect();
                                            if origin.on_canopy {
                                                clutter[0] = 0.0;
                                            }
                                            if !complete_model {
                                                for (elev, clut) in profile.iter_mut().zip(&clutter)
                                                {
                                                    *elev += *clut;
                                                }
                                            }
                                        } else {
                                            lc_ok = false;
                                        }
                                    } else {
                                        lc_ok = false;
                                    }
                                }
                                if !lc_ok {
                                    (None, None)
                                } else {
                                    if complete_model && clutter.is_empty() {
                                        clutter.resize(profile.len(), 0.0);
                                        classes.resize(profile.len(), 0);
                                    }
                                    let has_clutter = !clutter.is_empty();
                                    let step_m = distance_m / (profile.len() - 1) as f64;
                                    let tx_clut = if has_clutter { clutter[0] } else { 0.0 };
                                    let rx_clut = if has_clutter {
                                        *clutter.last().unwrap_or(&0.0)
                                    } else {
                                        0.0
                                    };
                                    let tx_agl = radio.transmitter.height_agl_over(tx_clut);
                                    let rx_agl = target.receiver.height_agl_over(rx_clut);
                                    let tx_h_val = (tx_agl - tx_clut).max(1.0);
                                    let rx_h_val = (rx_agl - rx_clut).max(1.0);
                                    let directional_offset = if target_directional[target_index] {
                                        let elevation = crate::graph::models::ray_elevation_deg(
                                            ground_start + tx_agl,
                                            ground_end + rx_agl,
                                            distance_m,
                                        );
                                        let bearing = crate::graph::models::bearing_deg(
                                            origin.lat,
                                            origin.lon,
                                            target.lat,
                                            target.lon,
                                        );
                                        let reverse_bearing = crate::graph::models::bearing_deg(
                                            target.lat,
                                            target.lon,
                                            origin.lat,
                                            origin.lon,
                                        );
                                        radio
                                            .transmitter
                                            .pattern_offset_for_ray_db(bearing, elevation)
                                            + target
                                                .receiver
                                                .pattern_offset_for_ray_db(reverse_bearing, -elevation)
                                    } else {
                                        0.0
                                    };
                                    let mut adjustment = -directional_offset;
                                    if has_clutter && legacy_clutter {
                                        if tx_agl < tx_clut {
                                            adjustment += (tx_clut - tx_agl)
                                                * lcc.clutter_attenuation_rate(classes[0]);
                                        }
                                        if rx_agl < rx_clut {
                                            let rx_class = *classes.last().unwrap_or(&0);
                                            adjustment += (rx_clut - rx_agl)
                                                * lcc.clutter_attenuation_rate(rx_class);
                                        }
                                    }
                                    let endpoints = [(origin.lat, origin.lon), (target.lat, target.lon)];
                                    let terminals = crate::engine::propagation::TerminalContext {
                                        receiver_at_start: false,
                                        endpoints: Some(endpoints),
                                        clutter_profile: has_clutter.then_some(clutter.as_slice()),
                                        tx_height_agl_m: tx_agl,
                                        rx_height_agl_m: rx_agl,
                                        tx_clutter_m: tx_clut,
                                        rx_clutter_m: rx_clut,
                                    };
                                    let forward = direction.downlink().then(|| {
                                        crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                            propagation, frequency_mhz, tx_h_val, rx_h_val, step_m,
                                            &profile, terminals,
                                        ).path_loss_db + adjustment
                                    });
                                    let reverse = direction.uplink().then(|| {
                                        if complete_model {
                                            // Complete P.1812 reverses both profiles and swaps the
                                            // configured terminal coast distances internally.
                                            let reverse_terminals = crate::engine::propagation::TerminalContext {
                                                receiver_at_start: true,
                                                ..terminals
                                            };
                                            crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                                propagation, frequency_mhz, rx_h_val, tx_h_val, step_m,
                                                &profile, reverse_terminals,
                                            ).path_loss_db + adjustment
                                        } else {
                                            profile.reverse();
                                            let reverse_terminals = crate::engine::propagation::TerminalContext {
                                                receiver_at_start: false,
                                                endpoints: Some([endpoints[1], endpoints[0]]),
                                                clutter_profile: None,
                                                tx_height_agl_m: rx_agl,
                                                rx_height_agl_m: tx_agl,
                                                tx_clutter_m: rx_clut,
                                                rx_clutter_m: tx_clut,
                                            };
                                            crate::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                                                propagation, frequency_mhz, rx_h_val, tx_h_val, step_m,
                                                &profile, reverse_terminals,
                                            ).path_loss_db + adjustment
                                        }
                                    });
                                    margins_for_loss(forward, reverse)
                                }
                            }
                        };

                        let margin = match direction {
                            SiteTargetDirection::Downlink => downlink,
                            SiteTargetDirection::Uplink => uplink,
                            SiteTargetDirection::TwoWay => downlink.zip(uplink).map(|(down, up)| down.min(up)),
                        };
                        let scoring_floor = match direction {
                            SiteTargetDirection::Downlink => floor,
                            SiteTargetDirection::Uplink => candidate_floor,
                            SiteTargetDirection::TwoWay => {
                                if downlink.zip(uplink).is_some_and(|(down, up)| down <= up) {
                                    floor
                                } else {
                                    candidate_floor
                                }
                            }
                        };
                        if let Some(margin_db) = margin.filter(|value| value.is_finite()) {
                            if let Some(min_req) = target_config.min_fade_margin_db
                                && margin_db < min_req
                                && count_unavailable == 0
                            {
                                return TargetCandidateOutcome::BelowMinMargin;
                            }
                            if margin_db >= snr_good {
                                count_good += 1;
                            } else if margin_db >= snr_fair {
                                count_fair += 1;
                            } else if margin_db >= snr_marg {
                                count_marg += 1;
                            } else {
                                count_none += 1;
                            }
                            margins[target_index] = Some(margin_db);
                            target_records[target_index] = Some(crate::jobs::TargetPointMargin {
                                target_index,
                                fade_margin_db: Some(margin_db),
                                downlink_margin_db: downlink,
                                uplink_margin_db: uplink,
                                noise_floor_dbm: Some(scoring_floor),
                                distance_m,
                            });
                        } else {
                            count_unavailable += 1;
                            target_records[target_index] = Some(crate::jobs::TargetPointMargin {
                                target_index,
                                fade_margin_db: None,
                                downlink_margin_db: downlink,
                                uplink_margin_db: uplink,
                                noise_floor_dbm: Some(scoring_floor),
                                distance_m,
                            });
                        }
                    }

                    if count_unavailable > 0 {
                        return TargetCandidateOutcome::Unavailable;
                    }
                    let margins: Vec<f64> = margins.into_iter().flatten().collect();
                    let target_records: Vec<crate::jobs::TargetPointMargin> =
                        target_records.into_iter().flatten().collect();
                    if let Some(min_req) = target_config.min_fade_margin_db
                        && margins.iter().any(|&margin| margin < min_req)
                    {
                        return TargetCandidateOutcome::BelowMinMargin;
                    }
                    let raw_score =
                        score_target_margins(&margins, target_config.mode, thresholds_db);
                    TargetCandidateOutcome::Qualified(SiteFinderResult {
                        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                            calculation: None,
                            target_points: Some(crate::jobs::TargetPointsCalculation {
                                mode: target_config.mode,
                                direction,
                                min_fade_margin_db: target_config.min_fade_margin_db,
                                targets: target_records,
                                raw_score,
                            }),
                            diversity: None,
                            evaluated_origin: origin.published(sample_mode, tm, active_terrain),
                        }),
                        lat,
                        lon,
                        score: raw_score as f32,
                        base_score: raw_score as f32,
                        count_good,
                        count_fair,
                        count_marg,
                        count_none,
                        count_unavailable,
                        resolution_m: sf_res,
                    })
                })
                .collect()
        });

        if cancel_flag.load(Ordering::Relaxed) != version {
            return None;
        }
        evaluated += outcomes.len();
        for outcome in outcomes {
            match outcome {
                TargetCandidateOutcome::Qualified(result) => {
                    pending.push(result.clone());
                    all_results.push(result);
                }
                TargetCandidateOutcome::BelowMinMargin => excluded_below_min += 1,
                TargetCandidateOutcome::Unavailable => excluded_unavailable += 1,
            }
        }
        if last_send.elapsed() >= Duration::from_millis(200) || evaluated == total_points {
            send_site_update(
                tx,
                SiteFinderUpdate {
                    refinement_seeds: Vec::new(),
                    snapshot: params
                        .publication
                        .as_deref_mut()
                        .and_then(|view| view.snapshot(&all_results, cancel_flag, version)),
                    assumptions: None,
                    results: std::mem::take(&mut pending),
                    evaluated_cells: evaluated,
                    total_cells: total_points,
                    is_finished: false,
                    phase: None,
                },
            );
            wake.notify();
            last_send = Instant::now();
        }
    }

    Some(TargetPointsScanOutcome {
        results: all_results,
        excluded_below_min,
        excluded_unavailable,
    })
}
