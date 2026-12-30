//! Obstruction profile composition and clutter attenuation.

use super::overlay::{PreparedOverlay, SurfaceSample, ordered_overlays};
use crate::engine::lidar::geometry;
use crate::engine::propagation::GroundPolicy;
use std::borrow::Cow;
use std::sync::Arc;

/// Diagnostic LiDAR return density along a profile.
///
/// A newtype rather than a bare `&[u8]` because the model's other per-vertex
/// byte slice is the land-cover class. The two mean entirely different things
/// and are otherwise interchangeable to the compiler, so passing one where the
/// other belongs would compile and quietly produce a wrong answer.
///
/// An empty slice means no diagnostic return-density measurement.
#[derive(Clone, Copy, Debug)]
pub struct CanopyDensity<'a>(&'a [u8]);

impl<'a> CanopyDensity<'a> {
    /// Nothing was measured anywhere along this profile.
    pub const UNMEASURED: Self = Self(&[]);

    /// `percent` holds one quantized density per profile vertex.
    pub fn new(percent: &'a [u8]) -> Self {
        Self(percent)
    }

    /// Density at one vertex as a fraction in `0.0..=1.0`, or `None` where
    /// nothing was measured there — including past the end of a short profile.
    pub fn at(self, index: usize) -> Option<f64> {
        self.0
            .get(index)
            .copied()
            .and_then(geometry::dequantize_density)
    }

    /// The first `end + 1` vertices, matching how callers slice the terrain and
    /// clutter profiles beside this one.
    pub fn upto(self, end: usize) -> Self {
        Self(&self.0[..(end + 1).min(self.0.len())])
    }
}

/// Previous interval's right half, in the original step/lane order. Reuse is
/// conditional on identical floating-point positions: independently evaluated
/// neighbouring windows can round differently, especially at raster edges.
pub(super) struct HalfIntervalSamples<T: Copy> {
    previous_index: Option<usize>,
    positions: [f64; 64],
    samples: [[Option<T>; PROFILE_STRIP_LANES.len()]; 64],
}

impl<T: Copy> HalfIntervalSamples<T> {
    pub(super) fn new() -> Self {
        Self {
            previous_index: None,
            positions: [0.0; 64],
            samples: [[None; PROFILE_STRIP_LANES.len()]; 64],
        }
    }

    pub(super) fn sample(
        &mut self,
        index: usize,
        denominator: f64,
        substeps: usize,
        mut measured_at: impl FnMut(f64, f64) -> Option<T>,
        mut push: impl FnMut(T),
    ) {
        debug_assert!((1..=64).contains(&substeps));
        let start_t = (index - 1) as f64 / denominator;
        let end_t = (index + 1) as f64 / denominator;
        for step in 1..=substeps * 2 {
            let fraction = step as f64 / (substeps * 2) as f64;
            let t = start_t + (end_t - start_t) * fraction;
            let slot = (step - 1) % substeps;
            let reuse = step <= substeps
                && self.previous_index == Some(index - 1)
                && self.positions[slot].to_bits() == t.to_bits();
            for (lane, offset) in PROFILE_STRIP_LANES.into_iter().enumerate() {
                let sample = if reuse {
                    self.samples[slot][lane]
                } else {
                    measured_at(t, offset)
                };
                if step > substeps {
                    self.samples[slot][lane] = sample;
                }
                if let Some(sample) = sample {
                    push(sample);
                }
            }
            if step > substeps {
                self.positions[slot] = t;
            }
        }
        self.previous_index = Some(index);
    }
}

