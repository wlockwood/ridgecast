//! Immutable, worker-built diagnostics shared by desktop and headless paths.
use crate::engine::parallel::LinkEvaluation;
use crate::graph::models::{HeightReference, ResolvedNodeProfile};
use std::sync::Arc;

pub(crate) const EFFECTIVE_EARTH_RADIUS_M: f64 = 8_493_000.0;

pub(crate) struct ProfileSnapshot {
    pub input: crate::link_eval::ProfileInput,
    pub terrain_config: crate::engine::terrain::TerrainManagerConfig,
    pub ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    pub evaluation: Arc<LinkEvaluation>,
    pub geometry: ProfileGeometry,
    pub budgets: [Result<DirectionalBudget, String>; 2],
    pub surface_classes: Vec<u8>,
}

#[derive(Clone, Debug)]
pub(crate) struct DirectionalBudget {
    pub budget: crate::headless::link::PathBudget,
    pub noise: Option<crate::engine::ambient_noise::NoiseFloorExplanation>,
}

#[derive(Clone, Debug)]
pub(crate) struct ProfileEndpoint {
    pub node: ResolvedNodeProfile,
    pub ground_m: f64,
    pub surface_m: f64,
    pub antenna_m: f64,
}
impl ProfileEndpoint {
    pub fn configured_height_m(&self) -> f64 {
        self.node.antenna_height_agl
    }
    pub fn height_reference(&self) -> HeightReference {
        self.node.antenna_height_reference
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ProfileSample {
    pub index: usize,
    pub distance_from_a_m: f64,
    pub ground_m: f64,
    pub surface_m: f64,
    pub los_gap_m: f64,
    pub fresnel60_gap_m: Option<f64>,
    pub clearance_ratio: Option<f64>,
    pub class: u8,
}

#[derive(Clone, Debug)]
pub(crate) struct ProfileGeometry {
    pub endpoints: [ProfileEndpoint; 2],
    pub samples: Vec<ProfileSample>,
    pub direct_ray_clear: Option<bool>,
    pub minimum_clearance_ratio: Option<f64>,
    pub limiting_gap_index: Option<usize>,
    pub limiting_ratio_index: Option<usize>,
}

/// Physical chart coordinates shared by the desktop and web profiles.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ProfileFrame {
    pub(crate) path_length_m: f64,
    /// Draw actual terrain elevation and bend the rays instead of the ground.
    pub(crate) flatten: bool,
}

impl ProfileFrame {
    pub(crate) fn bulge_m(&self, x: f64) -> f64 {
        (x * (self.path_length_m - x)) / (2.0 * EFFECTIVE_EARTH_RADIUS_M)
    }

    pub(crate) fn terrain_y(&self, x: f64, elevation_m: f64) -> f64 {
        if self.flatten {
            elevation_m
        } else {
            elevation_m + self.bulge_m(x)
        }
    }

    pub(crate) fn ray_y(&self, x: f64, chord_height_m: f64) -> f64 {
        if self.flatten {
            chord_height_m - self.bulge_m(x)
        } else {
            chord_height_m
        }
    }

    pub(crate) fn ray_sample(
        &self,
        sample: &ProfileSample,
        endpoints: &[ProfileEndpoint; 2],
        fresnel_factor: f64,
    ) -> f64 {
        let x = sample.distance_from_a_m;
        let ray = self.chord_height(x, endpoints);
        let radius = sample
            .fresnel60_gap_m
            .map_or(0.0, |gap| (sample.los_gap_m - gap) / 0.6);
        self.ray_y(x, ray + fresnel_factor * radius)
    }

    fn chord_height(&self, x: f64, endpoints: &[ProfileEndpoint; 2]) -> f64 {
        endpoints[0].antenna_m
            + (endpoints[1].antenna_m - endpoints[0].antenna_m) * x / self.path_length_m
    }
}
pub(crate) struct ProfileGeometrySummary {
    pub endpoints: [ProfileEndpoint; 2],
    pub direct_ray_clear: Option<bool>,
    pub minimum_clearance_ratio: Option<f64>,
    pub limiting_gap_index: Option<usize>,
    pub limiting_ratio_index: Option<usize>,
}
pub(crate) struct ProfileDiagnosticsRequest<'a> {
    pub evaluation: &'a LinkEvaluation,
    pub endpoints: &'a [ResolvedNodeProfile; 2],
    pub configured_heights_m: [f64; 2],
}

pub(crate) fn analyze_profile(
    request: ProfileDiagnosticsRequest<'_>,
    canceled: &dyn Fn() -> bool,
) -> Result<ProfileGeometry, String> {
    let mut samples = Vec::with_capacity(request.evaluation.profile.len());
    let summary = analyze(request, canceled, Some(&mut samples))?;
    Ok(ProfileGeometry {
        endpoints: summary.endpoints,
        samples,
        direct_ray_clear: summary.direct_ray_clear,
        minimum_clearance_ratio: summary.minimum_clearance_ratio,
        limiting_gap_index: summary.limiting_gap_index,
        limiting_ratio_index: summary.limiting_ratio_index,
    })
}

