//! View-independent profile geometry in Earth-centered metres.
use super::camera::{add, cross, east_north_up, geo_to_world, length, scale, sub};
use crate::{
    engine::{
        link_budget::fresnel_radius_m,
        terrain::{GeoPoint, profile_point},
    },
    link_profile::ProfileFrame,
};

type Point = [f64; 3];

/// Constant work per inspected link even for survey profiles with millions of samples.
pub(crate) const SEGMENTS: usize = 32;

pub(crate) struct Section {
    pub center: Point,
    up: Point,
    across: Point,
}

impl Section {
    /// A circle in the profile's vertical cross-section. Its vertical extrema
    /// use the same height convention as the clearance diagnostics.
    pub fn rim(&self, turn: usize) -> Point {
        let (sin, cos) = (turn as f64 * std::f64::consts::FRAC_PI_4).sin_cos();
        add(
            self.center,
            add(scale(self.up, cos), scale(self.across, sin)),
        )
    }
}

pub(crate) struct ProfilePath {
    pub sites: [GeoPoint; 2],
    pub antennas_m: [f64; 2],
    pub distance_m: f64,
    pub frequency_mhz: f64,
}
impl ProfilePath {
    pub fn chord(&self) -> [Point; 2] {
        std::array::from_fn(|i| geo_to_world(self.sites[i], self.antennas_m[i]))
    }

    pub fn sections(&self) -> Option<[Section; SEGMENTS + 1]> {
        if !self.distance_m.is_finite()
            || self.distance_m <= 0.
            || !self.frequency_mhz.is_finite()
            || self.frequency_mhz <= 0.
            || self
                .sites
                .iter()
                .any(|p| !(-90.0..=90.).contains(&p.lat) || !(-180.0..=180.).contains(&p.lon))
            || self.antennas_m.iter().any(|h| !h.is_finite())
        {
            return None;
        }
        let [a, b] = self.sites;
        let [start, end] = self.chord();
        let direction = sub(end, start);
        let frame = ProfileFrame {
            path_length_m: self.distance_m,
            flatten: true,
        };
        let sections = std::array::from_fn(|i| {
            let t = i as f64 / SEGMENTS as f64;
            let x = self.distance_m * t;
            let (lat, lon) = profile_point((a.lat, a.lon), (b.lat, b.lon), t);
            let site = GeoPoint { lat, lon };
            // Start in height above the real surface datum. Subtracting the
            // effective-Earth bulge from the ECEF chord would count curvature twice.
            let linear = self.antennas_m[0] * (1. - t) + self.antennas_m[1] * t;
            let center = geo_to_world(site, frame.ray_y(x, linear));
            let radius = fresnel_radius_m(self.frequency_mhz, x, self.distance_m - x);
            let [east, _, up] = east_north_up(site);
            let side = cross(up, direction);
            let horizontal = length(side);
            let across = if horizontal > 1e-9 {
                scale(side, radius / horizontal)
            } else {
                scale(east, radius)
            };
            Section {
                center,
                up: scale(up, radius),
                across,
            }
        });
        sections
            .iter()
            .all(|s| {
                s.center
                    .iter()
                    .chain(&s.up)
                    .chain(&s.across)
                    .all(|v| v.is_finite())
            })
            .then_some(sections)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::scene_3d::camera::world_to_geo;
    fn example() -> ProfilePath {
        ProfilePath {
            sites: [
                GeoPoint {
                    lat: 0.,
                    lon: 179.9,
                },
                GeoPoint {
                    lat: 0.,
                    lon: -179.9,
                },
            ],
            antennas_m: [100., 140.],
            distance_m: 22_239.,
            frequency_mhz: 915.,
        }
    }
    #[test]
    fn endpoints_taper_and_midpoint_tracks_profile_refraction_across_date_line() {
        let path = example();
        let sections = path.sections().unwrap();
        let [start, end] = path.chord();
        for (i, site) in [(0, start), (SEGMENTS, end)] {
            assert!(length(sub(sections[i].center, site)) < 1e-6);
            assert_eq!(sections[i].center, sections[i].rim(2));
        }
        let mid = &sections[SEGMENTS / 2];
        let (site, height) = world_to_geo(mid.center);
        assert!((site.lon.abs() - 180.).abs() < 1e-8);
        let drop = path.distance_m.powi(2) / (8. * 8_493_000.);
        assert!((height - (120. - drop)).abs() < 1e-6);
        let (_, chord_height) = world_to_geo(scale(add(start, end), 0.5));
        assert!(height > chord_height + 2.);
        let radius = (299.792_458 * path.distance_m / (4. * 915.)).sqrt();
        for j in 0..8 {
            assert!((length(sub(mid.rim(j), mid.center)) - radius).abs() < 1e-6)
        }
        assert!((world_to_geo(mid.rim(4)).1 - (height - radius)).abs() < 1e-6);
    }
    #[test]
    fn radius_scales_with_range_and_frequency_and_rejects_bad_inputs() {
        let mut p = example();
        let width = |p: &ProfilePath| length(p.sections().unwrap()[SEGMENTS / 2].up);
        let r = width(&p);
        p.frequency_mhz *= 4.;
        assert!((width(&p) - r / 2.).abs() < 1e-6);
        p.distance_m *= 4.;
        assert!((width(&p) - r).abs() < 1e-6);
        for value in [0., -1., f64::NAN, f64::INFINITY] {
            assert!(
                ProfilePath {
                    distance_m: value,
                    ..example()
                }
                .sections()
                .is_none()
            );
            assert!(
                ProfilePath {
                    frequency_mhz: value,
                    ..example()
                }
                .sections()
                .is_none()
            );
        }
    }
}