/// Diagnostic return density for each profile vertex, aligned with
/// [`compose_clutter_profile`]'s output.
///
/// A vertex is [`geometry::DENSITY_NODATA`] where nothing was measured — no
/// LiDAR here, or an acquisition that never classified its ground. The same
/// sentinel is retained from cache to profile. These values are diagnostic and
/// do not currently alter the categorical RF attenuation density.
///
/// Each vertex is the *mean* of the ratios across its interval, not the 75th
/// percentile the height uses. Height asks "how tall is the tallest thing enough
/// of this interval agrees on", which is a question about the worst obstruction.
/// The ratio is averaged only to summarize the survey metadata; it is not an RF
/// material-density estimate.
pub fn compose_clutter_density(
    categorical_clutter_m: &[f64],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
) -> Vec<u8> {
    let ordered = ordered_overlays(overlays);
    let overlays = ordered.as_ref();
    let points = categorical_clutter_m.len();
    if points == 0 || overlays.is_empty() {
        return vec![geometry::DENSITY_NODATA; points];
    }
    let denominator = points.saturating_sub(1).max(1) as f64;
    let distance_m = crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
    let interval_m = distance_m / denominator;
    let finest_resolution_m = overlays
        .iter()
        .flat_map(|overlay| overlay.density.iter())
        .map(|raster| raster.resolution_m)
        .fold(5.0_f64, f64::min);
    let raster_spacing_m = (finest_resolution_m * 2.0).clamp(1.0, 5.0);
    let substeps = ((interval_m / raster_spacing_m).ceil() as usize).clamp(1, 64);

    let mid_lat = (start.0 + end.0) * 0.5;
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * mid_lat.to_radians().cos().abs().max(0.01));
    let (path_lat, path_lon) = (end.0 - start.0, geometry::normalize_lon(end.1 - start.1));
    let (path_x, path_y) = (path_lon / lon_per_m, path_lat / lat_per_m);
    let path_len = path_x.hypot(path_y).max(1e-6);
    let (normal_x, normal_y) = (-path_y / path_len, path_x / path_len);

    let measured_at = |t: f64, offset_m: f64| {
        let lat = start.0 + path_lat * t + normal_y * offset_m * lat_per_m;
        let lon = geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
        overlays
            .iter()
            .find_map(|overlay| overlay.sample_density(lat, lon))
    };

    let mut intervals = HalfIntervalSamples::new();
    (0..points)
        .map(|index| {
            let mut total = 0_u32;
            let mut count = 0_u32;
            let mut add = |percent| {
                total += u32::from(percent);
                count += 1;
            };
            if index == 0 || index + 1 == points {
                // A single lane triplet at each endpoint, as before (including
                // the one-point profile, whose sole endpoint is the start).
                let t = if index == 0 { 0.0 } else { 1.0 };
                for offset in PROFILE_STRIP_LANES {
                    if let Some(percent) = measured_at(t, offset) {
                        add(percent);
                    }
                }
            } else {
                intervals.sample(index, denominator, substeps, measured_at, add);
            }
            // Rounded rather than truncated. No measured samples retain NODATA.
            match (total + count / 2).checked_div(count) {
                Some(mean) => mean as u8,
                None => geometry::DENSITY_NODATA,
            }
        })
        .collect()
}

/// Replaces categorical clutter heights wherever one of the prepared LiDAR
/// overlays has both a DSM and a DTM sample. Every consumer uses the same
/// deterministic crop precedence and searches past missing cells.
///
/// The result is the top of the clutter layer above bare earth. It is *not*
/// added to the terrain profile — see [`foliage_loss_db`] for why, and for what
/// happens to it instead. Uses the default ground policy; see
/// [`compose_clutter_profile_with_policy`] for calculations that captured their own.
pub fn compose_clutter_profile(
    categorical_clutter_m: &[f64],
    land_cover_classes: &[u8],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
) -> Vec<f64> {
    compose_clutter_profile_with_policy(
        categorical_clutter_m,
        land_cover_classes,
        start,
        end,
        overlays,
        GroundPolicy::default(),
    )
}

/// Compose using the policy captured for this calculation, never global state.
///
/// Returns one clutter height in meters per input vertex: the categorical value is kept where
/// no overlay covers the vertex or the cell is NODATA. Interior vertices summarise the strip
/// spanning their neighbours (see `interval_obstruction_height`); terminals use the
/// terminal sampler instead.
pub fn compose_clutter_profile_with_policy(
    categorical_clutter_m: &[f64],
    land_cover_classes: &[u8],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
    policy: GroundPolicy,
) -> Vec<f64> {
    compose_clutter_profile_with_coverage(
        categorical_clutter_m,
        land_cover_classes,
        start,
        end,
        overlays,
        policy,
    )
    .0
}

