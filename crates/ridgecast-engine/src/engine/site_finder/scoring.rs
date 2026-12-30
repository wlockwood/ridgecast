use super::filters::ExistingCoverageFilter;
use super::grid::latlon_to_hex_global;
use crate::engine::gpu::GpuEngine;
use crate::jobs::SiteFinderResult;
use rayon::prelude::*;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Default)]
pub struct SiteScoreBreakdown {
    pub score: f32,
    pub count_good: i32,
    pub count_fair: i32,
    pub count_marg: i32,
    pub count_none: i32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calculation: Option<crate::jobs::SiteScoreCalculation>,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub count_unavailable: u32,
}

fn is_zero(count: &u32) -> bool {
    *count == 0
}

pub(super) const NUM_RAYS: usize = 360;
pub(super) const PROFILE_POINTS: usize = 64;
// Score range: each ray scores `PROFILE_POINTS - 1` samples, worth +1 at best (Good, full
// weight) and -0.1 at worst (no coverage), summed over all rays.
pub const SITE_SCORE_MIN: f32 = -(NUM_RAYS as f32 * (PROFILE_POINTS - 1) as f32 * 0.1);
pub const SITE_SCORE_MAX: f32 = NUM_RAYS as f32 * (PROFILE_POINTS - 1) as f32;

/// Per-site accumulator; rays can be tallied independently and merged.
#[derive(Default)]
pub(super) struct Tally {
    pub(super) score: f64,
    pub(super) calculation: crate::jobs::SiteScoreCalculation,
    pub(super) good: u32,
    pub(super) fair: u32,
    pub(super) marg: u32,
    pub(super) none: u32,
    pub(super) unavailable: u32,
    pub(super) good_pts: Vec<(f64, f64, f64)>,
    pub(super) fair_pts: Vec<(f64, f64, f64)>,
    pub(super) marg_pts: Vec<(f64, f64, f64)>,
}

impl Tally {
    fn into_breakdown(self) -> SiteScoreBreakdown {
        SiteScoreBreakdown {
            score: self.score as f32,
            count_good: self.good as i32,
            count_fair: self.fair as i32,
            count_marg: self.marg as i32,
            count_none: self.none as i32,
            calculation: Some(self.calculation),
            count_unavailable: self.unavailable,
        }
    }

    pub(super) fn merge(mut self, mut o: Tally) -> Tally {
        self.score += o.score;
        for index in 0..3 {
            self.calculation.weighted_samples[index] += o.calculation.weighted_samples[index];
        }
        if let Some(value) = o.calculation.noise_floor_min_dbm {
            self.calculation.noise_floor_min_dbm = Some(
                self.calculation
                    .noise_floor_min_dbm
                    .map_or(value, |old| old.min(value)),
            );
        }
        if let Some(value) = o.calculation.noise_floor_max_dbm {
            self.calculation.noise_floor_max_dbm = Some(
                self.calculation
                    .noise_floor_max_dbm
                    .map_or(value, |old| old.max(value)),
            );
        }
        self.good += o.good;
        self.fair += o.fair;
        self.marg += o.marg;
        self.none += o.none;
        self.unavailable += o.unavailable;
        self.good_pts.append(&mut o.good_pts);
        self.fair_pts.append(&mut o.fair_pts);
        self.marg_pts.append(&mut o.marg_pts);
        self
    }

    pub(super) fn into_result(self, lat: f64, lon: f64, resolution_m: f64) -> SiteFinderResult {
        SiteFinderResult {
            explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                calculation: Some(self.calculation),
                target_points: None,
                diversity: None,
                evaluated_origin: None,
            }),
            lat,
            lon,
            score: self.score as f32,
            base_score: self.score as f32,
            count_good: self.good,
            count_fair: self.fair,
            count_marg: self.marg,
            count_none: self.none,
            count_unavailable: self.unavailable,
            resolution_m,
        }
    }
}

/// One ray of terrain (and optional land cover) data radiating out from a site.
pub(super) struct RayData {
    pub(super) site: usize,
    /// Elevations with clutter heights already added (they obstruct interior points).
    pub(super) profile: Vec<f64>,
    /// Per-sample clutter heights; empty when land cover is off.
    pub(super) clutter: Vec<f64>,
    /// Per-sample land cover classes; empty when land cover is off.
    pub(super) classes: Vec<u8>,
    pub(super) hlat: f64,
    pub(super) hlon: f64,
}

/// Default fraction of normal value awarded to coverage over deep water (10%).
pub const DEFAULT_WATER_WEIGHT: f64 = 0.1;

