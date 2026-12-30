//! Approximate network candidate screening; never changes propagation heights.

use crate::engine::landcover::{LandCoverClass, LandCoverConfig, LandCoverManager};
use crate::engine::link_budget::{FREE_SPACE_GATE_MARGIN_DB, free_space_link_ceiling_db};
use crate::engine::propagation::{ItmClimate, PropagationModel, PropagationSettings};
use crate::engine::terrain::{
    CachedMinElevationIndex, ElevationSample, ElevationSource, GeoPoint, RasterBounds,
    TerrainBatchRequest, TerrainManager, TerrainReadError, profile_coordinate,
};
use crate::graph::models::{HeightReference, NodeId, ResolvedNodeProfile};
use rayon::prelude::*;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Upper bound on modeled/measured obstruction height over bare ground
/// (`class_aware_surface_height` clamps to 150 m).
const MAX_CLASSED_SURFACE_HEIGHT_M: f64 = 150.0;
/// Effective Earth radius used by `crate::engine::p1812` (k = 4/3, rounded).
const P1812_EFFECTIVE_EARTH_RADIUS_M: f64 = 8_500_000.0;
/// Cushion (dB) below the smooth-Earth/knife-edge + troposcatter excess-loss lower bound
/// to absorb ITM's linear `adiff`/`ascat` extrapolation, terrain-roughness `afo`, and `z1sq1`.
const ITM_HORIZON_MARGIN_DB: f64 = 6.0;
/// Cushion (dB) for `ItuRP1812` rounding slack.
const P1812_HORIZON_MARGIN_DB: f64 = 0.5;
/// Below Dead Sea shore elevation (m), used as conservative floor when an endpoint lies
/// below sea level and no certified local floor is cached.
const BELOW_SEA_LEVEL_FALLBACK_FLOOR_M: f64 = -430.5;

/// Use identical terrain spacing for LiDAR screening and the final link solve.
pub(super) fn profile_points(distance_m: f64) -> usize {
    ((distance_m / 30.0).ceil() as usize).clamp(10, 600)
}

/// Clutter cannot improve the bare-earth result at fixed antenna elevations.
/// Missing terrain and unresolved surface mounts must still reach preparation.
pub(super) fn keeps_lidar_pair(
    settings: &PropagationSettings,
    src: &ResolvedNodeProfile,
    dst: &ResolvedNodeProfile,
    frequency_mhz: f64,
    distance_m: f64,
    samples: &[ElevationSample],
    threshold_db: f64,
) -> bool {
    if src.antenna_height_reference != HeightReference::Ground
        || dst.antenna_height_reference != HeightReference::Ground
        || !distance_m.is_finite()
        || distance_m <= 0.0
        || samples.iter().any(|sample| {
            sample.source == ElevationSource::Fallback || !sample.elevation_m.is_finite()
        })
    {
        return true;
    }
    let mut bare: Vec<_> = samples.iter().map(|sample| sample.elevation_m).collect();
    let step_m = distance_m / (bare.len().max(2) - 1) as f64;
    let survives = |a: &ResolvedNodeProfile, b: &ResolvedNodeProfile, profile: &[f64]| {
        let budget =
            a.prediction_dbm() + b.antenna_gain_dbi - b.system_loss_db - b.rx_sensitivity_dbm;
        crate::engine::itm_dsm::pair_survives_bare_terrain_with_settings(
            settings,
            frequency_mhz,
            a.antenna_height_agl,
            b.antenna_height_agl,
            step_m,
            profile,
            budget,
            threshold_db,
        )
    };
    if survives(src, dst, &bare) {
        return true;
    }
    bare.reverse();
    survives(dst, src, &bare)
}

#[derive(Clone, Copy, Debug)]
struct EndpointElevation {
    ground_m: f64,
    antenna_agl_ub_m: f64,
}

fn itm_climate_curves(climate: ItmClimate) -> Option<(f64, f64, f64, f64, f64)> {
    // Exact constants from `cpp/ntia_itm.cpp` lines 533-537 (`bv1`, `bv2`, `xv1`, `xv2`, `xv3`).
    match climate {
        ItmClimate::Equatorial => Some((-9.67, 12.7, 144.9e3, 190.3e3, 133.8e3)),
        ItmClimate::ContinentalSubtropical => Some((-0.62, 9.19, 228.9e3, 205.2e3, 143.6e3)),
        ItmClimate::MaritimeSubtropical => Some((1.26, 15.5, 262.6e3, 185.2e3, 99.8e3)),
        ItmClimate::Desert => Some((-9.21, 9.05, 84.1e3, 101.1e3, 98.6e3)),
        ItmClimate::ContinentalTemperate => Some((-0.62, 9.19, 228.9e3, 205.2e3, 143.6e3)),
        ItmClimate::MaritimeTemperateLand => Some((-0.39, 2.86, 141.7e3, 315.9e3, 167.4e3)),
        ItmClimate::MaritimeTemperateSea => None,
    }
}

fn itm_curve(c1: f64, c2: f64, x1: f64, x2: f64, x3: f64, de: f64) -> f64 {
    let ratio2 = (de / x1).powi(2);
    (c1 + c2 / (1.0 + ((de - x2) / x3).powi(2))) * ratio2 / (1.0 + ratio2)
}

/// Conservative upper bound on ITM's median-deviation subtraction `vmd(de)` (see
/// `cpp/ntia_itm.cpp` lines 610-618). When positive, `avar` subtracts `vmd` from `aref`.
fn itm_vmd_upper_bound_db(climate: ItmClimate, freq_mhz: f64, distance_m: f64) -> Option<f64> {
    let (c1, c2, x1, x2, x3) = itm_climate_curves(climate)?;
    let wn = freq_mhz / 47.7;
    if !(wn > 0.0 && wn.is_finite()) {
        return None;
    }
    // `dexa >= (575.7e12 / wn)^(1/3)` (omitting nonnegative `sqrt(18e6 * he)` terms),
    // which maximizes `de` on `[0, de_max]`.
    let dexa_min = (575.7e12 / wn).cbrt();
    let de_max = if distance_m < dexa_min {
        130e3 * distance_m / dexa_min
    } else {
        130e3 + distance_m - dexa_min
    };
    if !de_max.is_finite() || de_max < 0.0 {
        return None;
    }
    let mut max_vmd = 0.0_f64;
    for step in 0..=8 {
        let de = de_max * (step as f64 / 8.0);
        max_vmd = max_vmd.max(itm_curve(c1, c2, x1, x2, x3, de));
    }
    if x2 > 0.0 && x2 < de_max {
        max_vmd = max_vmd.max(itm_curve(c1, c2, x1, x2, x3, x2));
    }
    Some(max_vmd)
}

fn itm_gme_min(surface_refractivity_n: f64, z_floor_m: f64) -> Option<f64> {
    const GMA: f64 = 157e-9;
    if !surface_refractivity_n.is_finite() || !z_floor_m.is_finite() {
        return None;
    }
    let ens_max = (surface_refractivity_n * (-z_floor_m / 9460.0).exp()).min(450.0);
    let gme = GMA * (1.0 - 0.04665 * (ens_max / 179.3).exp());
    (gme > 0.0 && gme.is_finite()).then_some(gme)
}

