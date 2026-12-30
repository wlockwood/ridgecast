use crate::app::RidgeCastApp;
use eframe::egui;

impl RidgeCastApp {
    pub fn show_evaluated_link_window(&mut self, ui: &mut egui::Ui) {
        self.show_link_profile_workbench(ui);
    }
}

#[cfg(test)]
mod beam_plot_tests {
    use crate::app::ui::link_profile::plot;
    use crate::graph::models::{NodeProfile, SystemProfile};
    use plot::{EndBeam, ProfileFrame, TX_BEAM_COLOR, path_elevation_angle_deg};

    fn frame(path_length_m: f64, flatten: bool) -> ProfileFrame {
        ProfileFrame {
            path_length_m,
            flatten,
        }
    }

    fn end_beam(tilt_deg: f64, tx_elev_m: f64, rx_elev_m: f64, distance_m: f64) -> EndBeam {
        let system = SystemProfile {
            antenna_gain_dbi: 15.0,
            antenna_directional: true,
            antenna_azimuth_deg: 90.0,
            antenna_front_to_back_db: 25.0,
            ..SystemProfile::default()
        };
        let profile = NodeProfile {
            id: 1,
            antenna_elevation_deg: tilt_deg,
            ..NodeProfile::default()
        }
        .resolve(Some(&system));
        EndBeam {
            name: String::from("Test"),
            role: "TX",
            beam: profile.beam(),
            apex: [0.0, tx_elev_m],
            path_bearing_deg: 90.0,
            path_elevation_deg: path_elevation_angle_deg(rx_elev_m - tx_elev_m, distance_m),
            color: TX_BEAM_COLOR,
        }
    }

    #[test]
    fn a_ray_aimed_at_the_far_end_lands_on_it_in_either_frame() {
        // Whichever half of the picture is bent, a ray aimed at the far antenna
        // has to arrive at it. That is the check that the two frames agree.
        let (distance_m, tx_elev_m, rx_elev_m) = (30_000.0, 600.0, 1_100.0);
        let end = end_beam(0.0, tx_elev_m, rx_elev_m, distance_m);
        let slope = end.plot_slope(end.path_elevation_deg, distance_m);

        for flatten in [false, true] {
            let landing = end.edge_point(slope, distance_m, frame(distance_m, flatten));
            assert!((landing[0] - distance_m).abs() < 1e-6);
            assert!(
                (landing[1] - rx_elev_m).abs() < 0.5,
                "flatten={flatten} landed at {} rather than {rx_elev_m}",
                landing[1]
            );
        }
    }

    #[test]
    fn flattening_moves_the_curvature_from_the_ground_onto_the_ray() {
        let distance_m = 40_000.0;
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let midpoint = distance_m / 2.0;
        let bulge = curved.bulge_m(midpoint);

        // The bow is real: 40 km of standard refraction is a little over 23 m.
        assert!((bulge - 23.5).abs() < 0.5, "unexpected bulge {bulge}");

        // Curved draws the ground high and the ray true; flat does the reverse,
        // and the gap between ground and ray is the same in both.
        assert_eq!(flat.terrain_y(midpoint, 500.0), 500.0);
        assert!((curved.terrain_y(midpoint, 500.0) - (500.0 + bulge)).abs() < 1e-9);
        assert_eq!(curved.ray_y(midpoint, 900.0), 900.0);
        assert!((flat.ray_y(midpoint, 900.0) - (900.0 - bulge)).abs() < 1e-9);
        let clearance = |f: ProfileFrame| f.ray_y(midpoint, 900.0) - f.terrain_y(midpoint, 500.0);
        assert!((clearance(curved) - clearance(flat)).abs() < 1e-9);

        // Both frames pin the endpoints, where the chord meets the ground.
        for f in [curved, flat] {
            assert_eq!(f.bulge_m(0.0), 0.0);
            assert!(f.bulge_m(distance_m).abs() < 1e-9);
        }
    }