/// Default toggle for attenuating water area scores by distance to the nearest coastline.
pub const DEFAULT_COASTLINE_ATTENUATION: bool = true;

/// Default characteristic coastline distance over which water scores attenuate (3 km).
pub const DEFAULT_COASTLINE_FALLOFF_M: f64 = 3000.0;

/// Determines if a point is water using land cover classification when available,
/// falling back to sea-level elevation heuristic. Class 0 is treated as "no data".
pub fn is_water_sample(class: Option<u8>, elevation_m: f64) -> bool {
    if let Some(c) = class
        && c != 0
    {
        c == crate::engine::landcover::LandCoverClass::OpenWater as u8
    } else {
        elevation_m <= 0.0
    }
}

/// Computes the distance (in meters) to the nearest land sample along the ray profile for each point.
/// Returns whether the ray contains any water samples.
///
/// Only the first 64 samples are examined (the water mask is a `u64`), which equals
/// `PROFILE_POINTS`. All-land rays get 0 and all-water rays `f64::MAX` ("no coast in sight").
pub fn compute_ray_coastline_distances(
    profile: &[f64],
    classes: &[u8],
    step_m: f64,
    dists_out: &mut [f64],
) -> bool {
    let len = profile.len();
    debug_assert!(dists_out.len() >= len);

    let mut has_water = false;
    let mut has_land = false;
    let mut water_mask: u64 = 0;

    for (i, &elev) in profile.iter().enumerate().take(len.min(64)) {
        let is_w = is_water_sample(classes.get(i).copied(), elev);
        if is_w {
            has_water = true;
            water_mask |= 1 << i;
        } else {
            has_land = true;
        }
    }

    if !has_water {
        dists_out[..len].fill(0.0);
        return false;
    }

    if !has_land {
        dists_out[..len].fill(f64::MAX);
        return true;
    }

    // Forward pass: distance from previous land point
    let mut last_land_idx = None;
    for (i, dist) in dists_out.iter_mut().enumerate().take(len.min(64)) {
        if (water_mask & (1 << i)) == 0 {
            last_land_idx = Some(i);
            *dist = 0.0;
        } else if let Some(land_i) = last_land_idx {
            *dist = (i - land_i) as f64 * step_m;
        } else {
            *dist = f64::MAX;
        }
    }

    // Backward pass: distance to next land point
    let mut next_land_idx = None;
    for i in (0..len.min(64)).rev() {
        if (water_mask & (1 << i)) == 0 {
            next_land_idx = Some(i);
        } else if let Some(land_i) = next_land_idx {
            let d = (land_i - i) as f64 * step_m;
            if d < dists_out[i] {
                dists_out[i] = d;
            }
        }
    }

    true
}

/// Everything needed to turn one path loss sample into a score contribution.
pub(super) struct ScoreCtx<'a> {
    pub(super) snr_good: f64,
    pub(super) snr_fair: f64,
    pub(super) snr_marg: f64,
    pub(super) eirp: f64,
    pub(super) ant_gain: f64,
    pub(super) sys_loss: f64,
    pub(super) cov_filter: Option<&'a ExistingCoverageFilter>,
    pub(super) lcc: Option<&'a crate::engine::landcover::LandCoverConfig>,
    pub(super) grade_by_population: bool,
    pub(super) water_weight: f64,
    pub(super) coastline_attenuation: bool,
    pub(super) coastline_falloff_m: f64,
    pub(super) legacy_clutter_penalty: bool,
}