/// Return the usual composed values and which vertices had usable measured
/// coverage in their sampled corridor, for lower-priority modeled fallbacks.
pub(crate) fn compose_clutter_profile_with_coverage(
    categorical_clutter_m: &[f64],
    land_cover_classes: &[u8],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
    policy: GroundPolicy,
) -> (Vec<f64>, Vec<bool>) {
    let ordered = ordered_overlays(overlays);
    let overlays = ordered.as_ref();
    let points = categorical_clutter_m.len();
    if points == 0 || overlays.is_empty() {
        return (categorical_clutter_m.to_vec(), vec![false; points]);
    }
    let denominator = points.saturating_sub(1).max(1) as f64;
    let distance_m = crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
    let interval_m = distance_m / denominator;
    // ITM profiles are normally spaced around 30 m. Sampling the cached DSM
    // only at those vertices would miss a house-sized obstruction even though
    // the raster has it, so each vertex summarises the raster across its own
    // interval instead — see `interval_obstruction_height`.
    let finest_resolution_m = overlays
        .iter()
        .flat_map(|overlay| overlay.obstruction.iter())
        .map(|raster| raster.resolution_m)
        .fold(5.0_f64, f64::min);
    let raster_spacing_m = (finest_resolution_m * 2.0).clamp(1.0, 5.0);
    let substeps = ((interval_m / raster_spacing_m).ceil() as usize).clamp(1, 64);
    // Offsets perpendicular to the path, in degrees, so each vertex summarises
    // a strip rather than a line. A percentile taken along the center line
    // alone still reads high wherever one crown overhangs it; widening the
    // sample to the corridor is what turns the statistic into a measure of how
    // much of the corridor is actually occupied.
    let mid_lat = (start.0 + end.0) * 0.5;
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * mid_lat.to_radians().cos().abs().max(0.01));
    let (path_lat, path_lon) = (end.0 - start.0, geometry::normalize_lon(end.1 - start.1));
    let (path_x, path_y) = (path_lon / lon_per_m, path_lat / lat_per_m);
    let path_len = path_x.hypot(path_y).max(1e-6);
    let (normal_x, normal_y) = (-path_y / path_len, path_x / path_len);

    let measured_at = |t: f64, offset_m: f64| {
        let lat = start.0 + path_lat * t + normal_y * offset_m * lat_per_m;
        let lon = geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
        let profile_index = (t * denominator).round() as usize;
        let class = land_cover_classes.get(profile_index).copied().unwrap_or(0);
        let fallback = categorical_clutter_m
            .get(profile_index)
            .copied()
            .unwrap_or(0.0);
        match sample_overlays_with_policy(overlays, lat, lon, policy) {
            SurfaceSample::Measured(height) => {
                Some((class_aware_surface_height(class, height, fallback), true))
            }
            SurfaceSample::MissingData => Some((fallback, false)),
            SurfaceSample::OutsideFootprint => None,
        }
    };
    let mut samples = Vec::with_capacity(substeps * 2 * PROFILE_STRIP_LANES.len());
    let mut result = Vec::with_capacity(points);
    let mut measured = Vec::with_capacity(points);
    let mut intervals = HalfIntervalSamples::new();
    for (index, fallback) in categorical_clutter_m.iter().enumerate() {
        if index == 0 || index + 1 == points {
            let t = index as f64 / denominator;
            let class = land_cover_classes.get(index).copied().unwrap_or(0);
            let lat = start.0 + (end.0 - start.0) * t;
            let lon = geometry::interpolate_lon(start.1, end.1, t);
            let height = terminal_surface_height_with_policy(overlays, lat, lon, policy);
            measured.push(height.is_some());
            result.push(
                height
                    .map(|height| class_aware_surface_height(class, height, *fallback))
                    .unwrap_or(*fallback),
            );
            continue;
        }
        let mut any_measured = false;
        samples.clear();
        intervals.sample(
            index,
            denominator,
            substeps,
            measured_at,
            |(height, is_measured)| {
                any_measured |= is_measured;
                samples.push(height);
            },
        );
        result.push(interval_obstruction_height_slice(&mut samples).unwrap_or(*fallback));
        measured.push(any_measured);
    }
    (result, measured)
}

/// Add the lower-priority global estimate at profile vertices only. The
/// terrain sample carries the actual source selected at each vertex.
#[derive(Clone, Copy, Default)]
pub(crate) struct CoarseObstructionUse {
    pub estimated: bool,
    pub surface_suppressed: bool,
    pub missing: bool,
}

pub(crate) struct CoarseProfile<'a> {
    pub samples: &'a [crate::engine::terrain::ElevationSample],
    pub classes: &'a [u8],
    pub start: (f64, f64),
    pub end: (f64, f64),
    pub measured: &'a [bool],
    pub clutter: &'a mut [f64],
    pub active: &'a dyn Fn() -> bool,
}