    #[test]
    fn a_flattened_beam_edge_bows_below_its_straight_one() {
        let distance_m = 40_000.0;
        let end = end_beam(0.0, 700.0, 700.0, distance_m);
        let slope = end.plot_slope(0.0, distance_m);
        let midpoint = distance_m / 2.0;
        let curved = end.edge_point(slope, midpoint, frame(distance_m, false));
        let flat = end.edge_point(slope, midpoint, frame(distance_m, true));
        assert!((curved[1] - flat[1] - frame(distance_m, false).bulge_m(midpoint)).abs() < 1e-9);

        // A level ray over level ground still climbs away from the ground it
        // left, because the ground is what curves away underneath it.
        assert!(flat[1] > 700.0);
    }

    #[test]
    fn distances_are_measured_in_what_the_eye_sees() {
        use plot::PixelScale;

        // A profile draws the two axes at wildly different scales, so a hit test
        // in data units would be far too eager vertically and far too fussy
        // horizontally. These are the screenshot's own scales.
        let scale = PixelScale {
            x: 1000.0 / 20_000.0,
            y: 520.0 / 1_110.0,
        };
        let segment = [[0.0, 500.0], [10_000.0, 500.0]];

        // Ten meters up is nearly five points; ten meters along is half a point.
        assert!(
            (scale.distance_to_segment_px([5_000.0, 510.0], segment[0], segment[1]) - 4.68).abs()
                < 0.01
        );
        assert!((scale.distance_px([0.0, 500.0], [10.0, 500.0]) - 0.5).abs() < 1e-9);

        // Past either end it measures to the endpoint, not to the infinite line.
        let beyond = scale.distance_to_segment_px([12_000.0, 500.0], segment[0], segment[1]);
        assert!((beyond - 100.0).abs() < 1e-6, "got {beyond}");

        // A polyline with no segment in it has no distance to report.
        assert_eq!(scale.distance_to_polyline_px([0.0, 0.0], &[]), None);
        assert_eq!(
            scale.distance_to_polyline_px([0.0, 0.0], &[[1.0, 1.0]]),
            None
        );
    }

    #[test]
    fn beam_runs_span_the_visible_stretch_of_the_path() {
        use plot::beam_part_runs;

        // The beam is sampled across whatever is on screen, so its edges reach
        // the sides of the view instead of stopping somewhere inside it.
        let distance_m = 20_000.0;
        let end = end_beam(0.0, 830.0, 190.0, distance_m);
        let frame = frame(distance_m, false);

        for window in [(0.0, distance_m), (12_000.0, 16_000.0)] {
            let runs = beam_part_runs(&end, frame, window);
            assert_eq!(runs.len(), 3, "an upper edge, a lower edge and a boresight");
            for (_, run) in &runs {
                assert!((run[0][0] - window.0).abs() < 1e-6);
                assert!((run[run.len() - 1][0] - window.1).abs() < 1e-6);
            }
        }

        // Panned off the end of the path entirely, there is nothing to draw.
        assert!(beam_part_runs(&end, frame, (25_000.0, 25_000.0)).is_empty());
    }

    #[test]
    fn the_painted_beam_follows_the_earth_flattening_toggle() {
        use plot::beam_part_runs;

        // The painter draws whatever this returns, so the toggle has to reach
        // through here rather than only through the helper underneath it.
        let distance_m = 20_000.0;
        let end = end_beam(0.0, 830.0, 190.0, distance_m);
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let window = (0.0, distance_m);

        let curved_runs = beam_part_runs(&end, curved, window);
        let flat_runs = beam_part_runs(&end, flat, window);
        assert_eq!(curved_runs.len(), flat_runs.len());

        for ((curved_part, curved_run), (flat_part, flat_run)) in
            curved_runs.iter().zip(flat_runs.iter())
        {
            assert_eq!(curved_part, flat_part);
            for (bowed, straight) in flat_run.iter().zip(curved_run.iter()) {
                assert!((bowed[0] - straight[0]).abs() < 1e-9);
                // Flattening drops every drawn ray by the bulge it took out of
                // the ground, and by exactly that.
                let bulge = curved.bulge_m(straight[0]);
                assert!(
                    (straight[1] - bowed[1] - bulge).abs() < 1e-9,
                    "at {} m the two frames differ by {}, not {bulge}",
                    straight[0],
                    straight[1] - bowed[1]
                );
            }

            // Both frames pin the ends of the path, which is why the fan can be
            // anchored at the antenna without caring which view is on.
            let last = curved_run.len() - 1;
            assert!((curved_run[0][1] - flat_run[0][1]).abs() < 1e-9);
            assert!((curved_run[last][1] - flat_run[last][1]).abs() < 1e-9);
        }

        // Mid-path the gap is the real bulge: 20 km is a little under six meters.
        let midpoint_bulge = curved.bulge_m(distance_m / 2.0);
        assert!(
            (midpoint_bulge - 5.89).abs() < 0.05,
            "unexpected bulge {midpoint_bulge}"
        );
    }