impl ScoreCtx<'_> {
    pub(super) fn is_covered(&self, lat: f64, lon: f64) -> bool {
        let Some(filter) = self.cov_filter else {
            return false;
        };
        // The filter is binned on the global grid; looking it up with this
        // scan's local longitude scale would land in unrelated cells.
        filter
            .map
            .get(&latlon_to_hex_global(lat, lon, filter.resolution_m))
            .is_some_and(|&snr| snr as f64 >= filter.cutoff_db)
    }

    /// Extra loss for an antenna buried below the local clutter canopy,
    /// mirroring the coverage engine's endpoint clutter handling.
    pub(super) fn clutter_penalty(&self, antenna_m: f64, clutter_m: f64, class: u8) -> f64 {
        if !self.legacy_clutter_penalty {
            return 0.0;
        }
        let Some(lcc) = self.lcc else { return 0.0 };
        if antenna_m < clutter_m {
            (clutter_m - antenna_m) * lcc.clutter_attenuation_rate(class)
        } else {
            0.0
        }
    }

    /// Multiplier for a sample's score: 1 on land, `water_weight` over water, and with coastline
    /// attenuation an exponential blend from 1 at the shore down to `water_weight` far offshore.
    /// `f64::MAX` as the distance means no land on the ray.
    pub(super) fn sample_water_weight(&self, is_water: bool, dist_to_coast_m: f64) -> f64 {
        if !is_water {
            1.0
        } else if self.coastline_attenuation {
            if dist_to_coast_m <= 0.0 {
                1.0
            } else if dist_to_coast_m >= f64::MAX / 2.0 {
                self.water_weight
            } else {
                let falloff = (-dist_to_coast_m / self.coastline_falloff_m.max(100.0)).exp();
                self.water_weight + (1.0 - self.water_weight) * falloff
            }
        } else {
            self.water_weight
        }
    }

    /// Grades one sample by SNR (`eirp - loss + gain - system loss - noise floor`) and adds it to
    /// `t`: Good +1, Fair +0.5, Marginal +0.1 (each times `weight`), otherwise a flat -0.1 that
    /// ignores `weight`. Population-graded scans also keep the sample's location and area.
    #[expect(
        clippy::too_many_arguments,
        reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
    )]
    pub(super) fn tally_path_loss(
        &self,
        path_loss_db: f64,
        lat: f64,
        lon: f64,
        sample_area_m2: f64,
        weight: f64,
        noise_floor_dbm: f64,
        t: &mut Tally,
    ) {
        t.calculation.noise_floor_min_dbm = Some(
            t.calculation
                .noise_floor_min_dbm
                .map_or(noise_floor_dbm, |value| value.min(noise_floor_dbm)),
        );
        t.calculation.noise_floor_max_dbm = Some(
            t.calculation
                .noise_floor_max_dbm
                .map_or(noise_floor_dbm, |value| value.max(noise_floor_dbm)),
        );
        let rx_power = self.eirp - path_loss_db + self.ant_gain - self.sys_loss;
        let snr = rx_power - noise_floor_dbm;
        if snr >= self.snr_good {
            t.calculation.weighted_samples[0] += weight;
            t.score += 1.0 * weight;
            t.good += 1;
            if self.grade_by_population {
                t.good_pts.push((lat, lon, sample_area_m2));
            }
        } else if snr >= self.snr_fair {
            t.calculation.weighted_samples[1] += weight;
            t.score += 0.5 * weight;
            t.fair += 1;
            if self.grade_by_population {
                t.fair_pts.push((lat, lon, sample_area_m2));
            }
        } else if snr >= self.snr_marg {
            t.calculation.weighted_samples[2] += weight;
            t.score += 0.1 * weight;
            t.marg += 1;
            if self.grade_by_population {
                t.marg_pts.push((lat, lon, sample_area_m2));
            }
        } else {
            t.score -= 0.1;
            t.none += 1;
        }
    }
}

/// Floor the SNR thresholds are calibrated against when no environmental noise
/// is modeled. It is `SystemProfile::default().rx_sensitivity_dbm`: the sweep
/// scores a generic radio, so it assumes the same receiver a freshly added node
/// resolves to.
pub const BASELINE_NOISE_FLOOR_DBM: f64 = -100.0;

/// Front-end noise figure assumed for the reference radio, in dB.
///
/// Stated outright rather than derived from [`BASELINE_NOISE_FLOOR_DBM`],
/// because a sensitivity figure is a demodulation threshold and not a thermal
/// noise floor. Deriving one from the other implies a ~23 dB noise figure at
/// 125 kHz, which sits so far above the modeled ambient that no land cover or
/// population on Earth could move it at UHF. 6 dB is an ordinary VHF/UHF
/// receiver, and it is what makes the environmental penalty mean something.
pub const REFERENCE_NOISE_FIGURE_DB: f64 = 6.0;

/// The receiver the sweep scores against.
///
/// The Site Finder evaluates hypothetical sites rather than placed nodes, so
/// this stands in for the node profile the rest of the app resolves, alongside
/// the reference transmitter the sweep already assumes. See
/// `docs/concepts/link-budget-and-noise.md`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ReferenceReceiver {
    /// Operating threshold the SNR grades are measured from.
    pub sensitivity_dbm: f64,
    pub noise_equivalent_bandwidth_hz: f64,
    /// `None` derives the figure from the sensitivity exactly as
    /// `NodeProfile::resolve` does for a node that declares neither.
    pub noise_figure_db: Option<f64>,
}