pub(crate) fn analyze_profile_summary(
    request: ProfileDiagnosticsRequest<'_>,
    canceled: &dyn Fn() -> bool,
) -> Result<ProfileGeometrySummary, String> {
    analyze(request, canceled, None)
}

fn analyze(
    request: ProfileDiagnosticsRequest<'_>,
    canceled: &dyn Fn() -> bool,
    mut samples: Option<&mut Vec<ProfileSample>>,
) -> Result<ProfileGeometrySummary, String> {
    let eval = request.evaluation;
    let n = eval.profile.len();
    if canceled() {
        return Err("Profile diagnostics canceled".into());
    }
    if n < 2
        || eval.terrain_profile.len() != n
        || eval.clutter_profile.len() != n
        || eval.landcover_classes.len() != n
        || !eval.distance_m.is_finite()
        || eval.distance_m <= 0.
        || !eval.freq_mhz.is_finite()
        || eval.freq_mhz <= 0.
        || !request.configured_heights_m.into_iter().all(f64::is_finite)
        || !eval
            .profile
            .iter()
            .chain(&eval.terrain_profile)
            .chain(&eval.clutter_profile)
            .copied()
            .all(f64::is_finite)
    {
        return Err("Incomplete or non-finite path geometry".into());
    }
    let endpoints = std::array::from_fn(|i| {
        let index = if i == 0 { 0 } else { n - 1 };
        let mut node = request.endpoints[i].clone();
        node.antenna_height_agl = request.configured_heights_m[i];
        let ground_m = eval.terrain_profile[index];
        let surface_m = ground_m + eval.clutter_profile[index].max(0.);
        let antenna_m = ground_m + node.height_agl_over(eval.clutter_profile[index]);
        ProfileEndpoint {
            node,
            ground_m,
            surface_m,
            antenna_m,
        }
    });
    if endpoints
        .iter()
        .any(|end| !end.surface_m.is_finite() || !end.antenna_m.is_finite())
    {
        return Err("Non-finite resolved antenna or surface elevation".into());
    }
    let mut ray_clear = true;
    let mut minimum_ratio = None;
    let mut minimum_gap = f64::INFINITY;
    let mut gap_index = None;
    let mut ratio_index = None;
    let frame = ProfileFrame {
        path_length_m: eval.distance_m,
        flatten: false,
    };
    for index in 0..n {
        if index % 64 == 0 && canceled() {
            return Err("Profile diagnostics canceled".into());
        }
        let x = index as f64 * eval.distance_m / (n - 1) as f64;
        let ground_m = eval.terrain_profile[index];
        let surface_m = ground_m + eval.clutter_profile[index].max(0.);
        let ray = frame.chord_height(x, &endpoints);
        let bulge = frame.bulge_m(x);
        let los_gap_m = ray - surface_m - bulge;
        if !surface_m.is_finite() || !los_gap_m.is_finite() {
            return Err("Non-finite derived path geometry".into());
        }
        // Contact is obstructed. Fresnel endpoints have zero radius and are
        // tested for mast placement separately instead of dividing by zero.
        ray_clear &= los_gap_m > 0.;
        let radius =
            crate::engine::link_budget::fresnel_radius_m(eval.freq_mhz, x, eval.distance_m - x);
        let (fresnel60_gap_m, clearance_ratio) = if index > 0 && index < n - 1 && radius > 0. {
            let gap = los_gap_m - 0.6 * radius;
            let ratio = los_gap_m / radius;
            if gap < minimum_gap {
                minimum_gap = gap;
                gap_index = Some(index);
            }
            if minimum_ratio.is_none_or(|minimum| ratio < minimum) {
                minimum_ratio = Some(ratio);
                ratio_index = Some(index);
            }
            (Some(gap), Some(ratio))
        } else {
            (None, None)
        };
        if let Some(out) = &mut samples {
            out.push(ProfileSample {
                index,
                distance_from_a_m: x,
                ground_m,
                surface_m,
                los_gap_m,
                fresnel60_gap_m,
                clearance_ratio,
                class: eval.landcover_classes[index],
            });
        }
    }
    // Ratios exclude the zero-radius endpoints; mast placement is represented
    // separately by the endpoints and direct-ray verdict.
    Ok(ProfileGeometrySummary {
        endpoints,
        // Two endpoints can prove bad mast placement, but cannot establish
        // interior-path clearance without any interior samples.
        direct_ray_clear: if n == 2 && ray_clear {
            None
        } else {
            Some(ray_clear)
        },
        minimum_clearance_ratio: minimum_ratio,
        limiting_gap_index: gap_index,
        limiting_ratio_index: ratio_index,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> (LinkEvaluation, [ResolvedNodeProfile; 2]) {
        let endpoints = [
            crate::headless::link::default_receiver(),
            crate::headless::link::default_receiver(),
        ];
        let eval = LinkEvaluation {
            propagation: Default::default(),
            surface_status: Default::default(),
            path_loss_db: 100.,
            distance_m: 1000.,
            profile: vec![100.; 5],
            terrain_profile: vec![100.; 5],
            clutter_profile: vec![0.; 5],
            landcover_classes: vec![0; 5],
            landcover_loss_db: 0.,
            tx_height_m: 3.,
            rx_height_m: 3.,
            freq_mhz: 915.,
            terrain_source_summary: "test".into(),
            provenance: crate::engine::propagation::PredictionProvenance::new(
                crate::engine::propagation::PredictionMethod::ItmLongleyRice,
            ),
        };
        (eval, endpoints)
    }
    fn geometry(
        eval: &LinkEvaluation,
        ends: &[ResolvedNodeProfile; 2],
        heights: [f64; 2],
    ) -> Result<ProfileGeometry, String> {
        analyze_profile(
            ProfileDiagnosticsRequest {
                evaluation: eval,
                endpoints: ends,
                configured_heights_m: heights,
            },
            &|| false,
        )
    }
    #[test]
    fn link_profile_surface_mounting_reference() {
        let (mut eval, mut ends) = fixture();
        eval.clutter_profile[0] = 20.;
        ends[0].antenna_height_reference = HeightReference::Surface;
        assert_eq!(
            geometry(&eval, &ends, [3., 30.]).unwrap().endpoints[0].antenna_m,
            123.
        );
        ends[0].antenna_height_reference = HeightReference::Ground;
        assert_eq!(
            geometry(&eval, &ends, [3., 30.]).unwrap().endpoints[0].antenna_m,
            103.
        );
    }
    #[test]
    fn link_profile_los_is_distinct_from_fresnel() {
        let (eval, ends) = fixture();
        let g = geometry(&eval, &ends, [3., 3.]).unwrap();
        assert_eq!(g.direct_ray_clear, Some(true));
        assert!(g.minimum_clearance_ratio.unwrap() < 0.6);
    }
    #[test]
    fn link_profile_invalid_geometry_and_cancellation() {
        let (mut eval, ends) = fixture();
        eval.terrain_profile.pop();
        assert!(geometry(&eval, &ends, [3., 3.]).is_err());
        let (mut eval, ends) = fixture();
        eval.profile[2] = f64::NAN;
        assert!(geometry(&eval, &ends, [3., 3.]).is_err());
        let (eval, ends) = fixture();
        assert!(
            analyze_profile(
                ProfileDiagnosticsRequest {
                    evaluation: &eval,
                    endpoints: &ends,
                    configured_heights_m: [3., 3.]
                },
                &|| true
            )
            .is_err()
        );
    }
    #[test]
    fn link_profile_gap_and_ratio_can_limit_at_different_samples() {
        let (mut eval, ends) = fixture();
        eval.terrain_profile = vec![100., 103.7, 102.8, 100., 100.];
        eval.profile = eval.terrain_profile.clone();
        let g = geometry(&eval, &ends, [10., 10.]).unwrap();
        assert_ne!(g.limiting_gap_index, g.limiting_ratio_index);
    }
    #[test]
    fn link_profile_endpoint_contact_and_two_sample_unknown_fresnel() {
        let (mut eval, ends) = fixture();
        assert_eq!(
            geometry(&eval, &ends, [0., 3.]).unwrap().direct_ray_clear,
            Some(false)
        );
        for values in [
            &mut eval.profile,
            &mut eval.terrain_profile,
            &mut eval.clutter_profile,
        ] {
            values.truncate(2);
        }
        eval.landcover_classes.truncate(2);
        let g = geometry(&eval, &ends, [10., 10.]).unwrap();
        assert_eq!(g.direct_ray_clear, None);
        assert_eq!(g.minimum_clearance_ratio, None);
        assert!(g.samples.iter().all(|s| s.clearance_ratio.is_none()));
    }
    #[test]
    fn link_profile_rejects_invalid_frequency_distance_and_heights() {
        let (mut eval, ends) = fixture();
        for frequency in [0., -1., f64::NAN, f64::INFINITY] {
            eval.freq_mhz = frequency;
            assert!(geometry(&eval, &ends, [3., 3.]).is_err());
        }
        eval.freq_mhz = 915.;
        for distance in [0., -1., f64::NAN, f64::INFINITY] {
            eval.distance_m = distance;
            assert!(geometry(&eval, &ends, [3., 3.]).is_err());
        }
        eval.distance_m = 1000.;
        assert!(geometry(&eval, &ends, [f64::NAN, 3.]).is_err());
    }
}