    #[test]
    fn the_sea_level_baseline_is_the_curvature_made_visible() {
        use plot::sea_level_run;

        // 65 km is the path from the screenshot that prompted this line.
        let distance_m = 65_192.7;
        let (curved, flat) = (frame(distance_m, false), frame(distance_m, true));
        let window = (0.0, distance_m);

        // Bowed, sea level is the bulge itself: nothing at the antennas, and
        // a little over sixty meters up in the middle.
        let bowed = sea_level_run(curved, window);
        assert!(bowed.len() > 2);
        assert!(bowed[0][1].abs() < 1e-9);
        assert!(bowed[bowed.len() - 1][1].abs() < 1e-9);
        let peak = bowed
            .iter()
            .map(|point| point[1])
            .fold(f64::NEG_INFINITY, f64::max);
        assert!((peak - 62.6).abs() < 0.5, "unexpected peak {peak}");

        // Flattened it is the straight line it looks like on a map, and the
        // gap between the two views is exactly the bulge at every sample.
        let straight = sea_level_run(flat, window);
        assert_eq!(straight.len(), bowed.len());
        for (level, arched) in straight.iter().zip(bowed.iter()) {
            assert_eq!(level[1], 0.0);
            assert!((arched[1] - curved.bulge_m(arched[0])).abs() < 1e-9);
        }

        // Panned off the path there is no baseline to draw.
        assert!(sea_level_run(curved, (0.0, 0.0)).is_empty());
    }

    #[test]
    fn the_pointer_names_the_part_of_the_beam_it_is_over() {
        use plot::{BeamHover, BeamPart, PixelScale, beam_hover_at};

        let distance_m = 20_000.0;
        let ends = [
            end_beam(0.0, 830.0, 190.0, distance_m),
            EndBeam {
                apex: [distance_m, 190.0],
                role: "RX",
                ..end_beam(0.0, 190.0, 830.0, distance_m)
            },
        ];
        let frame = frame(distance_m, false);
        let whole_path = (0.0, distance_m);
        let scale = PixelScale {
            x: 1000.0 / 20_000.0,
            y: 520.0 / 1_110.0,
        };
        let hover =
            |x: f64, y: f64, window: (f64, f64)| beam_hover_at(&ends, [x, y], frame, window, scale);

        // Sitting on the transmit boresight names it, and identifies the end.
        let boresight_y = 830.0 + ends[0].plot_slope(0.0, distance_m) * 5_000.0;
        match hover(5_000.0, boresight_y, whole_path) {
            Some(BeamHover::Part(end, BeamPart::Boresight)) => assert_eq!(end.role, "TX"),
            other => panic!("expected the TX boresight, got {:?}", other.is_some()),
        }

        // The upper edge is named where it runs, well clear of the boresight.
        let half = ends[0].beam.elevation_beamwidth_deg.unwrap() / 2.0;
        let upper_slope = ends[0].plot_slope(half, distance_m);
        assert!(matches!(
            hover(1_000.0, 830.0 + upper_slope * 1_000.0, whole_path),
            Some(BeamHover::Part(_, BeamPart::UpperEdge))
        ));

        // Close to the antenna the fan is what the pointer is over, and it wins
        // over the boresight it is drawn on top of.
        assert!(matches!(
            hover(400.0, 830.0, whole_path),
            Some(BeamHover::Fan(_))
        ));

        // Well clear of everything, nothing is named, so the land-cover readout
        // underneath still gets its turn.
        assert!(hover(10_000.0, 300.0, whole_path).is_none());

        // Zoomed elsewhere, the same spot on the edge is off screen and is not
        // named, because it is not drawn there either.
        assert!(hover(1_000.0, 830.0 + upper_slope * 1_000.0, (12_000.0, 16_000.0)).is_none());
    }