impl Default for ReferenceReceiver {
    fn default() -> Self {
        Self {
            sensitivity_dbm: BASELINE_NOISE_FLOOR_DBM,
            noise_equivalent_bandwidth_hz:
                crate::graph::models::default_noise_equivalent_bandwidth_hz(),
            noise_figure_db: Some(REFERENCE_NOISE_FIGURE_DB),
        }
    }
}

impl ReferenceReceiver {
    /// Configured bandwidth, or the app default if it is non-finite or non-positive.
    fn bandwidth_hz(&self) -> f64 {
        if self.noise_equivalent_bandwidth_hz.is_finite()
            && self.noise_equivalent_bandwidth_hz > 0.0
        {
            self.noise_equivalent_bandwidth_hz
        } else {
            crate::graph::models::default_noise_equivalent_bandwidth_hz()
        }
    }

    /// The explicit figure, else the one implied by sensitivity over thermal noise in the
    /// bandwidth; never below 0 dB.
    pub(super) fn resolved_noise_figure_db(&self) -> f64 {
        self.noise_figure_db
            .unwrap_or_else(|| {
                self.sensitivity_dbm
                    - (crate::engine::ambient_noise::BOLTZMANN_290K_DBM_PER_HZ
                        + 10.0 * self.bandwidth_hz().log10())
            })
            .max(0.0)
    }
}

/// Environmental noise for candidate sites, sampled with the same model, data
/// and configuration the per-node and per-link noise floors use.
///
/// Constructing one is the opt-in: a `None` where this is expected means the
/// sweep scores against [`BASELINE_NOISE_FLOOR_DBM`] alone.
#[derive(Clone)]
pub struct SiteNoiseModel {
    pub(super) land_cover: Arc<crate::engine::landcover::LandCoverManager>,
    pub(super) population: Option<Arc<crate::engine::population::PopulationManager>>,
    pub(super) config: crate::engine::ambient_noise::AmbientNoiseConfig,
    pub(super) receiver: ReferenceReceiver,
    pub(super) receiver_radio: Option<crate::graph::models::ResolvedNodeProfile>,
}

impl SiteNoiseModel {
    pub fn new(
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
        population: Option<Arc<crate::engine::population::PopulationManager>>,
        config: crate::engine::ambient_noise::AmbientNoiseConfig,
        receiver: ReferenceReceiver,
    ) -> Self {
        Self {
            land_cover,
            population,
            config,
            receiver,
            receiver_radio: None,
        }
    }