pub(crate) fn apply_coarse_obstruction_fallback(
    terrain: &crate::engine::terrain::TerrainManager,
    profile: CoarseProfile<'_>,
) -> CoarseObstructionUse {
    apply_coarse_obstruction_with(profile, |lat, lon, ground| {
        terrain.coarse_obstruction_height(lat, lon, ground, false)
    })
}

pub(super) fn apply_coarse_obstruction_with(
    profile: CoarseProfile<'_>,
    sample_estimate: impl Fn(f64, f64, crate::engine::terrain::ElevationSample) -> Option<f64>,
) -> CoarseObstructionUse {
    let CoarseProfile {
        samples,
        classes,
        start,
        end,
        measured,
        clutter,
        active,
    } = profile;
    let mut used = CoarseObstructionUse::default();
    let denominator = clutter.len().saturating_sub(1).max(1) as f64;
    for (index, height) in clutter.iter_mut().enumerate() {
        if !active() || !crate::engine::download_tracker::current_task_active() {
            break;
        }
        let Some(&ground) = samples.get(index) else {
            break;
        };
        // GLO-30 is already a surface. Charging an additional obstruction
        // above that same surface would count its canopy/buildings twice.
        if ground.source == crate::engine::terrain::ElevationSource::Glo30 {
            used.surface_suppressed |= *height != 0.0;
            *height = 0.0;
            continue;
        }
        if measured.get(index).copied().unwrap_or(true) {
            continue;
        }
        let class = classes.get(index).copied().unwrap_or(0);
        if matches!(
            crate::engine::landcover::LandCoverConfig::effective_class(class),
            crate::engine::landcover::LandCoverClass::OpenWater
                | crate::engine::landcover::LandCoverClass::PerennialIceSnow
        ) {
            continue;
        }
        let fraction = index as f64 / denominator;
        let lat = start.0 + (end.0 - start.0) * fraction;
        let lon = geometry::interpolate_lon(start.1, end.1, fraction);
        let lon = if lon == 180.0 { -180.0 } else { lon };
        if let Some(estimate) = sample_estimate(lat, lon, ground) {
            if !active() {
                break;
            }
            *height = class_aware_surface_height(class, estimate, *height);
            used.estimated = true;
        } else if ground.source == crate::engine::terrain::ElevationSource::Gedtm30 {
            used.missing = true;
        }
    }
    used
}

/// Inputs have already been ordered at the composition/context boundary.
#[cfg(test)]
pub(super) fn sample_overlays(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
) -> SurfaceSample {
    sample_overlays_with_policy(overlays, lat, lon, GroundPolicy::default())
}

