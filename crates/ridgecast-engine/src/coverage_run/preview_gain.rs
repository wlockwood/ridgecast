//! Directional gains for a radial preview. Layout matches the packed profile
//! dispatch, including unused rings beyond a ray's first missing terrain sample.
use super::*;
use crate::engine::gpu::GpuEngine;
use crate::graph::models::{bearing_deg, ray_elevation_deg};

/// A missing GPU result must trigger a CPU solve, never a zero-loss path.
pub(super) fn complete_losses(
    losses: Option<Vec<f32>>,
    rays: usize,
    rings: usize,
) -> Option<Vec<f32>> {
    let expected = rays.checked_mul(rings)?;
    losses
        .filter(|samples| samples.len() == expected && samples.iter().all(|loss| loss.is_finite()))
}

pub(super) struct Sweep<'a> {
    pub radios: [&'a ResolvedNodeProfile; 2],
    pub origin: (f64, f64),
    pub step_m: f64,
    pub rings: usize,
    pub rays: usize,
}

pub(super) struct PreviewBatch<'a> {
    pub params: crate::engine::gpu::ProfileParams,
    pub flat: &'a [f32],
    pub clutter: Option<&'a crate::engine::landcover::LandCoverConfig>,
}
impl Sweep<'_> {
    fn angle(&self, ray: usize) -> f64 {
        ray as f64 / self.rays as f64 * 360.
    }

    pub fn constant_offset(&self, ray: usize) -> Option<f64> {
        let [near, far] = self.radios;
        (near.antenna_pattern.is_none()
            && !near.has_elevation_response()
            && !far.has_directional_pattern())
        .then(|| near.pattern_offset_db(90. - self.angle(ray)))
    }

    fn directions(&self, profile: &CoverageRayProfile, i: usize) -> [(f64, f64); 2] {
        let (ray, ground, _, clutter, _) = profile;
        let [near, far] = self.radios;
        let distance = i as f64 * self.step_m;
        let height = |radio: &ResolvedNodeProfile, index| {
            ground[index] + radio.height_agl_over(clutter.get(index).copied().unwrap_or_default())
        };
        let elevation = ray_elevation_deg(height(near, 0), height(far, i), distance);
        let (lat, lon) = self.origin;
        let (y, x) = coverage_radial_point(self.origin, self.angle(*ray), distance);
        [
            (bearing_deg(lat, lon, y, x), elevation),
            (bearing_deg(y, x, lat, lon), -elevation),
        ]
    }

    pub fn cpu(&self, profile: &CoverageRayProfile, i: usize) -> f64 {
        self.radios
            .into_iter()
            .zip(self.directions(profile, i))
            .map(|(radio, (bearing, elevation))| {
                radio.pattern_offset_for_ray_db(bearing, elevation)
            })
            .sum()
    }

    fn query(&self, profile: &CoverageRayProfile, i: usize) -> [f32; 4] {
        let directions = self.directions(profile, i);
        let mut query = [0.; 4];
        for (j, radio) in self.radios.iter().enumerate() {
            let (bearing, elevation) = directions[j];
            query[2 * j] = if radio.antenna_pattern.is_some() {
                (bearing - radio.antenna_azimuth_deg).rem_euclid(360.) as f32
            } else {
                radio.pattern_offset_db(bearing) as f32
            };
            query[2 * j + 1] = (elevation - radio.antenna_elevation_deg) as f32;
        }
        query
    }

    /// Keep the bare-earth ABI shared with Fast Site Finder. A second
    /// plane supplies the complete canopy and per-class vertical loss rates.
    pub fn dispatch(
        &self,
        gpu: &GpuEngine,
        profiles: &[CoverageRayProfile],
        valid: &[usize],
        generation: &CoverageGeneration<'_>,
        batch: PreviewBatch<'_>,
    ) -> Option<(Vec<f32>, Option<Vec<f32>>)> {
        let patterns = self.radios.map(|r| r.antenna_pattern.as_deref());
        let analytic = self.radios.iter().any(|r| {
            r.antenna_vertical_response.is_some()
                && r.antenna_pattern
                    .as_ref()
                    .is_none_or(|p| p.elevation.is_empty())
        });
        let outputs = valid.len().checked_mul(self.rings)?;
        if analytic
            || outputs > 256 * 1024
            || (patterns.iter().all(Option::is_none) && batch.clutter.is_none())
        {
            return None;
        }
        let mut queries = vec![[0.; 4]; outputs];
        let cap = self.rings + 1;
        let has_clutter =
            batch.clutter.is_some() && profiles.iter().any(|p| p.3.iter().any(|&h| h > 0.));
        if !has_clutter && patterns.iter().all(Option::is_none) {
            return None;
        }
        let mut surface = if has_clutter {
            vec![0.; valid.len() * 2 * cap]
        } else {
            vec![]
        };
        for (i, (&ray, slots)) in valid
            .iter()
            .zip(queries.chunks_exact_mut(self.rings))
            .enumerate()
        {
            if !generation.is_current() {
                return None;
            }
            let profile = profiles.get(ray)?;
            let (_, ground, classes, clutter, _) = profile;
            if ground.len() > cap {
                return None;
            }
            let base = i * 2 * cap;
            for (j, &z) in ground.iter().enumerate() {
                if has_clutter {
                    surface[base + j] =
                        (z + clutter.get(j).copied().unwrap_or_default().max(0.)) as f32;
                    surface[base + cap + j] = batch.clutter.map_or(0., |config| {
                        config.clutter_attenuation_rate(classes.get(j).copied().unwrap_or_default())
                            as f32
                    });
                }
                if j > 0 {
                    slots[j - 1] = if let Some(offset) = self.constant_offset(ray) {
                        [offset as f32, 0., 0., 0.]
                    } else {
                        self.query(profile, j)
                    };
                }
            }
        }
        crate::engine::site_fast::try_backend(|| {
            gpu.preview(batch.params, batch.flat, &surface, patterns, &queries)
        })
        .map(|(loss, gain)| (loss, Some(gain)))
    }
    #[cfg(test)]
    pub fn lookup(
        &self,
        gpu: &GpuEngine,
        profiles: &[CoverageRayProfile],
        valid: &[usize],
        generation: &CoverageGeneration<'_>,
    ) -> Option<Vec<f32>> {
        let patterns = self.radios.map(|r| r.antenna_pattern.as_deref());
        if patterns.iter().all(Option::is_none) {
            return None;
        }
        let mut queries = vec![[0.; 4]; valid.len().checked_mul(self.rings)?];
        for (&ray, slots) in valid.iter().zip(queries.chunks_exact_mut(self.rings)) {
            if !generation.is_current() {
                return None;
            }
            let profile = profiles.get(ray)?;
            for (j, entry) in slots
                .iter_mut()
                .take(profile.1.len().saturating_sub(1))
                .enumerate()
            {
                *entry = self.query(profile, j + 1);
            }
        }
        gpu.pattern_offsets(patterns, &queries)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::{antenna_pattern::parse_pattern_csv, models::NodeProfile};
    use std::sync::atomic::{AtomicBool, AtomicU64};

    #[test]
    fn missing_short_or_invalid_readback_requests_cpu_fallback() {
        for losses in [
            None,
            Some(vec![]),
            Some(vec![2.; 3]),
            Some(vec![f32::NAN; 4]),
        ] {
            assert!(complete_losses(losses, 2, 2).is_none());
        }
        assert!(complete_losses(Some(vec![80.; 4]), 2, 2).is_some());
        assert!(complete_losses(Some(vec![]), usize::MAX, 2).is_none());
    }

    #[test]
    fn preview_texture_matches_double_precision_for_both_ends_and_skipped_rays() {
        let _hardware = crate::engine::gpu::hardware_test_guard();
        let Some(gpu) = GpuEngine::new() else {
            eprintln!("No GPU available for antenna texture comparison");
            return;
        };
        let pattern=parse_pattern_csv(b"cut,angle_deg,relative_gain_db\nazimuth,5,0\nazimuth,67,-28\nazimuth,85,-3\nazimuth,155,-14\nazimuth,180,-30\nazimuth,350,-5\nelevation,-10,-10\nelevation,1,0\nelevation,10,-15","fixture",&AtomicBool::new(false)).unwrap();
        let mut near = NodeProfile::default().resolve(None);
        near.antenna_pattern = Some(pattern.into());
        near.antenna_azimuth_deg = 91.;
        near.antenna_elevation_deg = -3.;
        let mut far = near.clone();
        far.antenna_azimuth_deg = 23.;
        far.antenna_elevation_deg = 4.;
        let rays = 73;
        let profiles: Vec<CoverageRayProfile> = (0..rays)
            .map(|ray| {
                (
                    ray,
                    vec![0., 100., -20., 7., 3.],
                    Vec::new(),
                    vec![1.; 5],
                    false,
                )
            })
            .collect();
        let valid: Vec<_> = (0..rays).step_by(2).collect();
        let current = AtomicU64::new(1);
        let generation = CoverageGeneration {
            current: &current,
            version: 1,
        };
        for mixed in [false, true] {
            if mixed {
                far.antenna_pattern = None;
                far.antenna_directional = true;
                far.antenna_front_to_back_db = 12.;
            }
            let sweep = Sweep {
                radios: [&near, &far],
                origin: (47.5, 179.9999),
                step_m: 50.,
                rings: 4,
                rays,
            };
            let offsets = sweep.lookup(&gpu, &profiles, &valid, &generation).unwrap();
            let (blocks, remainder) = offsets.as_chunks::<4>();
            assert!(remainder.is_empty());
            assert_eq!(blocks.len(), valid.len());
            for (&ray, values) in valid.iter().zip(blocks) {
                for (i, offset) in values.iter().enumerate() {
                    let expected = sweep.cpu(&profiles[ray], i + 1);
                    assert!(
                        (f64::from(*offset) - expected).abs() < 0.001,
                        "ray {ray} step {i}: {offset} vs {expected}"
                    );
                }
            }
        }
    }
}