fn horizon_arc_m(effective_earth_radius_m: f64, height_above_floor_m: f64) -> Option<f64> {
    if !effective_earth_radius_m.is_finite()
        || effective_earth_radius_m <= 0.0
        || !height_above_floor_m.is_finite()
        || height_above_floor_m < 0.0
    {
        return None;
    }
    let ratio = (effective_earth_radius_m / (effective_earth_radius_m + height_above_floor_m))
        .clamp(-1.0, 1.0);
    let arc = effective_earth_radius_m * ratio.acos();
    arc.is_finite().then_some(arc)
}

fn knife_edge_loss_db(v: f64) -> f64 {
    if !v.is_finite() || v <= -0.78 {
        0.0
    } else {
        6.9 + 20.0 * (((v - 0.1).powi(2) + 1.0).sqrt() + v - 0.1).log10()
    }
}

/// Lower bound on single knife-edge diffraction loss over a curved Earth whose interior
/// terrain is everywhere `>= 0` relative to the floor (`h_a, h_b >= 0` above that floor).
fn discrete_earth_bulge_knife_edge_lb_db(
    freq_mhz: f64,
    effective_earth_radius_m: f64,
    h_a_m: f64,
    h_b_m: f64,
    distance_m: f64,
) -> f64 {
    let num_pts = profile_points(distance_m);
    if num_pts <= 2 || !(distance_m > 0.0 && distance_m.is_finite()) {
        return 0.0;
    }
    let step_m = distance_m / (num_pts - 1) as f64;
    let wavelength_m = 299.792_458 / freq_mhz.max(1.0);
    let d1_star = (0.5 * distance_m - effective_earth_radius_m * (h_b_m - h_a_m) / distance_m)
        .clamp(step_m, distance_m - step_m);
    let i_star = (d1_star / step_m).round() as usize;
    let last_interior = num_pts - 2;
    let candidates = [
        1,
        last_interior,
        num_pts / 2,
        i_star.saturating_sub(1).clamp(1, last_interior),
        i_star.clamp(1, last_interior),
        (i_star + 1).clamp(1, last_interior),
    ];
    let mut max_v = f64::NEG_INFINITY;
    for idx in candidates {
        let d1 = step_m * idx as f64;
        let d2 = distance_m - d1;
        let ray_height = h_a_m + (h_b_m - h_a_m) * d1 / distance_m;
        let earth_bulge = d1 * d2 / (2.0 * effective_earth_radius_m);
        let clearance = earth_bulge - ray_height;
        let v = clearance * (2.0 * distance_m / (wavelength_m * d1.max(1.0) * d2.max(1.0))).sqrt();
        max_v = max_v.max(v);
    }
    knife_edge_loss_db(max_v)
}

fn itm_ahd(td: f64) -> f64 {
    let (a, b, c) = if td <= 10e3 {
        (133.4, 0.332e-3, -4.343)
    } else if td <= 70e3 {
        (104.6, 0.212e-3, -1.086)
    } else {
        (71.8, 0.157e-3, 2.171)
    };
    a + b * td + c * td.ln()
}

fn itm_troposcatter_lower_bound_db(
    freq_mhz: f64,
    surface_refractivity_n: f64,
    z_floor_m: f64,
    theta_min: f64,
    distance_m: f64,
) -> f64 {
    let td = theta_min * distance_m;
    let wn = freq_mhz / 47.7;
    if !(td > 0.0 && td.is_finite() && wn > 0.0 && theta_min > 0.0) {
        return f64::INFINITY;
    }
    let ens_max = (surface_refractivity_n * (-z_floor_m / 9460.0).exp()).min(450.0);
    // `h0 >= 0` in `cpp/ntia_itm.cpp:264`; omitting it is conservative.
    let val = itm_ahd(td) + 4.343 * (47.7 * wn * theta_min.powi(4)).ln()
        - 0.1 * (ens_max - 301.0).max(0.0);
    if val.is_finite() { val } else { f64::INFINITY }
}

/// Owned by one LinkSolve worker. Endpoint reads are lazy or parallel pre-warmed
/// after FSPL and scope filtering, and their results (including unknowns) are
/// retained for the run.
pub(crate) struct ProtoLinkGate<'a> {
    terrain: &'a TerrainManager,
    land_cover: &'a LandCoverManager,
    clutter: &'a LandCoverConfig,
    settings: &'a PropagationSettings,
    frequency_mhz: f64,
    snr_marginal_db: f64,
    cancel: &'a AtomicBool,
    configuration_revision: u64,
    local_revision: u64,
    land_cover_revision: u64,
    endpoints: HashMap<NodeId, Option<EndpointElevation>>,
    min_index: CachedMinElevationIndex<'a>,
}

impl<'a> ProtoLinkGate<'a> {
    pub(crate) fn new(
        terrain: &'a TerrainManager,
        land_cover: &'a LandCoverManager,
        clutter: &'a LandCoverConfig,
        settings: &'a PropagationSettings,
        frequency_mhz: f64,
        snr_marginal_db: f64,
        cancel: &'a AtomicBool,
    ) -> Self {
        Self {
            terrain,
            land_cover,
            clutter,
            settings,
            frequency_mhz,
            snr_marginal_db,
            cancel,
            configuration_revision: terrain.configuration_revision(),
            local_revision: terrain.local_source_store().revision(),
            land_cover_revision: land_cover.worldcover_configuration_revision(),
            endpoints: HashMap::new(),
            min_index: terrain.cached_min_elevation_index(),
        }
    }

    pub(super) fn enabled(&self) -> bool {
        match self.settings.model {
            PropagationModel::ItmLongleyRice => {
                (20.0..=20_000.0).contains(&self.frequency_mhz)
                    && self.settings.itm.validate().is_ok()
                    && self.settings.itm.confidence_percent >= 50.0
                    && self.settings.itm.reliability_percent >= 50.0
                    && self.settings.itm.climate != ItmClimate::MaritimeTemperateSea
            }
            PropagationModel::ItuRP1812 => {
                self.frequency_mhz.is_finite() && self.frequency_mhz > 0.0
            }
            PropagationModel::ItuRP1812Complete => false,
        }
    }

    pub(super) fn endpoints_checked(&self) -> usize {
        self.endpoints.len()
    }

    fn stable(&self) -> bool {
        self.configuration_revision.is_multiple_of(2)
            && self.configuration_revision == self.terrain.configuration_revision()
            && self.local_revision == self.terrain.local_source_store().revision()
    }

    fn uses_categorical_surface_mounts(&self) -> bool {
        self.clutter.enabled
            && !(self.settings.model == PropagationModel::ItmLongleyRice
                && (self.settings.itm_dsm.enabled()
                    || self.settings.itm_dsm.coarse_global_obstruction))
    }

    fn stable_mounts(&self, src: &ResolvedNodeProfile, dst: &ResolvedNodeProfile) -> bool {
        (src.antenna_height_reference == HeightReference::Ground
            && dst.antenna_height_reference == HeightReference::Ground)
            || !self.uses_categorical_surface_mounts()
            || (self.land_cover_revision.is_multiple_of(2)
                && self.land_cover_revision == self.land_cover.worldcover_configuration_revision())
    }

