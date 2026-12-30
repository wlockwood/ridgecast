//! Profile sampling, clutter composition, and RF attenuation.

use super::*;

#[test]
fn reused_half_interval_retains_measured_provenance() {
    let mut intervals = HalfIntervalSamples::new();
    let mut first = Vec::new();
    intervals.sample(
        1,
        4.0,
        2,
        |t, _| Some((10.0, t > 0.25 && t <= 0.5)),
        |sample| first.push(sample),
    );
    let mut next = Vec::new();
    intervals.sample(
        2,
        4.0,
        2,
        |_, _| Some((1.0, false)),
        |sample| next.push(sample),
    );
    assert!(first.iter().any(|sample| sample.1));
    assert!(
        next.iter().any(|sample| sample.1),
        "reused samples retain measured coverage"
    );
}

#[test]
fn modeled_fallback_respects_actual_terrain_and_measured_coverage() {
    use crate::engine::terrain::{ElevationSample, ElevationSource};
    let sources = [
        ElevationSource::Gedtm30,
        ElevationSource::Gedtm30,
        ElevationSource::Glo30,
        ElevationSource::Us3dep,
        ElevationSource::Gedtm30,
    ];
    let samples: Vec<_> = sources
        .into_iter()
        .map(|source| ElevationSample {
            source,
            elevation_m: 100.0,
        })
        .collect();
    let mut clutter = vec![10.0, 0.0, 12.0, 8.0, 7.0];
    let used = apply_coarse_obstruction_with(
        CoarseProfile {
            samples: &samples,
            classes: &[41; 5],
            start: (0.0, 179.0),
            end: (0.0, -179.0),
            measured: &[false, true, true, false, false],
            clutter: &mut clutter,
            active: &|| true,
        },
        |_, lon, ground| {
            assert!(lon.abs() >= 179.0);
            (ground.source == ElevationSource::Gedtm30 && lon > 0.0).then_some(4.0)
        },
    );
    assert!(used.estimated && used.surface_suppressed);
    assert_eq!(clutter, [4.0, 0.0, 0.0, 8.0, 7.0]);
}

#[test]
fn modeled_missing_data_is_reported_and_can_be_retried() {
    use crate::engine::terrain::{ElevationSample, ElevationSource};
    let sample = [ElevationSample {
        source: ElevationSource::Gedtm30,
        elevation_m: 100.0,
    }];
    let mut clutter = [12.0];
    let missing = apply_coarse_obstruction_with(
        CoarseProfile {
            samples: &sample,
            classes: &[41],
            start: (1.0, 1.0),
            end: (1.0, 1.0),
            measured: &[false],
            clutter: &mut clutter,
            active: &|| true,
        },
        |_, _, _| None,
    );
    assert!(missing.missing && !missing.estimated);
    assert_eq!(clutter, [12.0]);
    let recovered = apply_coarse_obstruction_with(
        CoarseProfile {
            samples: &sample,
            classes: &[41],
            start: (1.0, 1.0),
            end: (1.0, 1.0),
            measured: &[false],
            clutter: &mut clutter,
            active: &|| true,
        },
        |_, _, _| Some(8.0),
    );
    assert!(recovered.estimated && !recovered.missing);
    assert_eq!(clutter, [8.0]);
}

#[test]
fn overlapping_crops_have_one_precedence_for_profile_and_terminal() {
    let mut link = (*grid_overlay(41, 41, vec![6.0; 41 * 41])).clone();
    link.request_kind = Some(SurfaceRequestKind::Link);
    let mut blob = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
    blob.request_kind = Some(SurfaceRequestKind::Blob);
    let link = Arc::new(link);
    let blob = Arc::new(blob);
    for mut overlays in [vec![link.clone(), blob.clone()], vec![blob, link]] {
        order_overlays(&mut overlays);
        assert_eq!(
            sample_overlays(&overlays, 0.0, 0.0),
            SurfaceSample::Measured(6.0)
        );
        assert_eq!(terminal_surface_height(&overlays, 0.0, 0.0), Some(6.0));
        assert_eq!(
            compose_clutter_profile(
                &[20.0; 3],
                &[41; 3],
                (0.0, -0.00005),
                (0.0, 0.00005),
                &overlays
            ),
            vec![6.0; 3]
        );
    }
}