    #[test]
    fn tilt_moves_the_beam_off_the_far_end() {
        let (distance_m, tx_elev_m, rx_elev_m) = (20_000.0, 500.0, 520.0);
        let level = end_beam(0.0, tx_elev_m, rx_elev_m, distance_m);
        let width = level
            .beam
            .elevation_beamwidth_deg
            .expect("15 dBi implies an elevation beam");

        // A near-level path sits inside a level beam, and tilting the antenna
        // past the beam's own half-width throws it out.
        assert!(level.beam.covers_elevation(level.path_elevation_deg));
        let tilted = end_beam(-(width / 2.0) - 1.0, tx_elev_m, rx_elev_m, distance_m);
        assert!(!tilted.beam.covers_elevation(tilted.path_elevation_deg));

        // Tilting down lowers where the beam's edges are drawn.
        assert!(
            tilted.plot_slope(tilted.beam.tilt_deg, distance_m)
                < level.plot_slope(level.beam.tilt_deg, distance_m)
        );
    }

    #[test]
    fn the_path_elevation_angle_dips_with_distance() {
        // Level antennas look down at each other over a curved Earth, and more
        // so the further apart they are.
        let near = path_elevation_angle_deg(0.0, 10_000.0);
        let far = path_elevation_angle_deg(0.0, 100_000.0);
        assert!(near < 0.0 && far < near);
        assert!((far + 0.337).abs() < 0.01, "unexpected dip {far}");

        // Rise dominates once there is any: 500 m over 10 km is a steep climb.
        assert!((path_elevation_angle_deg(500.0, 10_000.0) - 2.83).abs() < 0.05);
        assert_eq!(path_elevation_angle_deg(100.0, 0.0), 0.0);
    }
}

#[cfg(test)]
mod clutter_plot_tests {
    use crate::app::ui::link_profile::plot::{ClutterPlotSample, clutter_plot_bands};

    fn clutter_sample(x: f64, base: f64, clutter: f64, class_value: u8) -> ClutterPlotSample {
        ClutterPlotSample {
            x,
            base,
            clutter,
            class_value,
        }
    }

    #[test]
    fn shoreline_clutter_bands_never_raise_open_water_above_terrain() {
        let water_to_forest = clutter_plot_bands(
            clutter_sample(0.0, 100.0, 0.0, 11),
            clutter_sample(10.0, 104.0, 20.0, 41),
        );
        assert_eq!(water_to_forest.len(), 1);
        assert_eq!(water_to_forest[0].class_value, 41);
        assert_eq!(water_to_forest[0].points[0], [5.0, 102.0]);
        assert_eq!(water_to_forest[0].points[1], [5.0, 122.0]);

        let forest_to_water = clutter_plot_bands(
            clutter_sample(0.0, 104.0, 20.0, 41),
            clutter_sample(10.0, 100.0, 0.0, 11),
        );
        assert_eq!(forest_to_water.len(), 1);
        assert_eq!(forest_to_water[0].class_value, 41);
        assert_eq!(forest_to_water[0].points[2], [5.0, 122.0]);
        assert_eq!(forest_to_water[0].points[3], [5.0, 102.0]);

        assert!(
            water_to_forest
                .iter()
                .chain(&forest_to_water)
                .all(|band| band.class_value != 11),
            "zero-height water must not produce a filled clutter polygon"
        );
    }

    #[test]
    fn one_class_keeps_a_continuous_clutter_surface() {
        let forest = clutter_plot_bands(
            clutter_sample(0.0, 100.0, 15.0, 41),
            clutter_sample(10.0, 104.0, 20.0, 41),
        );
        assert_eq!(forest.len(), 1);
        assert_eq!(forest[0].points[1], [0.0, 115.0]);
        assert_eq!(forest[0].points[2], [10.0, 124.0]);
    }
}