pub(super) fn sample_overlays_with_policy(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> SurfaceSample {
    let mut any_missing = false;
    for surface in overlays {
        match surface.sample_obstruction_height_with_policy(lat, lon, policy) {
            SurfaceSample::Measured(height) => return SurfaceSample::Measured(height),
            SurfaceSample::MissingData => any_missing = true,
            SurfaceSample::OutsideFootprint => {}
        }
    }
    if any_missing {
        SurfaceSample::MissingData
    } else {
        SurfaceSample::OutsideFootprint
    }
}

/// Excess loss from a ray passing *through* measured clutter, in dB.
///
/// # Why clutter is not terrain
///
/// A path model treats its elevation profile as opaque ground and diffracts
/// over it. Adding measured clutter to that profile therefore asserts that a
/// suburb is a solid ridge at canopy height — and at UHF it plainly is not. A
/// tree crown and a house are both mostly air with scatterers in it; what they
/// do to a 900 MHz signal is attenuate it roughly in proportion to how much of
/// them the ray actually crosses, not eclipse it.
///
/// The measured cost of getting this wrong, on a 911 MHz transect
/// over 600 m with 10 m and 8 m antennas: clutter as terrain gave 148.4 dB
/// against a free-space 87.2 dB — 61 dB of excess for a link that measures as
/// usable. Bare earth plus this traversal term lands where an Okumura-Hata
/// suburban estimate does.
///
/// This also brings the ITM path in line with how P.1812 has always worked
/// here: a bare-earth profile plus clutter *loss*, never clutter as ground.
///
/// # Model
///
/// The ray is the straight line between the two antennas in profile space. For
/// each step, only the fraction where the ray is between the ground and the
/// top of the clutter counts as distance travelled through it. Each sample's
/// land-cover class applies up to the midpoint with the next sample. Total depth is
/// converted with the same saturating curve used for a terminal standing in its
/// own clutter, because it is the same physics: loss grows quickly at first and
/// then levels off as scattered energy takes over from the direct ray.
///
/// Earth curvature is ignored: over the few kilometers where measured clutter
/// exists at all, the bulge is under a meter and the clutter layer is tens.
///
/// Returns 0 for mismatched or too-short profiles. `terrain_m` is bare earth and `clutter_m` the
/// height above it, both per vertex at `step_m` spacing. The measured-density argument is
/// accepted but deliberately ignored; attenuation stays on the land-cover rates.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep parallel profile slices borrowed and preserve the public loss kernel arguments"
)]
pub fn foliage_loss_db(
    terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    _measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let points = terrain_m.len();
    if points < 2 || clutter_m.len() != points || step_m <= 0.0 {
        return 0.0;
    }
    let tx_absolute = terrain_m[0] + tx_height_agl_m;
    let rx_absolute = terrain_m[points - 1] + rx_height_agl_m;

    let ray_at = |index: usize| {
        let t = index as f64 / (points - 1) as f64;
        tx_absolute + (rx_absolute - tx_absolute) * t
    };

    let rate_at = |index: usize| {
        let class = land_cover_classes.get(index).copied().unwrap_or(0);
        HORIZONTAL_ATTENUATION_SCALE * config.clutter_attenuation_rate(class)
    };
    let clearance_at = |index: usize| {
        let ground = ray_at(index) - terrain_m[index];
        [ground, ground - clutter_m[index].max(0.0)]
    };
    // Attenuation uses the land-cover model. LiDAR return ratios are retained
    // as diagnostics until there is a pulse-aware attenuation estimator.
    let mut linear = 0.0;
    let mut near_rate = rate_at(0);
    let mut near = clearance_at(0);
    for index in 0..points - 1 {
        let far_rate = rate_at(index + 1);
        let far = clearance_at(index + 1);
        let weighted_fraction = if near_rate == far_rate {
            if near_rate > 0.0 {
                near_rate * foliage_fraction(near, far)
            } else {
                0.0
            }
        } else {
            let middle = [near[0].midpoint(far[0]), near[1].midpoint(far[1])];
            (near_rate * foliage_fraction(near, middle) + far_rate * foliage_fraction(middle, far))
                * 0.5
        };
        linear += weighted_fraction * step_m;
        near = far;
        near_rate = far_rate;
    }

    // Saturating in the *total* rather than per class, so splitting a path
    // across two similar classes cannot cost more than crossing one of them.
    if linear <= 0.0 {
        return 0.0;
    }
    MAX_PATH_FOLIAGE_DB * (1.0 - (-linear / MAX_PATH_FOLIAGE_DB).exp())
}

fn foliage_fraction(near: [f64; 2], far: [f64; 2]) -> f64 {
    // The segment below bare ground is a subset of the segment below canopy.
    // Bare-earth propagation already accounts for that obstruction.
    let fraction_below = |a: f64, b: f64| {
        if a <= 0.0 && b <= 0.0 {
            1.0
        } else if a > 0.0 && b > 0.0 {
            0.0
        } else {
            a.min(b).abs() / (a - b).abs().max(f64::EPSILON)
        }
    };
    (fraction_below(near[1], far[1]) - fraction_below(near[0], far[0])).max(0.0)
}

/// Converts the per-class clutter rate into an along-path specific attenuation.
///
/// The configured rates describe a terminal climbing *vertically* out of the
/// stuff it stands in, over a few meters of genuinely solid canopy. A ray
/// crossing a suburb horizontally is a different problem: most of the distance
/// below canopy height is air between trunks, over roofs and along streets, and
/// charging the vertical rate for hundreds of meters of it saturates any
/// ceiling instantly — which makes the term a flat penalty rather than a model
/// that responds to antenna height.
///
/// A tenth of the vertical rate puts the result where ITU-R P.833 measures
/// specific attenuation through woodland at 1 GHz, roughly 0.08-0.12 dB/m:
/// Developed Medium Intensity lands at 0.105 dB/m and Evergreen Forest at
/// 0.085 dB/m.
pub(super) const HORIZONTAL_ATTENUATION_SCALE: f64 = 0.1;