#[test]
fn missing_cells_search_the_next_crop_in_every_consumer() {
    let mut missing = (*grid_overlay(41, 41, vec![geometry::NODATA; 41 * 41])).clone();
    missing.request_kind = Some(SurfaceRequestKind::Link);
    let mut measured = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
    measured.request_kind = Some(SurfaceRequestKind::Blob);
    let overlays = vec![Arc::new(missing), Arc::new(measured)];
    assert_eq!(
        sample_overlays(&overlays, 0.0, 0.0),
        SurfaceSample::Measured(12.0)
    );
    assert_eq!(terminal_surface_height(&overlays, 0.0, 0.0), Some(12.0));
    assert_eq!(
        compose_clutter_profile(
            &[20.0; 3],
            &[41; 3],
            (0.0, -0.00005),
            (0.0, 0.00005),
            &overlays
        ),
        vec![12.0; 3]
    );
}

#[test]
fn a_terminal_beside_a_tree_is_not_treated_as_being_under_it() {
    // Open ground with one 30 m conifer two cells from the terminal, which
    // is exactly the situation the exact-cell maximum used to mishandle.
    let (w, h) = (21, 21);
    let mut values = vec![0.0_f32; w * h];
    values[10 * w + 12] = 30.0;
    values[10 * w + 13] = 30.0;
    let overlay = grid_overlay(w, h, values);

    let representative = terminal_surface_height(std::slice::from_ref(&overlay), 0.0, 0.0)
        .expect("the terminal is inside the surface");
    assert_eq!(
        representative, 0.0,
        "a terminal in the open beside a tree must not inherit the tree's height"
    );

    // The tree is still there for anything that asks about its own cell —
    // interior profile points keep taking the local maximum, so it can
    // still obstruct a path that runs through it.
    assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(0.0));
    let two_cells_east = (2.0 / (111_320.0 * 0.0_f64.to_radians().cos())).abs();
    assert_eq!(
        overlay.obstruction_height_m(0.0, two_cells_east),
        Some(30.0)
    );
}

#[test]
fn a_terminal_genuinely_under_canopy_still_reports_the_canopy() {
    // Uniform 25 m canopy: there is no gap to find, so the low percentile
    // has to report the canopy rather than inventing a clearing.
    let (w, h) = (21, 21);
    let overlay = grid_overlay(w, h, vec![25.0; w * h]);
    let reported = terminal_surface_height(&[overlay], 0.0, 0.0).expect("inside the surface");
    assert_near(reported, 25.0);
}

#[test]
fn terminal_sampling_is_steady_between_neighbouring_points() {
    // Alternating open ground and 30 m trees on a two-meter pitch: the
    // pattern that made adjacent coverage hexes swing between full signal
    // and none.
    let (w, h) = (41, 41);
    let mut values = vec![0.0_f32; w * h];
    for row in 0..h {
        for col in 0..w {
            if col % 2 == 0 && row % 2 == 0 {
                values[row * w + col] = 30.0;
            }
        }
    }
    let overlay = grid_overlay(w, h, values);
    let lon_per_m = 1.0 / (111_320.0 * 0.0_f64.to_radians().cos());

    let heights: Vec<f64> = (0..6)
        .filter_map(|step| {
            terminal_surface_height(std::slice::from_ref(&overlay), 0.0, step as f64 * lon_per_m)
        })
        .collect();
    assert_eq!(heights.len(), 6);
    let spread = heights.iter().cloned().fold(f64::MIN, f64::max)
        - heights.iter().cloned().fold(f64::MAX, f64::min);
    assert!(
        spread < 1.0,
        "neighbouring terminals varied by {spread} m: {heights:?}"
    );
}

#[test]
fn a_terminal_outside_every_surface_keeps_categorical_clutter() {
    let overlay = grid_overlay(5, 5, vec![geometry::NODATA; 25]);
    assert_eq!(terminal_surface_height(&[overlay], 0.0, 0.0), None);
}

#[test]
fn a_surface_reports_height_above_ground_not_elevation() {
    // The store holds the difference, so what comes back is a height above
    // ground even though the ground it was measured from was at 100 m. The
    // subtraction itself now happens once at build time; see
    // `a_pair_is_stored_as_the_height_between_its_two_surfaces`.
    let overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[12.0]));
    assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(12.0));
    // And absolute elevation is still answerable, rebuilt from the ground
    // raster beneath it.
    assert_eq!(overlay.dsm_elevation_m(0.0, 0.0), Some(12.0));
}

