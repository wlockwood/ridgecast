mod kernel_regressions {
    use super::*;

    #[test]
    fn supplied_canopy_matches_the_allocating_route_for_every_prefix() {
        use crate::engine::propagation::{PropagationModel, PropagationSettings};
        let config = crate::engine::landcover::LandCoverConfig::default();
        let terrain: Vec<_> = (0..35)
            .map(|i| 100.0 + (i as f64 * 0.4).sin() * 5.0)
            .collect();
        let clutter: Vec<_> = (0..35)
            .map(|i| {
                if i % 5 == 0 {
                    -2.0
                } else {
                    15.0 + (i % 7) as f64
                }
            })
            .collect();
        let classes: Vec<_> = (0..35).map(|i| [11, 23, 41, 42, 43][i % 5]).collect();
        let canopy: Vec<_> = terrain
            .iter()
            .zip(&clutter)
            .map(|(a, b)| a + b.max(0.0))
            .collect();
        for model in [
            PropagationModel::ItmLongleyRice,
            PropagationModel::ItuRP1812,
            PropagationModel::ItuRP1812Complete,
        ] {
            let settings = PropagationSettings {
                model,
                ..Default::default()
            };
            for end in 2..=terrain.len() {
                let actual = clutter_excess_db_with_canopy(
                    &settings,
                    100.0,
                    &terrain[..end],
                    &clutter[..end],
                    &canopy[..end],
                    &classes[..end],
                    CanopyDensity::UNMEASURED,
                    4.0,
                    8.0,
                    30.0,
                    915.0,
                    &config,
                );
                let expected = clutter_excess_db_with_settings(
                    &settings,
                    100.0,
                    &terrain[..end],
                    &clutter[..end],
                    &classes[..end],
                    CanopyDensity::UNMEASURED,
                    4.0,
                    8.0,
                    30.0,
                    915.0,
                    &config,
                );
                assert_eq!(actual, expected, "{model:?}, prefix {end}");
                let reference = reference_clutter_excess_db(
                    &settings,
                    100.0,
                    &terrain[..end],
                    &clutter[..end],
                    &classes[..end],
                    CanopyDensity::UNMEASURED,
                    4.0,
                    8.0,
                    30.0,
                    915.0,
                    &config,
                );
                assert!(
                    (actual - reference).abs() <= 1e-12,
                    "{model:?}, prefix {end}: {actual} vs {reference}"
                );
            }
        }
    }

    #[test]
    fn preordered_overlay_input_is_borrowed_and_duplicates_keep_legacy_precedence() {
        let (first, _) = transect(vec![3.0; 10]);
        let (second, _) = transect(vec![9.0; 10]);
        let mut ordered = vec![first.clone(), second];
        order_overlays(&mut ordered);
        assert!(matches!(ordered_overlays(&ordered), Cow::Borrowed(_)));
        ordered.push(first);
        let mut reference = ordered.clone();
        order_overlays(&mut reference);
        let actual = ordered_overlays(&ordered);
        assert_eq!(actual.len(), reference.len());
        assert!(
            actual
                .iter()
                .zip(reference.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b))
        );
    }

    #[test]
    fn mismatched_supplied_canopy_returns_zero() {
        assert_eq!(
            clutter_excess_db_with_canopy(
                &crate::engine::propagation::PropagationSettings::default(),
                100.0,
                &[100.0; 3],
                &[20.0; 3],
                &[120.0; 2],
                &[41; 3],
                CanopyDensity::UNMEASURED,
                2.0,
                2.0,
                30.0,
                915.0,
                &crate::engine::landcover::LandCoverConfig::default(),
            ),
            0.0,
        );
    }

    #[test]
    fn half_interval_reuse_preserves_original_floating_point_sample_sequence() {
        for denominator in [2, 3, 7, 10, 32, 599] {
            for substeps in [1, 3, 4, 64] {
                let mut cache = HalfIntervalSamples::new();
                let mut calls = 0;
                for index in 1..denominator {
                    let mut actual = Vec::new();
                    cache.sample(
                        index,
                        denominator as f64,
                        substeps,
                        |t, offset| {
                            calls += 1;
                            Some((t.to_bits(), offset.to_bits()))
                        },
                        |sample| actual.push(sample),
                    );
                    let start = (index - 1) as f64 / denominator as f64;
                    let end = (index + 1) as f64 / denominator as f64;
                    let mut expected = Vec::new();
                    for step in 1..=substeps * 2 {
                        let t = start + (end - start) * (step as f64 / (substeps * 2) as f64);
                        for offset in PROFILE_STRIP_LANES {
                            expected.push((t.to_bits(), offset.to_bits()));
                        }
                    }
                    assert_eq!(
                        actual, expected,
                        "denominator {denominator}, index {index}, substeps {substeps}"
                    );
                }
                if denominator == 32 && substeps == 4 {
                    assert_eq!(calls, 32 * 4 * 3, "each dyadic half segment is read once");
                }
            }
        }
    }

    #[test]
    fn mixed_class_foliage_agrees_with_the_frozen_grouped_rate_reference() {
        let config = crate::engine::landcover::LandCoverConfig::default();
        for points in [2, 3, 35, 600] {
            let terrain: Vec<_> = (0..points)
                .map(|i| 100.0 + (i as f64 * 0.4).sin() * 5.0)
                .collect();
            let clutter: Vec<_> = (0..points)
                .map(|i| {
                    if i % 5 == 0 {
                        -2.0
                    } else {
                        15.0 + (i % 7) as f64
                    }
                })
                .collect();
            let classes: Vec<_> = (0..points).map(|i| [11, 23, 41, 42, 43][i % 5]).collect();
            for (tx, rx) in [(2.0, 2.0), (2.0, 30.0), (30.0, 2.0), (30.0, 30.0)] {
                for step in [0.01, 1.0, 30.0] {
                    let expected = reference_foliage_loss_db(
                        &terrain,
                        &clutter,
                        &classes,
                        CanopyDensity::UNMEASURED,
                        tx,
                        rx,
                        step,
                        &config,
                    );
                    let actual = foliage_loss_db(
                        &terrain,
                        &clutter,
                        &classes,
                        CanopyDensity::UNMEASURED,
                        tx,
                        rx,
                        step,
                        &config,
                    );
                    assert!((actual - expected).abs() <= 1e-12, "{actual} vs {expected}");
                }
            }
        }
    }

    #[test]
    fn measured_interval_composition_must_be_repeated_in_the_reverse_direction() {
        let mut heights = vec![0.0; 17];
        heights[12..].fill(30.0);
        let (overlay, longitude) = transect(heights);
        let overlays = [overlay];
        let start = (0.0, 0.0);
        let end = (0.0, longitude);
        let forward = compose_clutter_profile_with_policy(
            &[0.0; 3],
            &[41; 3],
            start,
            end,
            &overlays,
            GroundPolicy::ConservativeV1,
        );
        let reverse = compose_clutter_profile_with_policy(
            &[0.0; 3],
            &[41; 3],
            end,
            start,
            &overlays,
            GroundPolicy::ConservativeV1,
        );

        // Eight along-path positions exclude the interval's start and include
        // its end. Forward sees three tall samples, reverse sees only two;
        // their upper quartiles therefore differ despite sharing the terrain.
        assert_eq!(forward[1], 30.0);
        assert_eq!(reverse[1], 0.0);
        assert_ne!(
            reverse[1],
            forward.iter().copied().rev().collect::<Vec<_>>()[1]
        );
    }

    #[test]
    fn composed_height_and_density_agree_with_frozen_interval_reference() {
        let heights: Vec<_> = (0..137)
            .map(|i| {
                if i % 11 == 0 {
                    geometry::NODATA
                } else {
                    (i % 31) as f32
                }
            })
            .collect();
        let (first, longitude) = transect(heights);
        let mut first = (*first).clone();
        first.density = vec![geometry::DensityRaster {
            width: 137,
            height: 1,
            origin_x: 0.0,
            origin_y: 0.0,
            resolution_m: 1.0,
            percent: (0..137)
                .map(|i| {
                    if i % 7 == 0 {
                        geometry::DENSITY_NODATA
                    } else {
                        (i % 101) as u8
                    }
                })
                .collect(),
        }];
        let first = Arc::new(first.with_ordering_digest());
        let (second, _) = transect(vec![7.0; 137]);
        for overlays in [
            vec![first.clone(), second.clone(), first.clone()],
            vec![second.clone(), first.clone()],
            vec![],
        ] {
            for points in [0, 1, 2, 3, 8, 11, 33, 100] {
                let categorical: Vec<_> = (0..points).map(|i| (i % 9) as f64).collect();
                let classes: Vec<_> = (0..points).map(|i| [11, 12, 23, 41, 42][i % 5]).collect();
                for (start, end) in [
                    ((0.0, 0.0), (0.0, longitude)),
                    ((0.0, longitude), (0.0, 0.0)),
                ] {
                    for policy in [
                        GroundPolicy::ConservativeV1,
                        GroundPolicy::LegacyMinimumReturnV1,
                    ] {
                        assert_eq!(
                            compose_clutter_profile_with_policy(
                                &categorical,
                                &classes,
                                start,
                                end,
                                &overlays,
                                policy
                            ),
                            reference_compose_clutter_profile_with_policy(
                                &categorical,
                                &classes,
                                start,
                                end,
                                &overlays,
                                policy
                            )
                        );
                    }
                    assert_eq!(
                        compose_clutter_density(&categorical, start, end, &overlays),
                        reference_compose_clutter_density(&categorical, start, end, &overlays)
                    );
                }
            }
        }
    }
    #[allow(clippy::too_many_arguments)]
    fn reference_clutter_excess_db(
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
        let points = bare_terrain_m.len();
        if points < 2 || clutter_m.len() != points || !bare_loss_db.is_finite() {
            return 0.0;
        }

        let through_excess = reference_foliage_loss_db(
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
        let canopy: Vec<f64> = bare_terrain_m
            .iter()
            .zip(clutter_m)
            .map(|(ground, clutter)| ground + clutter.max(0.0))
            .collect();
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

    fn reference_compose_clutter_density(
        categorical_clutter_m: &[f64],
        start: (f64, f64),
        end: (f64, f64),
        overlays: &[Arc<PreparedOverlay>],
    ) -> Vec<u8> {
        let mut ordered = overlays.to_vec();
        order_overlays(&mut ordered);
        let overlays = ordered.as_slice();
        let points = categorical_clutter_m.len();
        if points == 0 || overlays.is_empty() {
            return vec![geometry::DENSITY_NODATA; points];
        }
        let denominator = points.saturating_sub(1).max(1) as f64;
        let distance_m =
            crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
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
            let lon =
                geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
            overlays
                .iter()
                .find_map(|overlay| overlay.sample_density(lat, lon))
        };

        (0..points)
            .map(|index| {
                // The same strip the height is summarised over, so the two profiles
                // describe the same ground.
                let (start_t, end_t) = if index == 0 {
                    (0.0, 0.0)
                } else if index + 1 == points {
                    (1.0, 1.0)
                } else {
                    (
                        (index - 1) as f64 / denominator,
                        (index + 1) as f64 / denominator,
                    )
                };
                let mut total = 0_u32;
                let mut count = 0_u32;
                let steps = if start_t == end_t { 1 } else { substeps * 2 };
                for step in 1..=steps {
                    let fraction = step as f64 / steps as f64;
                    let t = start_t + (end_t - start_t) * fraction;
                    for offset in PROFILE_STRIP_LANES {
                        if let Some(percent) = measured_at(t, offset) {
                            total += u32::from(percent);
                            count += 1;
                        }
                    }
                }
                // Rounded rather than truncated, so a strip that is uniformly one
                // percentage comes back as exactly that percentage. No samples at
                // all is not a density of zero — it is the absence of one.
                match (total + count / 2).checked_div(count) {
                    Some(mean) => mean as u8,
                    None => geometry::DENSITY_NODATA,
                }
            })
            .collect()
    }

    fn reference_compose_clutter_profile_with_policy(
        categorical_clutter_m: &[f64],
        land_cover_classes: &[u8],
        start: (f64, f64),
        end: (f64, f64),
        overlays: &[Arc<PreparedOverlay>],
        policy: GroundPolicy,
    ) -> Vec<f64> {
        let mut ordered = overlays.to_vec();
        order_overlays(&mut ordered);
        let overlays = ordered.as_slice();
        let points = categorical_clutter_m.len();
        if points == 0 || overlays.is_empty() {
            return categorical_clutter_m.to_vec();
        }
        let denominator = points.saturating_sub(1).max(1) as f64;
        let distance_m =
            crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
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
            let lon =
                geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
            let profile_index = (t * denominator).round() as usize;
            let class = land_cover_classes.get(profile_index).copied().unwrap_or(0);
            let fallback = categorical_clutter_m
                .get(profile_index)
                .copied()
                .unwrap_or(0.0);
            match sample_overlays_with_policy(overlays, lat, lon, policy) {
                SurfaceSample::Measured(height) => {
                    Some(class_aware_surface_height(class, height, fallback))
                }
                SurfaceSample::MissingData => Some(fallback),
                SurfaceSample::OutsideFootprint => None,
            }
        };
        let mut samples = Vec::with_capacity(substeps * 2 * PROFILE_STRIP_LANES.len());
        let mut result = Vec::with_capacity(points);
        for (index, fallback) in categorical_clutter_m.iter().enumerate() {
            if index == 0 || index + 1 == points {
                let t = index as f64 / denominator;
                let class = land_cover_classes.get(index).copied().unwrap_or(0);
                let lat = start.0 + (end.0 - start.0) * t;
                let lon = geometry::interpolate_lon(start.1, end.1, t);
                result.push(
                    terminal_surface_height_with_policy(overlays, lat, lon, policy)
                        .map(|height| class_aware_surface_height(class, height, *fallback))
                        .unwrap_or(*fallback),
                );
                continue;
            }
            let start_t = (index - 1) as f64 / denominator;
            let end_t = (index + 1) as f64 / denominator;
            samples.clear();
            for step in 1..=substeps * 2 {
                let fraction = step as f64 / (substeps * 2) as f64;
                let t = start_t + (end_t - start_t) * fraction;
                for offset in PROFILE_STRIP_LANES {
                    if let Some(sample) = measured_at(t, offset) {
                        samples.push(sample);
                    }
                }
            }
            result.push(interval_obstruction_height_slice(&mut samples).unwrap_or(*fallback));
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    fn reference_foliage_loss_db(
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

        // Depth is accumulated per land-cover class so a path crossing forest and
        // then open farmland is charged each at its own rate.
        let mut depth_by_rate: Vec<(f64, f64)> = Vec::new();
        for index in 0..points - 1 {
            let class = land_cover_classes.get(index).copied().unwrap_or(0);
            // LiDAR return ratios are retained as diagnostic surface metadata, but
            // they are not pulse-penetration measurements and therefore cannot
            // safely replace the calibrated categorical density. Multi-return
            // pulses would otherwise make dense acquisitions look artificially
            // lossy. Keep attenuation on the land-cover model until a pulse-aware
            // estimator is available.
            let rate = HORIZONTAL_ATTENUATION_SCALE * config.clutter_attenuation_rate(class);
            if rate <= 0.0 {
                continue;
            }
            // Clearance of the ray above the clutter top at each end of the step.
            let near = ray_at(index) - (terrain_m[index] + clutter_m[index].max(0.0));
            let far = ray_at(index + 1) - (terrain_m[index + 1] + clutter_m[index + 1].max(0.0));

            let inside = if near <= 0.0 && far <= 0.0 {
                1.0
            } else if near > 0.0 && far > 0.0 {
                0.0
            } else {
                // The ray crosses the canopy top somewhere inside this step; take
                // the fraction on the buried side of the crossing.
                let span = (near - far).abs().max(f64::EPSILON);
                if near <= 0.0 {
                    near.abs() / span
                } else {
                    far.abs() / span
                }
            };
            if inside <= 0.0 {
                continue;
            }
            let depth = inside * step_m;
            match depth_by_rate.iter_mut().find(|(r, _)| *r == rate) {
                Some((_, total)) => *total += depth,
                None => depth_by_rate.push((rate, depth)),
            }
        }

        // Saturating in the *total* rather than per class, so splitting a path
        // across two similar classes cannot cost more than crossing one of them.
        let linear: f64 = depth_by_rate.iter().map(|(rate, depth)| rate * depth).sum();
        if linear <= 0.0 {
            return 0.0;
        }
        MAX_PATH_FOLIAGE_DB * (1.0 - (-linear / MAX_PATH_FOLIAGE_DB).exp())
    }
}