/// Ceiling on the excess loss a ray can pick up crossing clutter, in dB.
///
/// Higher than the per-terminal ceiling because a path can cross far more
/// vegetation than a terminal stands in, but still bounded: beyond a few tens
/// of dB the signal arriving through a canopy is dominated by scatter and
/// diffraction around it rather than by the attenuated direct ray, and a linear
/// extrapolation stops describing anything real.
pub const MAX_PATH_FOLIAGE_DB: f64 = 30.0;

/// Total excess loss from measured clutter, in dB, to add to a bare-earth
/// result.
///
/// # Two ways past a tree
///
/// A signal meeting vegetation has two routes and takes both: it can push
/// *through*, arriving attenuated, or diffract *over* the canopy top. Modeling
/// only the first makes tall continuous forest nearly free, because the through
/// term is deliberately bounded. Modeling only the second is the mistake this
/// module started with — it turns scattered suburban conifers into a solid
/// ridge and costs 60 dB that no measured link exhibits.
///
/// So both are evaluated and combined as powers. Whichever route loses less
/// dominates, which is what the physics does:
///
/// - Scattered trees over open ground: pushing through costs a few dB and wins,
///   and the canopy never behaves like terrain.
/// - Continuous 60 m fir with antennas beneath it: pushing through saturates,
///   and going over the top is what actually carries the signal — so the
///   diffraction geometry decides the answer, as it should.
///
/// The saturation ceiling on the through term is what makes this consistent
/// rather than arbitrary. ITU-R P.833 caps in-woodland excess loss for exactly
/// this reason: past a few tens of dB the energy arriving has diffracted over
/// the canopy rather than penetrated it. Capping one route and then explicitly
/// computing the other is the same statement, made twice.
///
/// See "Two ways past a tree" in docs/concepts/clutter-and-lidar.md.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep parallel profile slices borrowed and preserve the public loss kernel arguments"
)]
pub fn clutter_excess_db(
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_with_settings(
        &crate::engine::propagation::settings(),
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

/// [`clutter_excess_db`] with the propagation settings captured by the calculation, which the
/// over-the-canopy route is evaluated under. `bare_loss_db` is the bare-earth path loss; the
/// result is the non-negative extra loss in dB, or 0 for bad input or a ray clear of the canopy.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep parallel profile slices borrowed and preserve the public loss kernel arguments"
)]
pub fn clutter_excess_db_with_settings(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_impl(
        settings,
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        None,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

/// Evaluate clutter excess with a reusable canopy profile. Each canopy vertex
/// must equal `bare_terrain_m[i] + clutter_m[i].max(0.0)`, with all three
/// profiles sliced to the same prefix. Mismatched profile lengths return zero.
#[expect(
    clippy::too_many_arguments,
    reason = "Keep parallel profile slices borrowed and preserve the public loss kernel arguments"
)]
pub fn clutter_excess_db_with_canopy(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    canopy_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_impl(
        settings,
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        Some(canopy_m),
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

#[expect(
    clippy::too_many_arguments,
    reason = "Keep parallel profile slices borrowed and preserve the public loss kernel arguments"
)]
fn clutter_excess_db_impl(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    canopy_m: Option<&[f64]>,
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let points = bare_terrain_m.len();
    if points < 2
        || clutter_m.len() != points
        || canopy_m.is_some_and(|canopy| canopy.len() != points)
        || !bare_loss_db.is_finite()
    {
        return 0.0;
    }

    let through_excess = foliage_loss_db(
        bare_terrain_m,
        clutter_m,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        config,
    );
    // A ray clear of the canopy for the whole path is not obstructed by it at
    // all, so there is no over-the-top route to evaluate and nothing to add.
    if through_excess <= 0.0 {
        return 0.0;
    }

    // The over-the-top route: the canopy is the diffracting surface, and each
    // terminal sits at its height above that surface rather than above ground.
    let canopy = match canopy_m {
        Some(canopy) => Cow::Borrowed(canopy),
        None => Cow::Owned(
            bare_terrain_m
                .iter()
                .zip(clutter_m)
                .map(|(ground, clutter)| ground + clutter.max(0.0))
                .collect::<Vec<f64>>(),
        ),
    };
    let over_tx = (tx_height_agl_m - clutter_m[0].max(0.0)).max(1.0);
    let over_rx = (rx_height_agl_m - clutter_m[points - 1].max(0.0)).max(1.0);
    // Reaching the over-the-top route costs whatever it takes to climb out of
    // the canopy at each end. Without this a terminal buried under continuous
    // forest would get the over-the-top answer for free, which is how a radio
    // under sixty meters of fir ends up looking the same as one on a mast.
    let immersion = terminal_immersion_db(
        tx_height_agl_m,
        clutter_m[0],
        land_cover_classes.first().copied().unwrap_or(0),
        config,
    ) + terminal_immersion_db(
        rx_height_agl_m,
        clutter_m[points - 1],
        land_cover_classes.last().copied().unwrap_or(0),
        config,
    );
    let over_loss = crate::engine::propagation::calculate_path_loss_with_settings(
        settings, freq_mhz, over_tx, over_rx, step_m, &canopy,
    )
    .path_loss_db
        + immersion;

    let through_loss = bare_loss_db + through_excess;
    let combined = if over_loss.is_finite() {
        combine_paths_db(through_loss, over_loss)
    } else {
        through_loss
    };
    // Clutter can only ever cost signal, never create it.
    (combined - bare_loss_db).max(0.0)
}