#[test]
fn missing_lidar_keeps_categorical_clutter() {
    let overlay = Arc::new(overlay_of(obstruction_raster(
        1,
        1,
        0.0,
        0.0,
        &[geometry::NODATA],
    )));
    assert_eq!(
        compose_clutter_profile(&[15.0], &[41], (0.0, 0.0), (0.0, 0.0), &[overlay]),
        vec![15.0]
    );
}

#[test]
fn missing_samples_inside_an_interval_keep_categorical_clutter() {
    // Half of this interval is measured open ground and half has no LiDAR.
    // Omitting the missing half from the percentile would incorrectly turn
    // the entire interval into measured open ground.
    let mut values = vec![0.0_f32; 61];
    values
        .iter_mut()
        .skip(31)
        .for_each(|value| *value = geometry::NODATA);
    let (overlay, span_lon) = transect(values);
    let composed = compose_clutter_profile(
        &[15.0; 3],
        &[41; 3],
        (0.0, 0.0),
        (0.0, span_lon),
        &[overlay],
    );
    assert_eq!(composed[1], 15.0);
}

#[test]
fn a_sustained_obstruction_still_reaches_the_profile() {
    // A continuous wall across the whole interval is exactly what a path
    // model should see as terrain, and it must survive the summary intact.
    let (overlay, span_lon) = transect(vec![20.0; 61]);
    let composed =
        compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
    assert_near(composed[1], 20.0);
}

#[test]
fn one_tree_overhanging_the_line_does_not_become_a_ridge() {
    // A single tall return inside an otherwise open interval. Treating it
    // as the interval's terrain height is what turned scattered conifers
    // into a continuous wall and cost a measured transect 26 dB.
    let mut values = vec![0.0_f32; 61];
    values[30] = 30.0;
    let (overlay, span_lon) = transect(values);
    let composed =
        compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
    assert!(
        composed[1] < 5.0,
        "a lone 30 m return set the interval to {} m",
        composed[1]
    );
}

#[test]
fn an_obstruction_over_most_of_the_interval_is_still_represented() {
    // Two thirds of the interval blocked: high enough above the percentile
    // that it must come through close to full height, unlike a lone spike.
    let mut values = vec![0.0_f32; 61];
    for value in values.iter_mut().take(41) {
        *value = 25.0;
    }
    let (overlay, span_lon) = transect(values);
    let composed =
        compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
    assert!(
        composed[1] > 20.0,
        "a mostly-blocked interval reported only {} m",
        composed[1]
    );
}

#[test]
fn terminals_stay_samples_of_their_own_location() {
    // A terminal takes the surface at its own point rather than the
    // interval summary its neighbours get. Both ends therefore read the
    // uniform canopy back, to within the stored quantisation.
    let (overlay, span_lon) = transect(vec![7.0; 61]);
    let composed =
        compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
    assert_near(composed[0], 7.0);
    assert_near(composed[2], 7.0);
    assert_eq!(composed[0], composed[2], "both terminals sample alike");
}

#[test]
fn uncalibrated_return_density_does_not_change_attenuation() {
    // Return counts are acquisition-dependent and one pulse may contribute
    // several non-ground returns. Until pulse-aware density is available,
    // the stored diagnostic ratio must not change RF attenuation.
    let sparse = foliage_at_density(20.0, 5, 2.0, 2.0);
    let dense = foliage_at_density(20.0, 90, 2.0, 2.0);
    let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);

    assert_eq!(sparse, categorical);
    assert_eq!(dense, categorical);
}

#[test]
fn zero_return_density_does_not_erase_categorical_clutter() {
    let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);
    assert!(categorical > 0.0, "the class alone charges");
    assert_eq!(foliage_at_density(20.0, 0, 2.0, 2.0), categorical);
}