    /// The historical candidate noise sample is retained when atmospheric
    /// noise is disabled. Its spatial component instead belongs to the actual
    /// receiving point, with the frozen radio's compatible measurements.
    /// Returns NaN when the noise floor cannot be completed (the caller must not grade it).
    pub(super) fn receiver_noise_floor_dbm(
        &self,
        coordinate: (f64, f64),
        frequency_mhz: f64,
        legacy_floor_dbm: f64,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> f64 {
        if self.config.atmospheric.is_none() {
            return legacy_floor_dbm;
        }
        self.receiver_location_floor_dbm(coordinate, frequency_mhz, cancel_flag, active_version)
    }

    pub(super) fn receiver_location_floor_dbm(
        &self,
        coordinate: (f64, f64),
        frequency_mhz: f64,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> f64 {
        let default_radio;
        let radio = if let Some(radio) = &self.receiver_radio {
            radio
        } else {
            let mut radio = crate::graph::models::NodeProfile::default().resolve(None);
            radio.rx_sensitivity_dbm = self.receiver.sensitivity_dbm;
            radio.receiver_noise_figure_db = self.receiver.resolved_noise_figure_db();
            radio.noise_equivalent_bandwidth_hz = self.receiver.bandwidth_hz();
            default_radio = radio;
            &default_radio
        };
        let explanation = crate::engine::ambient_noise::calculate_for_receiver(
            crate::engine::ambient_noise::ReceiverNoiseLocation { radio, coordinate },
            frequency_mhz,
            &self.land_cover,
            self.population.as_deref(),
            &self.config,
            cancel_flag,
            active_version,
        );
        let Some(effective_floor) = explanation.complete_noise_floor_dbm() else {
            return f64::NAN;
        };
        if explanation.noise_floor_source
            == crate::engine::ambient_noise::NoiseFloorSource::MeasuredOverride
        {
            effective_floor
        } else {
            self.receiver.sensitivity_dbm + explanation.environmental_noise_penalty_db.max(0.0)
        }
    }

    /// Noise floor in dBm for a candidate site: the reference floor raised by
    /// however much the modeled man-made noise adds on top of the receiver's
    /// own thermal noise.
    ///
    /// Call only from a worker. A cold cache makes the land-cover and
    /// population queries read from disk or the network, so `cancel_flag` and
    /// `active_version` are the sweep's flag rather than a placeholder: a
    /// canceled scan must stop histogramming and downloading tiles.
    pub fn noise_floor_dbm(
        &self,
        lat: f64,
        lon: f64,
        frequency_mhz: f64,
        cancel_flag: Option<&AtomicU64>,
        active_version: u64,
    ) -> f64 {
        let local_radius = self.config.local_radius_m.max(1.0);
        let context_radius = self.config.context_radius_m.max(local_radius);
        let local = self.land_cover.ambient_noise_area_histogram(
            lat,
            lon,
            0.0,
            local_radius,
            cancel_flag,
            active_version,
        );
        let context = (context_radius > local_radius).then(|| {
            self.land_cover.ambient_noise_area_histogram(
                lat,
                lon,
                local_radius,
                context_radius,
                cancel_flag,
                active_version,
            )
        });
        let population_density_per_km2 = self
            .population
            .as_ref()
            .and_then(|mgr| mgr.population_density_in_circle(lat, lon, local_radius));

        // The model is asked for the environmental penalty, not for an absolute
        // floor: its receiver reference is the reference radio's, while the
        // grades are calibrated against `sensitivity_dbm`. Out-of-range
        // frequencies and unusable data both come back as a zero penalty, so
        // there is no separate fallback to guess at here.
        let explanation = crate::engine::ambient_noise::calculate_noise_floor(
            crate::engine::ambient_noise::NoiseFloorInput {
                receiver_coordinate: Some((lat, lon)),
                frequency_mhz,
                receiver_noise_figure_db: self.receiver.resolved_noise_figure_db(),
                noise_equivalent_bandwidth_hz: self.receiver.bandwidth_hz(),
                equipment_configuration_id: "",
                mode: crate::engine::ambient_noise::NoiseFloorMode::ModeledOnly,
                measurements: &[],
                local: &local,
                context: context.as_ref(),
                population_density_per_km2,
                now_unix_seconds: 0,
            },
            &self.config,
        );

        self.receiver.sensitivity_dbm + explanation.environmental_noise_penalty_db.max(0.0)
    }
}

/// Scores one site on the CPU: 360 rays of `PROFILE_POINTS` samples, graded by SNR and summed
/// (see `ScoreCtx::tally_path_loss`). Standalone path with simple terrain-only profiles (no
/// land-cover clutter) and the globally configured propagation model. Blocks on terrain
/// reads, so it belongs on a worker thread: every in-tree caller (hover, node sort scores,
/// per-node scoring) spawns one. The registered main thread is cache-only for downloads and
/// runs the rays serially instead of on rayon, which is a safety net rather than a supported
/// UI path. Returns `None` when cancelled, so a cancellation is never mistaken for a site with
/// no coverage (an all-zero breakdown).
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
fn evaluate_site_score_with_cancel(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    let lat_to_m = 111320.0;
    let lon_to_m = 111320.0 * lat.to_radians().cos().max(0.1);
    let cancelled = || {
        cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
    };

    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good,
        snr_fair,
        snr_marg,
        eirp,
        ant_gain,
        sys_loss,
        cov_filter,
        lcc: None,
        grade_by_population: pop_mgr.is_some(),
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
    };

    // Sampling land cover and population can read from disk or the network, so
    // it happens once per site here rather than once per ray sample.
    let site_noise_floor = noise.map_or(BASELINE_NOISE_FLOOR_DBM, |model| {
        model.noise_floor_dbm(lat, lon, frequency_mhz, cancel_flag, active_version)
    });

    let eval_ray = |ray_idx: usize| -> Tally {
        if cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
        {
            return Tally::default();
        }
        let rad = (ray_idx as f64).to_radians();
        let hlat = lat + (global_range_m * rad.sin()) / lat_to_m;
        let hlon = lon + (global_range_m * rad.cos()) / lon_to_m;

        let profile = tm.generate_profile(
            lat,
            lon,
            hlat,
            hlon,
            PROFILE_POINTS,
            cancel_flag,
            active_version,
        );
        let mut t = Tally::default();
        if profile.len() < 2 {
            return t;
        }
        let step_m = global_range_m / (profile.len() - 1) as f64;
        let mut coast_dists = [0.0; PROFILE_POINTS];
        let ray_has_water = if score_ctx.coastline_attenuation {
            compute_ray_coastline_distances(&profile, &[], step_m, &mut coast_dists)
        } else {
            false
        };

        for i in 1..profile.len() {
            if i % 8 == 0
                && cancel_flag.is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                })
            {
                return Tally::default();
            }
            let ratio = i as f64 / (profile.len() - 1) as f64;
            let pt_lat = lat + (hlat - lat) * ratio;
            let pt_lon = lon + (hlon - lon) * ratio;
            if score_ctx.is_covered(pt_lat, pt_lon) {
                continue;
            }
            let pl = crate::engine::propagation::calculate_path_loss(
                frequency_mhz,
                tx_height_m,
                rx_height_m,
                step_m,
                &profile[0..=i],
            );
            let is_water = if score_ctx.coastline_attenuation {
                ray_has_water && (coast_dists[i] > 0.0 || is_water_sample(None, profile[i]))
            } else {
                is_water_sample(None, profile[i])
            };
            let weight = score_ctx.sample_water_weight(is_water, coast_dists[i]);
            let step_m = global_range_m / (profile.len() - 1) as f64;
            let sample_area_m2 = (i as f64) * step_m * step_m * (std::f64::consts::TAU / 360.0);
            let receiver_floor = noise.map_or(site_noise_floor, |model| {
                model.receiver_noise_floor_dbm(
                    (pt_lat, pt_lon),
                    frequency_mhz,
                    site_noise_floor,
                    cancel_flag,
                    active_version,
                )
            });
            if !receiver_floor.is_finite() {
                t.unavailable += 1;
                continue;
            }
            score_ctx.tally_path_loss(
                pl.path_loss_db,
                pt_lat,
                pt_lon,
                sample_area_m2,
                weight,
                receiver_floor,
                &mut t,
            );
        }
        t
    };

    let mut tally = if crate::engine::terrain::is_main_thread() {
        (0..NUM_RAYS)
            .map(eval_ray)
            .fold(Tally::default(), Tally::merge)
    } else {
        (0..NUM_RAYS)
            .into_par_iter()
            .map(eval_ray)
            .reduce(Tally::default, Tally::merge)
    };
    if cancelled() {
        return None;
    }

    if let Some(mgr) = pop_mgr
        && mgr.has_loaded_data()
    {
        let pop_good = mgr.sum_population_from_area_weighted_samples(&tally.good_pts);
        let pop_fair = mgr.sum_population_from_area_weighted_samples(&tally.fair_pts);
        let pop_marg = mgr.sum_population_from_area_weighted_samples(&tally.marg_pts);
        let pop_score = pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
        tally.calculation.population = Some([pop_good, pop_fair, pop_marg]);
        tally.score = pop_score + 0.001 * tally.score;
    }

    Some(tally.into_breakdown())
}