    fn resolve_surface_upper_bound(&self, node: &ResolvedNodeProfile) -> Option<f64> {
        match node.antenna_height_reference {
            HeightReference::Ground => Some(0.0),
            HeightReference::Surface => {
                let max_cat = self.clutter.max_clutter_height()?;
                if self.settings.model == PropagationModel::ItmLongleyRice
                    && (self.settings.itm_dsm.enabled()
                        || self.settings.itm_dsm.coarse_global_obstruction)
                {
                    return Some(MAX_CLASSED_SURFACE_HEIGHT_M.max(max_cat));
                }
                if !self.clutter.enabled {
                    return Some(0.0);
                }
                // Match actual corridor sampling: a cached NLCD tile has priority
                // even if the noise pass evicted it from RAM.
                let class = self
                    .land_cover
                    .generate_class_profile_cached_worker(
                        node.lat, node.lon, node.lat, node.lon, 1, None, 0,
                    )
                    .first()
                    .copied()
                    .unwrap_or(0);
                if LandCoverClass::from_value(class) == LandCoverClass::NoData {
                    return Some(max_cat);
                }
                let height = self.clutter.clutter_height(class);
                height.is_finite().then(|| height.max(0.0))
            }
        }
    }

    fn resolve_endpoint(
        &self,
        session: Option<&mut TerrainBatchRequest>,
        node: &ResolvedNodeProfile,
    ) -> Option<EndpointElevation> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let surface_ub = self.resolve_surface_upper_bound(node)?;
        let antenna_agl_ub_m = node.height_agl_over(surface_ub);
        if !antenna_agl_ub_m.is_finite() || antenna_agl_ub_m < 0.0 {
            return None;
        }
        // Cover decoding may have blocked; do not start terrain I/O after
        // cancellation arrived while resolving the mounting surface.
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        let active = || !self.cancel.load(Ordering::Relaxed);
        let sample = if let Some(session) = session {
            let point = GeoPoint {
                lat: node.lat,
                lon: node.lon,
            };
            match session.sample_point(point, &active) {
                Ok(sample) => ElevationSample {
                    elevation_m: sample.elevation_m.unwrap_or(f64::NAN),
                    source: sample.source,
                },
                Err(TerrainReadError::Canceled) => return None,
                Err(_) => self
                    .terrain
                    .get_elevation_sample_blocking(node.lat, node.lon),
            }
        } else {
            self.terrain
                .get_elevation_sample_blocking(node.lat, node.lon)
        };
        if self.cancel.load(Ordering::Relaxed)
            || sample.source == ElevationSource::Fallback
            || !sample.elevation_m.is_finite()
            || !self.stable()
        {
            return None;
        }
        Some(EndpointElevation {
            ground_m: sample.elevation_m,
            antenna_agl_ub_m,
        })
    }

    /// Pre-resolves participating endpoint elevations in parallel using bounded
    /// per-thread terrain sessions and cancellation checks.
    pub(super) fn prewarm_endpoints(
        &mut self,
        nodes: &[ResolvedNodeProfile],
        indices: &[usize],
        report: impl Fn(usize, usize) + Sync,
    ) {
        if !self.enabled()
            || !self.stable()
            || indices.is_empty()
            || self.cancel.load(Ordering::Relaxed)
        {
            return;
        }
        let mut seen = HashSet::new();
        let pending: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&idx| {
                nodes.get(idx).is_some_and(|node| {
                    !self.endpoints.contains_key(&node.id) && seen.insert(node.id)
                })
            })
            .collect();
        if pending.is_empty() {
            return;
        }
        let total = pending.len();
        let done = AtomicUsize::new(0);
        let active = || !self.cancel.load(Ordering::Relaxed);
        let policy = crate::engine::download_tracker::current_download_policy();
        let task_cancel = crate::engine::download_tracker::current_task_cancellation();
        let resolve_one = |session: &mut Option<TerrainBatchRequest>, idx: usize| {
            if !active() {
                return None;
            }
            let node = &nodes[idx];
            let _context = crate::engine::download_tracker::set_download_context(
                crate::engine::download_tracker::DownloadContext::node_coverage(node),
            );
            let mut run = || {
                crate::engine::download_tracker::with_download_policy(policy, || {
                    self.resolve_endpoint(session.as_mut(), node)
                })
            };
            let result = if let Some(flag) = &task_cancel {
                crate::engine::download_tracker::with_task_cancellation(flag.clone(), run)
            } else {
                run()
            };
            if !active() {
                return None;
            }
            let count = done.fetch_add(1, Ordering::Relaxed) + 1;
            report(count, total);
            Some((node.id, result))
        };
        let resolved: Vec<_> = if crate::engine::terrain::is_main_thread() {
            let mut session = self.terrain.profile_session(&active).ok();
            pending
                .iter()
                .filter_map(|&idx| resolve_one(&mut session, idx))
                .collect()
        } else {
            pending
                .par_iter()
                .with_min_len(2)
                .map_init(
                    || self.terrain.profile_session(&active).ok(),
                    |session, &idx| resolve_one(session, idx),
                )
                .flatten()
                .collect()
        };
        if active() {
            for (id, value) in resolved {
                self.endpoints.insert(id, value);
            }
        }
    }

    fn endpoint_elevation(&mut self, node: &ResolvedNodeProfile) -> Option<EndpointElevation> {
        if self.cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(ep) = self.endpoints.get(&node.id) {
            return *ep;
        }
        let ep = self.resolve_endpoint(None, node);
        if !self.cancel.load(Ordering::Relaxed) {
            self.endpoints.insert(node.id, ep);
        }
        ep
    }

    fn corridor_floor_m(
        &self,
        src: &ResolvedNodeProfile,
        src_ground_m: f64,
        dst: &ResolvedNodeProfile,
        dst_ground_m: f64,
        distance_m: f64,
    ) -> f64 {
        if src.lat.is_finite()
            && src.lon.is_finite()
            && dst.lat.is_finite()
            && dst.lon.is_finite()
            && (src.lon - dst.lon).abs() <= 10.0
            && src.lat.abs() <= 75.0
            && dst.lat.abs() <= 75.0
        {
            let pad_deg = 0.05_f64
                .max((distance_m / 6_371_000.0).powi(2) * (180.0 / std::f64::consts::PI) * 2.0);
            let bounds = RasterBounds {
                west: (src.lon.min(dst.lon) - pad_deg).max(-180.0),
                east: (src.lon.max(dst.lon) + pad_deg).min(180.0),
                south: (src.lat.min(dst.lat) - pad_deg).max(-75.0),
                north: (src.lat.max(dst.lat) + pad_deg).min(75.0),
            };
            if let Some(z_min) = self.min_index.min_in_bounds(bounds) {
                return z_min.min(src_ground_m).min(dst_ground_m);
            }
        }
        if src_ground_m >= 0.0 && dst_ground_m >= 0.0 {
            0.0
        } else {
            src_ground_m
                .min(dst_ground_m)
                .min(BELOW_SEA_LEVEL_FALLBACK_FLOOR_M)
        }
    }

    fn keeps_pair_with_endpoints(
        &self,
        src: &ResolvedNodeProfile,
        src_ep: EndpointElevation,
        dst: &ResolvedNodeProfile,
        dst_ep: EndpointElevation,
        distance_m: f64,
    ) -> bool {
        if !self.snr_marginal_db.is_finite() || distance_m <= 0.0 {
            return true;
        }
        let z_floor = self.corridor_floor_m(src, src_ep.ground_m, dst, dst_ep.ground_m, distance_m);
        let h_a_base = (src_ep.ground_m - z_floor).max(0.0);
        let h_b_base = (dst_ep.ground_m - z_floor).max(0.0);

        let num_pts = profile_points(distance_m);
        let probe_wall =
            |src_asl: f64, dst_asl: f64, r_eff: f64, freq_mhz: f64, gme_min: f64| -> (f64, f64) {
                if num_pts <= 2 {
                    return (f64::NEG_INFINITY, 0.0);
                }
                let step_m = distance_m / (num_pts - 1) as f64;
                let wavelength_m = 299.792_458 / freq_mhz.max(1.0);
                let stride = (num_pts / 64).max(1);
                let src_pt = GeoPoint {
                    lat: src.lat,
                    lon: src.lon,
                };
                let dst_pt = GeoPoint {
                    lat: dst.lat,
                    lon: dst.lon,
                };
                let mut max_v = f64::NEG_INFINITY;
                let mut max_theta = 0.0_f64;
                for idx in (1..num_pts - 1).step_by(stride) {
                    let t = idx as f64 / (num_pts - 1) as f64;
                    let pt = profile_coordinate(src_pt, dst_pt, t);
                    let Some(z_lb) = self.min_index.point_lower_bound_m(pt.lat, pt.lon) else {
                        continue;
                    };
                    let d1 = step_m * idx as f64;
                    let d2 = distance_m - d1;
                    let ray_height = src_asl + (dst_asl - src_asl) * d1 / distance_m;
                    let bulge = d1 * d2 / (2.0 * r_eff);
                    let clearance = z_lb + bulge - ray_height;
                    let v = clearance
                        * (2.0 * distance_m / (wavelength_m * d1.max(1.0) * d2.max(1.0))).sqrt();
                    max_v = max_v.max(v);
                    if clearance > 0.0 {
                        let theta = (z_lb - src_asl) / d1
                            + (z_lb - dst_asl) / d2
                            + 0.5 * distance_m * gme_min;
                        max_theta = max_theta.max(theta);
                    }
                }
                (max_v, max_theta)
            };

        match self.settings.model {
            PropagationModel::ItuRP1812 => {
                let freq = self.frequency_mhz.clamp(30.0, 6_000.0);
                let h_a = h_a_base + src_ep.antenna_agl_ub_m.max(1.0);
                let h_b = h_b_base + dst_ep.antenna_agl_ub_m.max(1.0);
                let smooth_diff_lb = discrete_earth_bulge_knife_edge_lb_db(
                    freq,
                    P1812_EFFECTIVE_EARTH_RADIUS_M,
                    h_a,
                    h_b,
                    distance_m,
                );
                let src_asl = src_ep.ground_m + src_ep.antenna_agl_ub_m.max(1.0);
                let dst_asl = dst_ep.ground_m + dst_ep.antenna_agl_ub_m.max(1.0);
                let (wall_v, _) = probe_wall(
                    src_asl,
                    dst_asl,
                    P1812_EFFECTIVE_EARTH_RADIUS_M,
                    freq,
                    1.0 / P1812_EFFECTIVE_EARTH_RADIUS_M,
                );
                let diff_lb = smooth_diff_lb.max(knife_edge_loss_db(wall_v));
                let fspl_p1812 =
                    32.44 + 20.0 * freq.log10() + 20.0 * (distance_m / 1_000.0).max(0.001).log10();
                let budget_ab = src.prediction_dbm() + dst.antenna_gain_dbi
                    - dst.system_loss_db
                    - dst.rx_sensitivity_dbm;
                let budget_ba = dst.prediction_dbm() + src.antenna_gain_dbi
                    - src.system_loss_db
                    - src.rx_sensitivity_dbm;
                let budget_max = budget_ab.max(budget_ba);
                if !budget_max.is_finite() {
                    return true;
                }
                budget_max - (fspl_p1812 + diff_lb)
                    >= self.snr_marginal_db - P1812_HORIZON_MARGIN_DB
            }
            PropagationModel::ItmLongleyRice => {
                let fspl_ceiling =
                    free_space_link_ceiling_db(src, dst, self.frequency_mhz, distance_m).max(
                        free_space_link_ceiling_db(dst, src, self.frequency_mhz, distance_m),
                    );
                if !fspl_ceiling.is_finite() {
                    return true;
                }
                let Some(gme_min) = itm_gme_min(self.settings.itm.surface_refractivity_n, z_floor)
                else {
                    return true;
                };
                let r_eff = 1.0 / gme_min;
                let h_a = h_a_base + src_ep.antenna_agl_ub_m;
                let h_b = h_b_base + dst_ep.antenna_agl_ub_m;
                let Some(d_ha) = horizon_arc_m(r_eff, h_a) else {
                    return true;
                };
                let Some(d_hb) = horizon_arc_m(r_eff, h_b) else {
                    return true;
                };
                let d_hor = d_ha + d_hb;
                let beyond_horizon = distance_m > d_hor;
                let smooth_theta_min = if beyond_horizon {
                    (distance_m - d_hor) * gme_min
                } else {
                    0.0
                };
                let smooth_diff_lb = if beyond_horizon {
                    discrete_earth_bulge_knife_edge_lb_db(
                        self.frequency_mhz,
                        r_eff,
                        h_a,
                        h_b,
                        distance_m,
                    )
                } else {
                    0.0
                };
                let src_asl = src_ep.ground_m + src_ep.antenna_agl_ub_m;
                let dst_asl = dst_ep.ground_m + dst_ep.antenna_agl_ub_m;
                let (wall_v, wall_theta) =
                    probe_wall(src_asl, dst_asl, r_eff, self.frequency_mhz, gme_min);
                let has_wall = wall_v > 0.0 && wall_theta > 0.0;
                if !beyond_horizon && !has_wall {
                    return true;
                }
                let theta_min = smooth_theta_min.max(wall_theta);
                let alos_scale = if distance_m >= d_hor {
                    1.0
                } else {
                    (0.375 * distance_m / (d_hor - 0.625 * distance_m).max(1.0)).clamp(0.0, 1.0)
                };
                let diff_lb = smooth_diff_lb.max(knife_edge_loss_db(wall_v) * alos_scale);
                let tropo_lb = itm_troposcatter_lower_bound_db(
                    self.frequency_mhz,
                    self.settings.itm.surface_refractivity_n,
                    z_floor,
                    theta_min,
                    distance_m,
                );
                let Some(vmd_ub) = itm_vmd_upper_bound_db(
                    self.settings.itm.climate,
                    self.frequency_mhz,
                    distance_m,
                ) else {
                    return true;
                };
                let excess_lb = (diff_lb.min(tropo_lb) - vmd_ub - ITM_HORIZON_MARGIN_DB).max(0.0);
                fspl_ceiling - excess_lb >= self.snr_marginal_db - FREE_SPACE_GATE_MARGIN_DB
            }
            PropagationModel::ItuRP1812Complete => true,
        }
    }

    pub(crate) fn keeps_pair(
        &mut self,
        src: &ResolvedNodeProfile,
        dst: &ResolvedNodeProfile,
        distance_m: f64,
    ) -> bool {
        if !self.enabled()
            || !self.stable()
            || !self.stable_mounts(src, dst)
            || !distance_m.is_finite()
            || distance_m < 0.0
        {
            return true;
        }
        let Some(src_ep) = self.endpoint_elevation(src) else {
            return true;
        };
        let Some(dst_ep) = self.endpoint_elevation(dst) else {
            return true;
        };
        // Recheck after blocking reads so a changed source generation cannot
        // prune with elevations from an earlier configuration.
        !self.stable()
            || !self.stable_mounts(src, dst)
            || self.cancel.load(Ordering::Relaxed)
            || self.keeps_pair_with_endpoints(src, src_ep, dst, dst_ep, distance_m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_node(id: NodeId, agl_m: f64) -> ResolvedNodeProfile {
        let mut node = crate::graph::models::NodeProfile::default().resolve(None);
        node.id = id;
        node.lat = 47.5;
        node.lon = -122.5;
        node.antenna_height_reference = HeightReference::Ground;
        node.antenna_height_agl = agl_m;
        node.tx_power_dbm = 30.0;
        node.antenna_gain_dbi = 6.0;
        node.system_loss_db = 0.0;
        node.rx_sensitivity_dbm = -110.0;
        node
    }

    fn adversarial_profile(shape: usize, n: usize, z_floor: f64, ha: f64, hb: f64) -> Vec<f64> {
        let mut pfl = vec![z_floor; n];
        match shape {
            0 => {}
            1 => pfl[n / 2] = z_floor + 300.0,
            2 => pfl[n / 4] = z_floor + 1200.0,
            3 => pfl[(3 * n) / 4] = z_floor + 2500.0,
            4 => {
                pfl[n / 3] = z_floor + 800.0;
                pfl[(2 * n) / 3] = z_floor + 800.0;
            }
            5 => {
                for (i, z) in pfl.iter_mut().enumerate() {
                    *z = z_floor + 1000.0 * (i as f64 / (n - 1) as f64);
                }
            }
            6 => {
                for (i, z) in pfl.iter_mut().enumerate() {
                    *z = z_floor + if i % 4 < 2 { 0.0 } else { 200.0 };
                }
            }
            _ => unreachable!(),
        }
        pfl[0] = z_floor + ha;
        pfl[n - 1] = z_floor + hb;
        pfl
    }

    struct ItmCase<'a> {
        settings: &'a PropagationSettings,
        freq_mhz: f64,
        z_floor: f64,
        h_a_ground: f64,
        h_b_ground: f64,
        agl_a: f64,
        agl_b: f64,
        distance_m: f64,
        profile: &'a [f64],
    }

    fn check_itm_case(case: ItmCase<'_>) {
        let ItmCase {
            settings,
            freq_mhz,
            z_floor,
            h_a_ground,
            h_b_ground,
            agl_a,
            agl_b,
            distance_m,
            profile,
        } = case;
        let step_m = distance_m / (profile.len() - 1) as f64;
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            settings, freq_mhz, agl_a, agl_b, step_m, profile,
        )
        .path_loss_db;
        let fspl = 32.44 + 20.0 * freq_mhz.log10() + 20.0 * (distance_m / 1_000.0).log10();
        let actual_excess = loss - fspl;

        let gme_min = itm_gme_min(settings.itm.surface_refractivity_n, z_floor).unwrap();
        let r_eff = 1.0 / gme_min;
        let h_a = h_a_ground + agl_a;
        let h_b = h_b_ground + agl_b;
        let d_ha = horizon_arc_m(r_eff, h_a).unwrap();
        let d_hb = horizon_arc_m(r_eff, h_b).unwrap();
        if distance_m <= d_ha + d_hb {
            return;
        }
        let theta_min = (distance_m - (d_ha + d_hb)) * gme_min;
        let diff_lb = discrete_earth_bulge_knife_edge_lb_db(freq_mhz, r_eff, h_a, h_b, distance_m);
        let tropo_lb = itm_troposcatter_lower_bound_db(
            freq_mhz,
            settings.itm.surface_refractivity_n,
            z_floor,
            theta_min,
            distance_m,
        );
        let vmd_ub = itm_vmd_upper_bound_db(settings.itm.climate, freq_mhz, distance_m).unwrap();
        let excess_lb = (diff_lb.min(tropo_lb) - vmd_ub - ITM_HORIZON_MARGIN_DB).max(0.0);
        assert!(
            excess_lb <= actual_excess + FREE_SPACE_GATE_MARGIN_DB,
            "FALSE TRIM RISK: freq={freq_mhz} z_floor={z_floor} h=({h_a},{h_b}) d={distance_m} \
             climate={:?} pol={:?} n0={} conf={} rel={} -> excess_lb={excess_lb:.2} dB > \
             actual_excess+margin={:.2} dB (diff_lb={diff_lb:.2}, tropo_lb={tropo_lb:.2}, vmd_ub={vmd_ub:.2})",
            settings.itm.climate,
            settings.itm.polarization,
            settings.itm.surface_refractivity_n,
            settings.itm.confidence_percent,
            settings.itm.reliability_percent,
            actual_excess + FREE_SPACE_GATE_MARGIN_DB,
        );
    }

    #[test]
    fn itm_horizon_gate_never_false_trims_adversarial_profiles() {
        let settings = PropagationSettings::default();
        let freqs = [20.0, 50.0, 144.0, 433.0, 915.0, 2400.0, 5800.0, 20000.0];
        let heights = [
            (2.0, 2.0),
            (10.0, 10.0),
            (10.0, 200.0),
            (60.0, 60.0),
            (500.0, 10.0),
            (1500.0, 1500.0),
        ];
        let floors = [0.0, 1600.0, -80.0];
        for &freq in &freqs {
            for &(ha, hb) in &heights {
                for &z_floor in &floors {
                    let gme = itm_gme_min(settings.itm.surface_refractivity_n, z_floor).unwrap();
                    let r_eff = 1.0 / gme;
                    let d_mut =
                        horizon_arc_m(r_eff, ha).unwrap() + horizon_arc_m(r_eff, hb).unwrap();
                    for &mult in &[1.05, 1.25, 1.6, 2.2, 3.5] {
                        let d = (d_mut * mult).clamp(1_500.0, 600_000.0);
                        let n = profile_points(d);
                        for shape in 0..=6 {
                            let pfl = adversarial_profile(shape, n, z_floor, 0.0, 0.0);
                            check_itm_case(ItmCase {
                                settings: &settings,
                                freq_mhz: freq,
                                z_floor,
                                h_a_ground: 0.0,
                                h_b_ground: 0.0,
                                agl_a: ha,
                                agl_b: hb,
                                distance_m: d,
                                profile: &pfl,
                            });
                        }
                        let asym_pfl = adversarial_profile(0, n, z_floor, 400.0, 0.0);
                        check_itm_case(ItmCase {
                            settings: &settings,
                            freq_mhz: freq,
                            z_floor,
                            h_a_ground: 400.0,
                            h_b_ground: 0.0,
                            agl_a: ha,
                            agl_b: hb,
                            distance_m: d,
                            profile: &asym_pfl,
                        });
                    }
                }
            }
        }
    }

    #[test]
    fn itm_non_legacy_settings_never_false_trim() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let cancel = AtomicBool::new(false);

        for (conf, rel, expected) in [
            (10.0, 50.0, false),
            (50.0, 10.0, false),
            (50.0, 50.0, true),
            (90.0, 90.0, true),
            (99.0, 99.0, true),
        ] {
            let mut s = PropagationSettings::default();
            s.itm.confidence_percent = conf;
            s.itm.reliability_percent = rel;
            let gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &s, 915.0, 0.0, &cancel);
            assert_eq!(gate.enabled(), expected, "conf={conf} rel={rel}");
        }

        let mut sea = PropagationSettings::default();
        sea.itm.climate = ItmClimate::MaritimeTemperateSea;
        assert!(
            !ProtoLinkGate::new(&terrain, &cover, &clutter, &sea, 915.0, 0.0, &cancel).enabled()
        );

        let climates = [
            ItmClimate::Equatorial,
            ItmClimate::ContinentalSubtropical,
            ItmClimate::MaritimeSubtropical,
            ItmClimate::Desert,
            ItmClimate::ContinentalTemperate,
            ItmClimate::MaritimeTemperateLand,
        ];
        for climate in climates {
            for &n0 in &[250.0, 301.0, 360.0, 400.0] {
                for pol in [
                    crate::engine::propagation::ItmPolarization::Horizontal,
                    crate::engine::propagation::ItmPolarization::Vertical,
                ] {
                    for &(eps, sgm) in &[(81.0, 5.0), (3.0, 0.0001)] {
                        for &(conf, rel) in &[(50.0, 50.0), (90.0, 90.0), (99.0, 99.0)] {
                            let mut s = PropagationSettings::default();
                            s.itm.climate = climate;
                            s.itm.surface_refractivity_n = n0;
                            s.itm.polarization = pol;
                            s.itm.dielectric_constant = eps;
                            s.itm.conductivity_s_per_m = sgm;
                            s.itm.confidence_percent = conf;
                            s.itm.reliability_percent = rel;
                            for &freq in &[50.0, 144.0, 915.0, 5800.0] {
                                for &d in &[45_000.0, 120_000.0, 280_000.0] {
                                    let n = profile_points(d);
                                    let pfl = adversarial_profile(0, n, 0.0, 0.0, 0.0);
                                    check_itm_case(ItmCase {
                                        settings: &s,
                                        freq_mhz: freq,
                                        z_floor: 0.0,
                                        h_a_ground: 0.0,
                                        h_b_ground: 0.0,
                                        agl_a: 12.0,
                                        agl_b: 12.0,
                                        distance_m: d,
                                        profile: &pfl,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn lora_and_vhf_high_budget_links_beyond_50m_horizon_are_not_trimmed() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let settings = PropagationSettings::default();
        let cancel = AtomicBool::new(false);

        // LoRa 915 MHz: 30 dBm + 6 dBi + 6 dBi - (-125 dBm) = 167 dB, SNR cutoff -18 dB -> 185 dB max loss.
        // At 68 km flat sea-level 10 m AGL (past the old ~58 km +50 m boosted horizon), ITM actually closes!
        let mut lora_a = test_node(1, 10.0);
        lora_a.rx_sensitivity_dbm = -125.0;
        let mut lora_b = test_node(2, 10.0);
        lora_b.rx_sensitivity_dbm = -125.0;
        let lora_gate =
            ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, -18.0, &cancel);
        let dist_lora = 68_000.0;
        let pfl = vec![0.0; profile_points(dist_lora)];
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &settings,
            915.0,
            10.0,
            10.0,
            dist_lora / (pfl.len() - 1) as f64,
            &pfl,
        )
        .path_loss_db;
        let snr = lora_a.eirp() + lora_b.antenna_gain_dbi - lora_b.rx_sensitivity_dbm - loss;
        assert!(
            snr >= -18.0,
            "fixture LoRa link should close (snr={snr:.2})"
        );
        let ep = EndpointElevation {
            ground_m: 0.0,
            antenna_agl_ub_m: 10.0,
        };
        assert!(lora_gate.keeps_pair_with_endpoints(&lora_a, ep, &lora_b, ep, dist_lora));
        assert!(!lora_gate.keeps_pair_with_endpoints(&lora_a, ep, &lora_b, ep, 2_000_000.0));

        // VHF 144 MHz: 47 dBm + 6 + 6 - (-120) = 179 dB budget, 0 dB cutoff.
        let mut vhf_a = test_node(3, 15.0);
        vhf_a.tx_power_dbm = 47.0;
        vhf_a.rx_sensitivity_dbm = -120.0;
        let vhf_b = vhf_a.clone();
        let vhf_gate =
            ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 144.0, 0.0, &cancel);
        let dist_vhf = 130_000.0;
        let vhf_pfl = vec![0.0; profile_points(dist_vhf)];
        let vhf_loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &settings,
            144.0,
            15.0,
            15.0,
            dist_vhf / (vhf_pfl.len() - 1) as f64,
            &vhf_pfl,
        )
        .path_loss_db;
        let vhf_snr = vhf_a.eirp() + vhf_b.antenna_gain_dbi - vhf_b.rx_sensitivity_dbm - vhf_loss;
        assert!(
            vhf_snr >= 0.0,
            "fixture VHF link should close (snr={vhf_snr:.2})"
        );
        let vhf_ep = EndpointElevation {
            ground_m: 0.0,
            antenna_agl_ub_m: 15.0,
        };
        assert!(vhf_gate.keeps_pair_with_endpoints(&vhf_a, vhf_ep, &vhf_b, vhf_ep, dist_vhf));
    }

    #[test]
    fn p1812_horizon_gate_is_sound_and_prunes_unreachable_pairs() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let settings = PropagationSettings {
            model: PropagationModel::ItuRP1812,
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);

        for &freq in &[14.0_f64, 30.0, 144.0, 915.0, 5800.0, 10000.0] {
            let clamped = freq.clamp(30.0, 6_000.0);
            for &(ha, hb) in &[(0.5, 0.5), (10.0, 10.0), (10.0, 300.0), (1000.0, 10.0)] {
                for &z_floor in &[0.0, 1600.0, -80.0] {
                    for &d in &[20_000.0, 80_000.0, 180_000.0] {
                        let n = profile_points(d);
                        let step_m = d / (n - 1) as f64;
                        for shape in [0usize, 1, 5] {
                            let pfl = adversarial_profile(shape, n, z_floor, 0.0, 0.0);
                            let loss =
                                crate::engine::propagation::calculate_path_loss_with_settings(
                                    &settings, freq, ha, hb, step_m, &pfl,
                                )
                                .path_loss_db;
                            let diff_lb = discrete_earth_bulge_knife_edge_lb_db(
                                clamped,
                                P1812_EFFECTIVE_EARTH_RADIUS_M,
                                ha.max(1.0),
                                hb.max(1.0),
                                d,
                            );
                            let fspl =
                                32.44 + 20.0 * clamped.log10() + 20.0 * (d / 1_000.0).log10();
                            assert!(
                                fspl + diff_lb - P1812_HORIZON_MARGIN_DB <= loss,
                                "P.1812 false trim: freq={freq} ha={ha} hb={hb} d={d} shape={shape}"
                            );
                        }
                    }
                }
            }
        }

        // Unreachable distant pair must be pruned under ItuRP1812.
        let a = test_node(1, 10.0);
        let b = test_node(2, 10.0);
        let gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
        let ep = EndpointElevation {
            ground_m: 0.0,
            antenna_agl_ub_m: 10.0,
        };
        assert!(!gate.keeps_pair_with_endpoints(&a, ep, &b, ep, 180_000.0));
        assert!(gate.keeps_pair_with_endpoints(&a, ep, &b, ep, 10_000.0));
    }

    #[test]
    fn lidar_screen_rejects_a_ridge_at_the_final_solves_spacing() {
        let settings = PropagationSettings::default();
        let distance_m = 6000.0;
        let mut samples: Vec<_> = (0..profile_points(distance_m))
            .map(|_| ElevationSample {
                elevation_m: 120.0,
                source: ElevationSource::LocalDem,
            })
            .collect();
        let mut src = crate::graph::models::NodeProfile::default().resolve(None);
        src.antenna_height_reference = HeightReference::Ground;
        src.antenna_height_agl = 10.0;
        let mut dst = src.clone();
        dst.id = src.id + 1;
        let bare: Vec<_> = samples.iter().map(|s| s.elevation_m).collect();
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &settings,
            915.0,
            10.0,
            10.0,
            distance_m / (samples.len() - 1) as f64,
            &bare,
        )
        .path_loss_db;
        let budget =
            src.eirp() + dst.antenna_gain_dbi - dst.system_loss_db - dst.rx_sensitivity_dbm;
        src.tx_power_dbm += loss + 10.0 - budget;
        dst.tx_power_dbm = src.tx_power_dbm;
        let keeps = |samples: &[_]| {
            keeps_lidar_pair(&settings, &src, &dst, 915.0, distance_m, samples, 0.0)
        };
        assert!(keeps(&samples));
        // A narrow ridge between the old ~120 m samples must reach ITM.
        samples[101].elevation_m = 600.0;
        assert!(!keeps(&samples));
    }

    #[test]
    fn lidar_screen_keeps_either_direction_and_uncertain_mounts_or_terrain() {
        let mut src = crate::graph::models::NodeProfile::default().resolve(None);
        src.antenna_height_reference = HeightReference::Ground;
        src.antenna_height_agl = 10.0;
        src.tx_power_dbm = -100.0;
        let mut dst = src.clone();
        dst.id = src.id + 1;
        let settings = PropagationSettings::default();
        let mut samples: Vec<_> = (0..profile_points(3000.0))
            .map(|_| ElevationSample {
                elevation_m: 120.0,
                source: ElevationSource::LocalDem,
            })
            .collect();
        let keeps = |a: &_, b: &_, samples: &[_]| {
            keeps_lidar_pair(&settings, a, b, 915.0, 3000.0, samples, 0.0)
        };
        assert!(!keeps(&src, &dst, &samples));
        // Only the reverse radio has enough power: the pair still needs LiDAR.
        dst.tx_power_dbm = 60.0;
        assert!(keeps(&src, &dst, &samples));
        assert!(keeps(&dst, &src, &samples));
        dst.tx_power_dbm = -100.0;
        dst.antenna_height_reference = HeightReference::Surface;
        assert!(keeps(&src, &dst, &samples));
        dst.antenna_height_reference = HeightReference::Ground;
        samples[50].source = ElevationSource::Fallback;
        assert!(keeps(&src, &dst, &samples));
    }

    #[test]
    fn mid_path_mountain_wall_never_false_trims_itm_or_p1812() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let cancel = AtomicBool::new(false);
        let freqs = [20.0, 50.0, 144.0, 433.0, 915.0, 2400.0, 5800.0, 20000.0];
        let heights = [(5.0, 5.0), (30.0, 30.0), (5.0, 200.0), (300.0, 300.0)];
        let distances = [5_000.0, 15_000.0, 30_000.0, 60_000.0, 100_000.0];
        let walls = [200.0, 800.0, 1500.0, 3000.0];

        for &freq in &freqs {
            for &(ha, hb) in &heights {
                for &d in &distances {
                    let n = profile_points(d);
                    let step_m = d / (n - 1) as f64;
                    let stride = (n / 64).max(1);
                    for &wall_h in &walls {
                        for &pos_frac in &[0.25, 0.5, 0.75] {
                            for &half_width in &[0usize, 1, n / 12] {
                                let shapes = if half_width == 0 { 1 } else { 3 };
                                for shape in 0..shapes {
                                    let center = ((n - 1) as f64 * pos_frac).round() as usize;
                                    let lo = center.saturating_sub(half_width).max(1);
                                    let hi = (center + half_width).min(n - 2);
                                    let mut pfl = vec![0.0_f64; n];
                                    match shape {
                                        // Flat-topped box wall.
                                        0 => {
                                            for z in &mut pfl[lo..=hi] {
                                                *z = wall_h;
                                            }
                                        }
                                        // Symmetric tent / sloped ridge peaking at `center`.
                                        1 => {
                                            for (idx, z) in
                                                pfl.iter_mut().enumerate().take(hi + 1).skip(lo)
                                            {
                                                let span = if idx <= center {
                                                    (center - lo).max(1) as f64
                                                } else {
                                                    (hi - center).max(1) as f64
                                                };
                                                let dist_from_center = center.abs_diff(idx) as f64;
                                                *z = wall_h
                                                    * (1.0 - dist_from_center / span)
                                                        .clamp(0.0, 1.0);
                                            }
                                        }
                                        // Asymmetric mesa / ramp from `lo` up to `wall_h` at `hi`.
                                        _ => {
                                            let span = (hi - lo).max(1) as f64;
                                            for (idx, z) in
                                                pfl.iter_mut().enumerate().take(hi + 1).skip(lo)
                                            {
                                                *z = wall_h
                                                    * ((idx - lo) as f64 / span).clamp(0.0, 1.0);
                                            }
                                        }
                                    }
                                    // Test ITM across default + varied refractivity/climates.
                                    for &(climate, n0) in &[
                                        (ItmClimate::ContinentalTemperate, 301.0),
                                        (ItmClimate::MaritimeSubtropical, 400.0),
                                        (ItmClimate::Desert, 250.0),
                                    ] {
                                        let mut settings = PropagationSettings::default();
                                        settings.itm.climate = climate;
                                        settings.itm.surface_refractivity_n = n0;
                                        let gme_min = itm_gme_min(n0, 0.0).unwrap();
                                        let r_eff = 1.0 / gme_min;
                                        let d_ha = horizon_arc_m(r_eff, ha).unwrap();
                                        let d_hb = horizon_arc_m(r_eff, hb).unwrap();
                                        let d_hor = d_ha + d_hb;
                                        let alos_scale = if d >= d_hor {
                                            1.0
                                        } else {
                                            (0.375 * d / (d_hor - 0.625 * d).max(1.0))
                                                .clamp(0.0, 1.0)
                                        };
                                        let mut wall_v = f64::NEG_INFINITY;
                                        let mut wall_theta = 0.0_f64;
                                        let wavelength_m = 299.792_458 / freq;
                                        for idx in (1..n - 1).step_by(stride) {
                                            let d1 = step_m * idx as f64;
                                            let d2 = d - d1;
                                            let z_lb = pfl[idx];
                                            let clearance = z_lb + d1 * d2 / (2.0 * r_eff)
                                                - (ha + (hb - ha) * d1 / d);
                                            let v = clearance
                                                * (2.0 * d
                                                    / (wavelength_m * d1.max(1.0) * d2.max(1.0)))
                                                .sqrt();
                                            wall_v = wall_v.max(v);
                                            if clearance > 0.0 {
                                                let theta = (z_lb - ha) / d1
                                                    + (z_lb - hb) / d2
                                                    + 0.5 * d * gme_min;
                                                wall_theta = wall_theta.max(theta);
                                            }
                                        }
                                        if wall_v > 0.0 && wall_theta > 0.0 {
                                            let diff_lb = knife_edge_loss_db(wall_v) * alos_scale;
                                            let tropo_lb = itm_troposcatter_lower_bound_db(
                                                freq, n0, 0.0, wall_theta, d,
                                            );
                                            let vmd_ub =
                                                itm_vmd_upper_bound_db(climate, freq, d).unwrap();
                                            let excess_lb = (diff_lb.min(tropo_lb)
                                                - vmd_ub
                                                - ITM_HORIZON_MARGIN_DB)
                                                .max(0.0);
                                            let loss = crate::engine::propagation::calculate_path_loss_with_settings(
                                                &settings, freq, ha, hb, step_m, &pfl,
                                            )
                                            .path_loss_db;
                                            let fspl = 32.44
                                                + 20.0 * freq.log10()
                                                + 20.0 * (d / 1_000.0).log10();
                                            assert!(
                                                excess_lb
                                                    <= (loss - fspl) + FREE_SPACE_GATE_MARGIN_DB,
                                                "ITM wall false trim: shape={shape} freq={freq} h=({ha},{hb}) d={d} \
                                                 wall={wall_h} pos={pos_frac} hw={half_width} \
                                                 climate={climate:?} n0={n0}: excess_lb={excess_lb:.2} > \
                                                 actual+margin={:.2}",
                                                (loss - fspl) + FREE_SPACE_GATE_MARGIN_DB
                                            );
                                        }
                                    }

                                    // Test ItuRP1812.
                                    let p1812 = PropagationSettings {
                                        model: PropagationModel::ItuRP1812,
                                        ..Default::default()
                                    };
                                    let clamped = freq.clamp(30.0, 6_000.0);
                                    let wavelength_m = 299.792_458 / clamped;
                                    let mut wall_v = f64::NEG_INFINITY;
                                    let ha_eff = ha.max(1.0);
                                    let hb_eff = hb.max(1.0);
                                    for idx in (1..n - 1).step_by(stride) {
                                        let d1 = step_m * idx as f64;
                                        let d2 = d - d1;
                                        let clearance = pfl[idx]
                                            + d1 * d2 / (2.0 * P1812_EFFECTIVE_EARTH_RADIUS_M)
                                            - (ha_eff + (hb_eff - ha_eff) * d1 / d);
                                        let v = clearance
                                            * (2.0 * d
                                                / (wavelength_m * d1.max(1.0) * d2.max(1.0)))
                                            .sqrt();
                                        wall_v = wall_v.max(v);
                                    }
                                    let diff_lb = knife_edge_loss_db(wall_v);
                                    let loss = crate::engine::propagation::calculate_path_loss_with_settings(
                                        &p1812, freq, ha, hb, step_m, &pfl,
                                    )
                                    .path_loss_db;
                                    let fspl = 32.44
                                        + 20.0 * clamped.log10()
                                        + 20.0 * (d / 1_000.0).log10();
                                    assert!(
                                        fspl + diff_lb - P1812_HORIZON_MARGIN_DB <= loss,
                                        "P.1812 wall false trim: shape={shape} freq={freq} h=({ha},{hb}) d={d} wall={wall_h}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
        // Keep compiler happy with unused helper handles in this math-sweep test.
        let _ = (&terrain, &cover, &clutter, &cancel);
    }

    #[test]
    fn below_sea_level_and_unusable_heights_behave_safely() {
        let root = tempfile::tempdir().unwrap();
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig::default(),
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let settings = PropagationSettings::default();
        let cancel = AtomicBool::new(false);
        let gate = ProtoLinkGate::new(&terrain, &cover, &clutter, &settings, 915.0, 0.0, &cancel);
        let a = test_node(1, 10.0);
        let b = test_node(2, 10.0);
        let dv = EndpointElevation {
            ground_m: -80.0,
            antenna_agl_ub_m: 10.0,
        };
        assert!(gate.keeps_pair_with_endpoints(&a, dv, &b, dv, 30_000.0));
        assert!(!gate.keeps_pair_with_endpoints(&a, dv, &b, dv, 350_000.0));

        assert!(itm_gme_min(301.0, f64::NAN).is_none());
        assert!(horizon_arc_m(8_500_000.0, -1.0).is_none());
        assert!(horizon_arc_m(8_500_000.0, f64::INFINITY).is_none());
    }

    #[test]
    #[ignore = "manual qualification; requires RIDGECAST_HORIZON_CASES from the local cached-data evaluation"]
    fn native_horizon_screen_has_zero_false_trims_on_saved_network_pairs() {
        let root = tempfile::tempdir().unwrap();
        let input = std::env::var_os("RIDGECAST_HORIZON_CASES")
            .expect("set cached endpoint evaluation path");
        let data: serde_json::Value =
            serde_json::from_slice(&std::fs::read(input).unwrap()).unwrap();
        let mut nodes = HashMap::new();
        let mut endpoints = HashMap::new();
        for row in data["nodes"].as_array().unwrap() {
            let mut node = crate::graph::models::NodeProfile::default().resolve(None);
            node.id = row["id"].as_u64().unwrap().try_into().unwrap();
            node.lat = row["lat"].as_f64().unwrap();
            node.lon = row["lon"].as_f64().unwrap();
            node.antenna_height_agl = row["height_agl_m"].as_f64().unwrap();
            node.antenna_height_reference = HeightReference::Ground;
            endpoints.insert(
                node.id,
                Some(EndpointElevation {
                    ground_m: row["ground_m"].as_f64().unwrap(),
                    antenna_agl_ub_m: node.antenna_height_agl,
                }),
            );
            nodes.insert(node.id, node);
        }
        let terrain = TerrainManager::with_config_prepared(
            Some(root.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let cover = LandCoverManager::new(Some(root.path().join("cover")));
        let clutter = LandCoverConfig::default();
        let settings = PropagationSettings::default();
        let cancel = AtomicBool::new(false);
        let mut gate = ProtoLinkGate::new(
            &terrain,
            &cover,
            &clutter,
            &settings,
            data["frequency_mhz"].as_f64().unwrap(),
            0.0,
            &cancel,
        );
        gate.endpoints = endpoints;
        let pairs = data["pairs"].as_array().unwrap();
        let mut pruned = 0;
        for p in pairs {
            let a: NodeId = p["a"].as_u64().unwrap().try_into().unwrap();
            let b: NodeId = p["b"].as_u64().unwrap().try_into().unwrap();
            let keep = gate.keeps_pair(&nodes[&a], &nodes[&b], p["distance_m"].as_f64().unwrap());
            if let Some(viable) = p["viable"].as_bool()
                && viable
            {
                assert!(keep, "viable pair {a} to {b} must not be pruned");
            }
            pruned += usize::from(!keep);
        }
        assert_eq!(gate.endpoints_checked(), nodes.len());
        println!(
            "{}",
            serde_json::json!({"sites":nodes.len(),"pairs":pairs.len(),"pruned":pruned,"zero_false_trims":true})
        );
    }
}