#[test]
fn an_absent_measurement_leaves_the_categorical_answer_exactly_as_it_was() {
    // The fallback has to be bit-identical, or enabling density would move
    // every result on ground no LiDAR has ever covered.
    let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);
    assert_eq!(
        foliage_at_density(20.0, geometry::DENSITY_NODATA, 2.0, 2.0),
        categorical
    );

    let points = 21usize;
    let short = foliage_loss_db(
        &vec![100.0; points],
        &vec![20.0; points],
        &vec![23_u8; points],
        // Shorter than the profile: every step past its end falls back too.
        CanopyDensity::new(&[geometry::DENSITY_NODATA, geometry::DENSITY_NODATA]),
        2.0,
        2.0,
        600.0 / (points - 1) as f64,
        &crate::engine::landcover::LandCoverConfig::default(),
    );
    assert_eq!(short, categorical);
}

#[test]
fn a_ray_clear_of_the_canopy_pays_nothing() {
    // Both antennas well above a 10 m canopy: the ray never enters it.
    assert_eq!(foliage(10.0, 25.0, 25.0, 21, 600.0), 0.0);
    // No clutter at all is the same answer.
    assert_eq!(foliage(0.0, 6.0, 6.0, 21, 600.0), 0.0);
}

#[test]
fn a_ray_through_bare_ground_pays_no_foliage_loss() {
    let loss = foliage_loss_db(
        &[0.0, 100.0, 100.0, 0.0],
        &[0.0; 4],
        &[41; 4],
        CanopyDensity::UNMEASURED,
        5.0,
        5.0,
        200.0,
        &crate::engine::landcover::LandCoverConfig::default(),
    );
    assert_eq!(loss, 0.0);
}

#[test]
fn mixed_class_foliage_traversal_is_reciprocal() {
    let config = crate::engine::landcover::LandCoverConfig::default();
    let loss = |clutter, classes| {
        foliage_loss_db(
            &[0.0; 3],
            clutter,
            classes,
            CanopyDensity::UNMEASURED,
            5.0,
            5.0,
            200.0,
            &config,
        )
    };
    let forward = loss(&[20.0, 0.0, 0.0], &[41, 11, 11]);
    let reverse = loss(&[0.0, 0.0, 20.0], &[11, 11, 41]);
    assert!((forward - reverse).abs() < 1e-9, "{forward} vs {reverse}");
    assert!((forward - 5.4380774).abs() < 1e-6);
}

#[test]
fn a_ray_buried_in_canopy_pays_but_is_bounded() {
    // Both ends under a 25 m canopy: the ray is inside it the whole way.
    let loss = foliage(25.0, 8.0, 8.0, 21, 600.0);
    assert!(loss > 15.0, "600 m through canopy cost only {loss:.1} dB");
    assert!(
        loss <= MAX_PATH_FOLIAGE_DB,
        "{loss:.1} dB exceeded the ceiling"
    );

    // Ten times the path cannot cost ten times the loss.
    let longer = foliage(25.0, 8.0, 8.0, 201, 6000.0);
    assert!(longer <= MAX_PATH_FOLIAGE_DB);
    assert!(longer >= loss);
}

#[test]
fn raising_one_antenna_lifts_the_ray_out_and_cuts_the_loss() {
    // The geometry that used to be impossible: clearing clutter by getting
    // above it must actually pay off.
    let buried = foliage(25.0, 8.0, 8.0, 21, 600.0);
    let half_clear = foliage(25.0, 40.0, 8.0, 21, 600.0);
    let clear = foliage(25.0, 40.0, 40.0, 21, 600.0);
    assert!(
        half_clear < buried,
        "raising one end ({half_clear:.1} dB) did not beat both buried ({buried:.1} dB)"
    );
    assert_eq!(clear, 0.0);
}

#[test]
fn a_class_with_no_attenuation_is_free_to_cross() {
    // Open water carries no clutter attenuation whatever its height.
    let terrain = vec![100.0; 21];
    let clutter = vec![20.0; 21];
    let classes = vec![11_u8; 21];
    assert_eq!(
        foliage_loss_db(
            &terrain,
            &clutter,
            &classes,
            CanopyDensity::UNMEASURED,
            2.0,
            2.0,
            30.0,
            &crate::engine::landcover::LandCoverConfig::default(),
        ),
        0.0
    );
}