/// Loss for a terminal climbing vertically out of the clutter it stands in.
///
/// This is charged only against the over-the-top route, which is unreachable
/// until the signal is above the canopy. It is a genuinely vertical traversal
/// through a few tens of meters of the real thing, so it uses the class rate
/// directly rather than the reduced along-path figure.
pub(super) fn terminal_immersion_db(
    height_agl_m: f64,
    clutter_m: f64,
    class_value: u8,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let depth = (clutter_m.max(0.0) - height_agl_m).max(0.0);
    let rate = config.clutter_attenuation_rate(class_value);
    if depth <= 0.0 || rate <= 0.0 {
        return 0.0;
    }
    MAX_TERMINAL_IMMERSION_DB * (1.0 - (-rate * depth / MAX_TERMINAL_IMMERSION_DB).exp())
}

/// Ceiling on what climbing out of local clutter can cost one terminal, in dB.
pub(super) const MAX_TERMINAL_IMMERSION_DB: f64 = 18.0;

/// Combines two independent propagation routes by summing their powers.
///
/// Two equal routes arrive 3 dB stronger than either alone; a route 10 dB weaker
/// than the other contributes about 0.4 dB. Taking the smaller loss outright
/// would be the cruder version of this and would step discontinuously as the
/// two cross over.
pub(super) fn combine_paths_db(a_db: f64, b_db: f64) -> f64 {
    let (stronger, weaker) = if a_db <= b_db {
        (a_db, b_db)
    } else {
        (b_db, a_db)
    };
    stronger - 10.0 * (1.0 + 10.0_f64.powf(-(weaker - stronger) / 10.0)).log10()
}

/// Cross-path offsets sampled for every profile vertex, in meters.
///
/// A six-meter strip across the corridor, which is the width the link geometry
/// already cares about. Three lanes over ~30 along-path steps give roughly 90
/// samples per vertex — ample for a stable percentile without multiplying the
/// projection work by more than three.
pub(super) const PROFILE_STRIP_LANES: [f64; 3] = [-3.0, 0.0, 3.0];

/// Which point of an interval's surface distribution becomes its profile height.
///
/// A path model treats each profile vertex as terrain that extends across the
/// path, so whatever goes here is effectively an opaque wall for the length of
/// the interval. The tallest single return is the wrong choice for that: one
/// conifer overhanging the line turns sixty meters of open street into a
/// thirty-meter ridge.
///
/// A measured transect makes the size of that error concrete. Taking the
/// maximum produced a mean profile height of 16.4 m and put 14 of 21 vertices
/// above a 10 m antenna; the same transect at this percentile averages 8.0 m
/// with 9 above. Through ITM at 911 MHz over 600 m that is 148.4 dB against
/// 122.1 dB — a 26 dB difference on a link that measures as usable, and the
/// difference between a red link and a green one.
pub(super) const PROFILE_OBSTRUCTION_PERCENTILE: f64 = 0.75;

/// Representative obstruction height for one profile interval.
///
/// Returns `None` when the interval has no measured surface at all, so the
/// caller keeps its categorical clutter rather than inventing open ground.
#[cfg(test)]
pub(super) fn interval_obstruction_height(mut samples: Vec<f64>) -> Option<f64> {
    interval_obstruction_height_slice(&mut samples)
}