/// Uncancellable CPU score with default water and coastline settings and no noise model or
/// population grading. Worker-thread use only; it blocks on terrain.
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub fn evaluate_site_score(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    // No cancel flag is passed, so the evaluation cannot be cancelled and `None` never occurs.
    evaluate_site_score_with_cancel(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
        None,
        0,
    )
    .unwrap_or_default()
}

/// GPU counterpart of `evaluate_site_score_with_cancel`, using the shared radial shader model.
/// Returns `None` when no ray has terrain, the scan was cancelled, or the device fails, so those
/// outcomes are distinguishable from a site that genuinely has no coverage.
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
fn evaluate_site_score_gpu_with_cancel(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu: &GpuEngine,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
    cancel_flag: Option<&std::sync::atomic::AtomicU64>,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    let lat_to_m = 111320.0;
    let lon_to_m = 111320.0 * lat.to_radians().cos().max(0.1);

    let score_ctx = ScoreCtx {
        legacy_clutter_penalty: crate::engine::propagation::uses_legacy_clutter_penalty(),
        snr_good,
        snr_fair,
        snr_marg,
        eirp,
        ant_gain,
        sys_loss,
        cov_filter,
        lcc: None,
        grade_by_population: pop_mgr.is_some(),
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
    };

    // Sampling land cover and population can read from disk or the network, so
    // it happens once per site here rather than once per ray sample.
    let site_noise_floor = noise.map_or(BASELINE_NOISE_FLOOR_DBM, |model| {
        model.noise_floor_dbm(lat, lon, frequency_mhz, cancel_flag, active_version)
    });

    let ray_end = |ray_idx: usize| -> (f64, f64) {
        let rad = (ray_idx as f64).to_radians();
        (
            lat + (global_range_m * rad.sin()) / lat_to_m,
            lon + (global_range_m * rad.cos()) / lon_to_m,
        )
    };

    let build_ray = |ray_idx: usize| -> Option<RayData> {
        if cancel_flag
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
        {
            return None;
        }
        let (hlat, hlon) = ray_end(ray_idx);
        let profile = tm.generate_profile(
            lat,
            lon,
            hlat,
            hlon,
            PROFILE_POINTS,
            cancel_flag,
            active_version,
        );
        if profile.len() < 2 {
            return None;
        }
        Some(RayData {
            site: 0,
            profile,
            clutter: Vec::new(),
            classes: Vec::new(),
            hlat,
            hlon,
        })
    };

    let valid: Vec<RayData> = (0..NUM_RAYS)
        .into_par_iter()
        .filter_map(build_ray)
        .collect();

    if valid.is_empty() {
        return None;
    }
    if cancel_flag
        .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Relaxed) != active_version)
    {
        return None;
    }

    let cap = valid.iter().map(|r| r.profile.len()).max().unwrap_or(0);
    if cap < 2 {
        return None;
    }

    let rings = cap - 1;
    let stride = 2 * cap + 2;
    let mut flat_profiles = Vec::with_capacity(valid.len() * stride);
    for ray in &valid {
        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
        flat_profiles.push(step_m as f32);
        flat_profiles.push(ray.profile.len() as f32);
        flat_profiles.extend(ray.profile.iter().map(|&v| v as f32));
        flat_profiles.resize(flat_profiles.len() + (cap - ray.profile.len()), 0.0);
        flat_profiles.resize(flat_profiles.len() + cap, 0.0);
    }

    let gpu_params = crate::engine::gpu::ProfileParams {
        freq_mhz: frequency_mhz as f32,
        tx_height_m: tx_height_m as f32,
        rx_height_m: rx_height_m as f32,
        step_m: 0.0,
        points_per_profile: cap as u32,
        num_profiles: 0,
        _padding: [0; 2],
    };

    let pl_results = gpu
        .try_calculate_propagation_radial(gpu_params, &flat_profiles)
        .filter(|results| results.len() == valid.len() * rings)?;

    let mut tally = Tally::default();
    for (vi, ray) in valid.iter().enumerate() {
        let has_clutter = !ray.clutter.is_empty();
        let tx_pen = if has_clutter {
            score_ctx.clutter_penalty(tx_height_m, ray.clutter[0], ray.classes[0])
        } else {
            0.0
        };
        let step_m = global_range_m / (ray.profile.len() - 1) as f64;
        let mut coast_dists = [0.0; PROFILE_POINTS];
        let ray_has_water = if score_ctx.coastline_attenuation {
            compute_ray_coastline_distances(&ray.profile, &ray.classes, step_m, &mut coast_dists)
        } else {
            false
        };
        for i in 1..ray.profile.len() {
            let ratio = i as f64 / (ray.profile.len() - 1) as f64;
            let pt_lat = lat + (ray.hlat - lat) * ratio;
            let pt_lon = lon + (ray.hlon - lon) * ratio;
            if score_ctx.is_covered(pt_lat, pt_lon) {
                continue;
            }
            let mut pl = pl_results[vi * rings + (i - 1)] as f64;
            pl += tx_pen;
            if has_clutter {
                pl += score_ctx.clutter_penalty(rx_height_m, ray.clutter[i], ray.classes[i]);
            }
            let is_water = if score_ctx.coastline_attenuation {
                ray_has_water && (coast_dists[i] > 0.0 || is_water_sample(None, ray.profile[i]))
            } else {
                is_water_sample(None, ray.profile[i])
            };
            let weight = score_ctx.sample_water_weight(is_water, coast_dists[i]);
            let step_m = global_range_m / (ray.profile.len() - 1) as f64;
            let sample_area_m2 = (i as f64) * step_m * step_m * (std::f64::consts::TAU / 360.0);
            score_ctx.tally_path_loss(
                pl,
                pt_lat,
                pt_lon,
                sample_area_m2,
                weight,
                site_noise_floor,
                &mut tally,
            );
        }
    }

    if let Some(mgr) = pop_mgr
        && mgr.has_loaded_data()
    {
        let pop_good = mgr.sum_population_from_area_weighted_samples(&tally.good_pts);
        let pop_fair = mgr.sum_population_from_area_weighted_samples(&tally.fair_pts);
        let pop_marg = mgr.sum_population_from_area_weighted_samples(&tally.marg_pts);
        let pop_score = pop_good * 1.0 + pop_fair * 0.5 + pop_marg * 0.1;
        tally.calculation.population = Some([pop_good, pop_fair, pop_marg]);
        tally.score = pop_score + 0.001 * tally.score;
    }

    Some(tally.into_breakdown())
}