#[test]
fn a_measured_transect_lands_where_a_working_link_should() {
    // The transect that exposed the problem, with this link's antennas.
    // Clutter as opaque terrain put ITM at 148.4 dB against a free-space
    // 87.2; the traversal term has to be a small fraction of that 61 dB.
    const CLUTTER: [f64; 21] = [
        0.1, 28.9, 29.4, 29.4, 19.8, 19.8, 6.6, 22.7, 22.7, 15.4, 18.3, 24.1, 24.1, 14.4, 6.8, 6.6,
        18.6, 18.6, 3.4, 7.7, 7.6,
    ];
    let terrain = vec![120.0; 21];
    let classes = vec![23_u8; 21];
    let loss = foliage_loss_db(
        &terrain,
        &CLUTTER,
        &classes,
        CanopyDensity::UNMEASURED,
        10.0,
        8.0,
        30.0,
        &crate::engine::landcover::LandCoverConfig::default(),
    );
    assert!(
        loss < MAX_PATH_FOLIAGE_DB,
        "{loss:.1} dB reached the ceiling on a 600 m suburban link"
    );
    assert!(
        loss > 0.0,
        "a link under scattered 25 m conifers should not be free"
    );
}

#[test]
fn getting_above_a_tall_canopy_is_worth_a_great_deal() {
    // Sixty meters of continuous Douglas fir, which is ordinary in western
    // Washington. Clearing it has to be decisively better than sitting
    // under it, or the model gives no reason to build a mast.
    let above = link_under_canopy(61.0, 42, 70.0, 70.0);
    let masts = link_under_canopy(61.0, 42, 10.0, 8.0);
    let handhelds = link_under_canopy(61.0, 42, 2.0, 2.0);

    assert!(
        above < masts - 15.0,
        "clearing the canopy saved only {:.1} dB",
        masts - above
    );
    assert!(
        masts < handhelds,
        "masts ({masts:.1} dB) did not beat handhelds ({handhelds:.1} dB)"
    );
    // Above the canopy there is nothing left to cross.
    let bare = link_under_canopy(0.0, 42, 70.0, 70.0);
    assert!((above - bare).abs() < 0.01);
}

#[test]
fn continuous_tall_canopy_costs_real_but_bounded_loss() {
    // Under sixty meters of fir a link must pay — but a bounded amount,
    // because past a few tens of dB the signal arriving has come over the
    // canopy rather than through it. Both routes are modeled, so neither
    // an unbounded penalty nor a free pass is possible.
    let clear = link_under_canopy(0.0, 42, 10.0, 8.0);
    let under = link_under_canopy(61.0, 42, 10.0, 8.0);
    let excess = under - clear;
    assert!(excess > 10.0, "continuous fir cost only {excess:.1} dB");
    assert!(
        excess < MAX_PATH_FOLIAGE_DB + 2.0 * MAX_TERMINAL_IMMERSION_DB,
        "continuous fir cost {excess:.1} dB, beyond both ceilings"
    );
}

/// Monotonicity for the whole link, across five depths. The depth response
/// here is driven by `foliage_loss_db`, so this also covers the two-depth
/// check that `foliage` used to duplicate at the inner layer.
#[test]
fn deeper_canopy_is_never_cheaper_than_shallow_canopy() {
    let mut previous = 0.0;
    for depth in [0.0, 5.0, 15.0, 30.0, 61.0] {
        let loss = link_under_canopy(depth, 42, 10.0, 8.0);
        assert!(
            loss >= previous - 0.01,
            "{depth} m canopy ({loss:.1} dB) undercut the shallower one ({previous:.1} dB)"
        );
        previous = loss;
    }
}

#[test]
fn scattered_suburban_conifers_do_not_behave_like_a_ridge() {
    // The measured transect, against the same terrain with no clutter.
    // Treating it as terrain cost 61 dB; as a medium it must cost far less,
    // because the ray goes between the trees rather than over all of them.
    const CLUTTER: [f64; 21] = [
        0.1, 28.9, 29.4, 29.4, 19.8, 19.8, 6.6, 22.7, 22.7, 15.4, 18.3, 24.1, 24.1, 14.4, 6.8, 6.6,
        18.6, 18.6, 3.4, 7.7, 7.6,
    ];
    let (freq, step) = (911.0_f64, 30.0_f64);
    let ground = vec![120.0_f64; 21];
    let classes = vec![23_u8; 21];
    let config = crate::engine::landcover::LandCoverConfig::default();
    let bare =
        crate::engine::itm::ffi::calculate_path_loss(freq, 10.0, 8.0, step, &ground).path_loss_db;
    let excess = clutter_excess_db(
        bare,
        &ground,
        &CLUTTER,
        &classes,
        CanopyDensity::UNMEASURED,
        10.0,
        8.0,
        step,
        freq,
        &config,
    );
    assert!(
        excess < 35.0,
        "scattered conifers still cost {excess:.1} dB over bare earth"
    );
    assert!(excess > 0.0, "they are not free either");
}