/// Selects the [`PROFILE_OBSTRUCTION_PERCENTILE`] height in place, reordering the samples.
/// An empty interval returns `None` so the caller can keep its categorical clutter estimate.
pub(super) fn interval_obstruction_height_slice(samples: &mut [f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let rank = ((samples.len() - 1) as f64 * PROFILE_OBSTRUCTION_PERCENTILE).round() as usize;
    let (_, val, _) = samples.select_nth_unstable_by(rank, f64::total_cmp);
    Some(*val)
}

/// Radius searched around a terminal for the surface it actually stands on.
pub(super) const TERMINAL_SEARCH_RADIUS_M: f64 = 5.0;
/// Which point of the local surface distribution represents a terminal.
pub(super) const TERMINAL_PERCENTILE: f64 = 0.25;

/// Representative surface height at a terminal.
///
/// An interior profile point takes the strip's upper percentile. A terminal is
/// the opposite problem: the question is not "what is the tallest thing here"
/// but "what is the antenna standing in". The tallest return inside a single
/// one-meter cell is often a tree the radio is beside rather than under, and
/// taking it makes the terminal pay for clutter it is not actually inside.
///
/// A low percentile of the surface within a few meters answers the real
/// question, and it is far steadier: adjacent sample points stop swinging
/// between a canopy top and open ground.
#[cfg(test)]
pub(super) fn terminal_surface_height(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
) -> Option<f64> {
    terminal_surface_height_with_policy(overlays, lat, lon, GroundPolicy::default())
}

/// Low-percentile surface height over a 1 m grid inside a 5 m circle around the terminal, or
/// the exact cell's height when nothing nearby is measured. `None` when no overlay has a policy-
/// usable height there, so the caller keeps its categorical clutter.
pub(super) fn terminal_surface_height_with_policy(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<f64> {
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * lat.to_radians().cos().abs().max(0.01));
    let radius = TERMINAL_SEARCH_RADIUS_M;
    let step = 1.0_f64;

    let mut samples = Vec::new();
    let mut offset = -radius;
    while offset <= radius + f64::EPSILON {
        let mut across = -radius;
        while across <= radius + f64::EPSILON {
            if offset * offset + across * across <= radius * radius + f64::EPSILON {
                let sample_lat = lat + offset * lat_per_m;
                let sample_lon = geometry::normalize_lon(lon + across * lon_per_m);
                if let SurfaceSample::Measured(height) =
                    sample_overlays_with_policy(overlays, sample_lat, sample_lon, policy)
                {
                    samples.push(height);
                }
            }
            across += step;
        }
        offset += step;
    }

    if samples.is_empty() {
        // Nothing measured nearby at all: fall back to the exact cell so a
        // terminal just inside a surface edge still uses LiDAR when it has it.
        return match sample_overlays_with_policy(overlays, lat, lon, policy) {
            SurfaceSample::Measured(height) => Some(height),
            _ => None,
        };
    }
    let rank = ((samples.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
    let (_, val, _) = samples.select_nth_unstable_by(rank, f64::total_cmp);
    Some(*val)
}

/// Applies the categorical semantics without throwing away the measured
/// height. Open water and permanent ice are the exceptions: maximum-return
/// LiDAR there is commonly transient water/ice noise rather than durable RF
/// clutter, so those classes retain their configured categorical fallback.
/// Otherwise the measured height is clamped to 0..=150 m (non-finite input uses the fallback).
/// The 150 m storage-side clamp is intentionally lower than the planning ceilings
/// `MAX_SURFACE_CLUTTER_M` / `MAX_DENSE_URBAN_SURFACE_CLUTTER_M`; see the latter.
pub(super) fn class_aware_surface_height(class_value: u8, measured_m: f64, fallback_m: f64) -> f64 {
    use crate::engine::landcover::LandCoverClass;

    if !measured_m.is_finite() {
        return fallback_m;
    }
    match crate::engine::landcover::LandCoverConfig::effective_class(class_value) {
        LandCoverClass::OpenWater | LandCoverClass::PerennialIceSnow => fallback_m,
        // Reject impossible single-return spikes while retaining tall trees and
        // high-rise structures. PDAL has already removed classified noise.
        _ => measured_m.clamp(0.0, 150.0),
    }
}