/// Uncancellable GPU score with default water/coastline settings and no noise or population.
/// A GPU failure yields the all-zero breakdown here; use
/// [`try_evaluate_site_score_gpu_or_cpu_with_options`] to tell failure from "no coverage".
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub fn evaluate_site_score_gpu(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu: &GpuEngine,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    evaluate_site_score_gpu_with_cancel(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
        None,
        0,
    )
    .unwrap_or_default()
}

/// Uses the GPU when `gpu_opt` is given, else the CPU, with default water settings.
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub fn evaluate_site_score_gpu_or_cpu(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
) -> SiteScoreBreakdown {
    evaluate_site_score_gpu_or_cpu_with_options(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu_opt,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        None,
        DEFAULT_WATER_WEIGHT,
        DEFAULT_COASTLINE_ATTENUATION,
        DEFAULT_COASTLINE_FALLOFF_M,
        None,
    )
}

/// Like `evaluate_site_score_gpu_or_cpu` with population, water and noise options. The GPU is
/// skipped when atmospheric noise is requested, since the shader path cannot vary the noise
/// floor per receiving point.
///
/// Prefer [`try_evaluate_site_score_gpu_or_cpu_with_options`]: this wrapper collapses a failed
/// evaluation into the all-zero breakdown, which looks like a site with no coverage.
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub fn evaluate_site_score_gpu_or_cpu_with_options(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
) -> SiteScoreBreakdown {
    try_evaluate_site_score_gpu_or_cpu_with_options(
        lat,
        lon,
        global_range_m,
        frequency_mhz,
        tm,
        gpu_opt,
        tx_height_m,
        rx_height_m,
        eirp,
        ant_gain,
        sys_loss,
        snr_good,
        snr_fair,
        snr_marg,
        cov_filter,
        pop_mgr,
        water_weight,
        coastline_attenuation,
        coastline_falloff_m,
        noise,
    )
    .unwrap_or_default()
}