#[test]
fn two_routes_combine_as_powers() {
    // Equal routes arrive 3 dB stronger than either alone.
    assert!((combine_paths_db(100.0, 100.0) - 96.99).abs() < 0.01);
    // A route 10 dB weaker barely contributes, and never makes it worse.
    assert!((combine_paths_db(100.0, 110.0) - 99.59).abs() < 0.01);
    assert!(combine_paths_db(100.0, 200.0) <= 100.0);
    assert!(combine_paths_db(100.0, 200.0) > 99.9);
    // Order cannot matter.
    assert_eq!(combine_paths_db(90.0, 120.0), combine_paths_db(120.0, 90.0));
}

#[test]
fn climbing_out_of_clutter_is_charged_only_while_below_it() {
    let config = crate::engine::landcover::LandCoverConfig::default();
    // Clear of the canopy: nothing to climb.
    assert_eq!(terminal_immersion_db(30.0, 25.0, 42, &config), 0.0);
    assert_eq!(terminal_immersion_db(10.0, 0.0, 42, &config), 0.0);
    // Buried, and deeper costs more, up to the ceiling.
    let shallow = terminal_immersion_db(10.0, 15.0, 42, &config);
    let deep = terminal_immersion_db(2.0, 61.0, 42, &config);
    assert!(shallow > 0.0 && deep > shallow);
    assert!(deep < MAX_TERMINAL_IMMERSION_DB);
}

#[test]
fn an_interval_with_no_measured_surface_keeps_its_categorical_height() {
    assert_eq!(interval_obstruction_height(Vec::new()), None);
    assert_eq!(interval_obstruction_height(vec![4.0]), Some(4.0));
}

#[test]
fn percentile_selection_matches_full_sort_exactly() {
    let cases: &[Vec<f64>] = &[
        vec![],
        vec![42.0],
        vec![1.0, 2.0],
        vec![2.0, 1.0],
        vec![5.0, 1.0, 4.0, 2.0, 3.0],
        vec![-0.0, 0.0, -1.0, 1.0, 0.0],
        vec![10.0, 10.0, 10.0, 10.0],
        vec![f64::NEG_INFINITY, -100.0, 0.0, 100.0, f64::INFINITY],
        (0..100).map(|i| ((i * 37) % 100) as f64).collect(),
    ];
    for case in cases {
        let mut sorted = case.clone();
        sorted.sort_by(f64::total_cmp);
        let expected_interval = if sorted.is_empty() {
            None
        } else {
            let rank =
                ((sorted.len() - 1) as f64 * PROFILE_OBSTRUCTION_PERCENTILE).round() as usize;
            sorted.get(rank).copied()
        };
        let mut test_case = case.clone();
        assert_eq!(
            interval_obstruction_height_slice(&mut test_case),
            expected_interval
        );
        assert_eq!(interval_obstruction_height(case.clone()), expected_interval);

        let expected_terminal = if sorted.is_empty() {
            None
        } else {
            let rank = ((sorted.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
            sorted.get(rank).copied()
        };
        if !sorted.is_empty() {
            let rank = ((case.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
            let mut mut_case = case.clone();
            let (_, &mut val, _) = mut_case.select_nth_unstable_by(rank, f64::total_cmp);
            assert_eq!(Some(val), expected_terminal);
        }
    }
}

#[test]
fn water_keeps_categorical_height_while_developed_land_uses_dsm() {
    assert_eq!(class_aware_surface_height(11, 18.0, 0.0), 0.0);
    assert_eq!(class_aware_surface_height(24, 18.0, 20.0), 18.0);
}

#[test]
fn settings_default_to_legacy_itm_behavior() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    assert!(!settings.enabled());
    assert_eq!(settings.blob_max_range_m, 1_000.0);
    assert_eq!(settings.link_half_width_m, 3.0);
    assert_eq!(settings.surface_context_m, 250.0);
}