/// Same as [`evaluate_site_score_gpu_or_cpu_with_options`] but returns `None` when the
/// evaluation could not produce a score (the GPU path had no usable terrain or the device
/// failed), instead of an all-zero breakdown that reads as "no coverage".
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub fn try_evaluate_site_score_gpu_or_cpu_with_options(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    pop_mgr: Option<&crate::engine::population::PopulationManager>,
    water_weight: f64,
    coastline_attenuation: bool,
    coastline_falloff_m: f64,
    noise: Option<&SiteNoiseModel>,
) -> Option<SiteScoreBreakdown> {
    if let Some(gpu) =
        gpu_opt.filter(|_| noise.is_none_or(|model| model.config.atmospheric.is_none()))
    {
        evaluate_site_score_gpu_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            gpu,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            pop_mgr,
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
            noise,
            None,
            0,
        )
    } else {
        evaluate_site_score_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            pop_mgr,
            water_weight,
            coastline_attenuation,
            coastline_falloff_m,
            noise,
            None,
            0,
        )
    }
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "CPU and GPU scoring entry points mirror the same site, radio and grading inputs"
)]
pub(super) fn evaluate_site_score_gpu_or_cpu_cancellable(
    lat: f64,
    lon: f64,
    global_range_m: f64,
    frequency_mhz: f64,
    tm: &std::sync::Arc<crate::engine::terrain::TerrainManager>,
    gpu_opt: Option<&GpuEngine>,
    tx_height_m: f64,
    rx_height_m: f64,
    eirp: f64,
    ant_gain: f64,
    sys_loss: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marg: f64,
    cov_filter: Option<&ExistingCoverageFilter>,
    cancel_flag: &std::sync::atomic::AtomicU64,
    active_version: u64,
) -> Option<SiteScoreBreakdown> {
    if let Some(gpu) = gpu_opt {
        evaluate_site_score_gpu_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            gpu,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            None,
            DEFAULT_WATER_WEIGHT,
            DEFAULT_COASTLINE_ATTENUATION,
            DEFAULT_COASTLINE_FALLOFF_M,
            None,
            Some(cancel_flag),
            active_version,
        )
    } else {
        evaluate_site_score_with_cancel(
            lat,
            lon,
            global_range_m,
            frequency_mhz,
            tm,
            tx_height_m,
            rx_height_m,
            eirp,
            ant_gain,
            sys_loss,
            snr_good,
            snr_fair,
            snr_marg,
            cov_filter,
            None,
            DEFAULT_WATER_WEIGHT,
            DEFAULT_COASTLINE_ATTENUATION,
            DEFAULT_COASTLINE_FALLOFF_M,
            None,
            Some(cancel_flag),
            active_version,
        )
    }
}
