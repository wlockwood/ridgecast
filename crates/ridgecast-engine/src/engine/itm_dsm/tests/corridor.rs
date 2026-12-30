//! Bare-terrain pruning and corridor request geometry.

use super::*;

#[test]
fn a_path_far_above_the_ground_needs_no_point_cloud_between_its_ends() {
    // 20 km between two 600 m masts over flat ground: nothing a surface can
    // represent comes within reach of the path anywhere but its ends.
    let ground = vec![0.0; 64];
    let spans = obstructable_corridor_spans(&CorridorClearance {
        bare_profile: &ground,
        classes: &[],
        distance_m: 20_000.0,
        freq_mhz: 915.0,
        a_height_agl_m: 600.0,
        b_height_agl_m: 600.0,
    });
    // The terminals are always kept, and nothing in between.
    assert_eq!(spans.len(), 2, "expected only the two ends: {spans:?}");
    assert!(spans[0].0 == 0.0 && spans[0].1 < 0.1, "{spans:?}");
    assert!(spans[1].1 == 1.0 && spans[1].0 > 0.9, "{spans:?}");
}

#[test]
fn a_path_close_to_the_ground_still_asks_for_all_of_it() {
    let ground = vec![0.0; 64];
    let spans = obstructable_corridor_spans(&CorridorClearance {
        bare_profile: &ground,
        classes: &[],
        distance_m: 8_000.0,
        freq_mhz: 915.0,
        a_height_agl_m: 20.0,
        b_height_agl_m: 20.0,
    });
    assert_eq!(spans, vec![(0.0, 1.0)]);
}

/// A hill under an otherwise high path pulls back only the ground beneath
/// it — that is the whole saving, so it has to be a *span*, not the corridor.
#[test]
fn a_ridge_under_a_high_path_pulls_back_only_its_own_ground() {
    let mut ground = vec![0.0; 101];
    for (index, sample) in ground.iter_mut().enumerate() {
        if (48..=52).contains(&index) {
            *sample = 560.0;
        }
    }
    let spans = obstructable_corridor_spans(&CorridorClearance {
        bare_profile: &ground,
        classes: &[],
        distance_m: 20_000.0,
        freq_mhz: 915.0,
        a_height_agl_m: 600.0,
        b_height_agl_m: 600.0,
    });
    assert_eq!(spans.len(), 3, "expected two ends and the ridge: {spans:?}");
    let ridge = spans[1];
    assert!(ridge.0 < 0.48 && ridge.1 > 0.52, "ridge span {ridge:?}");
    assert!(
        ridge.1 - ridge.0 < 0.2,
        "the ridge pulled back far more than its own ground: {ridge:?}"
    );
}

/// Dense development is the one place a building can stand far above what
/// the categorical model would predict, so it earns a taller allowance.
#[test]
fn dense_development_keeps_ground_that_open_country_would_not() {
    let ground = vec![0.0; 64];
    let clearance = |classes: &[u8]| {
        obstructable_corridor_spans(&CorridorClearance {
            bare_profile: &ground,
            classes,
            distance_m: 6_000.0,
            freq_mhz: 915.0,
            a_height_agl_m: 250.0,
            b_height_agl_m: 250.0,
        })
    };
    let open = clearance(&[]);
    assert_eq!(open.len(), 2, "open country kept the middle: {open:?}");

    // 24 is NLCD Developed, High Intensity.
    let urban = clearance(&[24u8; 64]);
    assert_eq!(
        urban,
        vec![(0.0, 1.0)],
        "a path 250 m over a city center skipped its ground: {urban:?}"
    );
}

/// Clutter only ever adds loss, so ground under a path that already fails
/// on bare terrain cannot rescue it and is never worth downloading. The
/// gate that enforces this is `pair_survives_bare_terrain`, applied before
/// a pair can become a corridor at all.
#[test]
fn a_path_blocked_by_bare_terrain_is_never_worth_a_point_cloud() {
    let mut blocked = vec![0.0; 64];
    for sample in blocked.iter_mut().skip(20).take(24) {
        *sample = 900.0;
    }
    let step_m = 20_000.0 / 63.0;
    assert!(
        !pair_survives_with_default_settings(915.0, 10.0, 10.0, step_m, &blocked, 120.0, -5.0),
        "a path through a 900 m ridge was kept for a point-cloud download"
    );
}

#[test]
fn spans_measured_one_way_reverse_with_the_terminals() {
    let spans = vec![(0.0, 0.1), (0.4, 0.5)];
    assert_eq!(
        reversed_spans(&spans),
        vec![(0.5, 0.6), (0.9, 1.0)],
        "reversing a corridor must reverse the ground it asks for"
    );
    for (round_tripped, original) in reversed_spans(&reversed_spans(&spans))
        .into_iter()
        .zip(&spans)
    {
        assert!((round_tripped.0 - original.0).abs() < 1e-9);
        assert!((round_tripped.1 - original.1).abs() < 1e-9);
    }
}

#[test]
fn link_requests_ignore_the_node_context_margin() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let link = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.01, -121.99),
        settings.link_half_width_m,
        Vec::new(),
        &settings,
    );

    assert_eq!(link.corridor_half_width_m, 3.0);
    assert_eq!(link.surface_context_m, 0.0);
}

#[test]
fn configured_itm_can_reject_a_bare_earth_failure_before_lidar() {
    let mut settings = crate::engine::propagation::PropagationSettings::default();
    settings.itm.reliability_percent = 90.0;
    let profile = flat_profile(101);
    let loss = crate::engine::propagation::calculate_path_loss_with_settings(
        &settings, 915.0, 10.0, 8.0, 30.0, &profile,
    )
    .path_loss_db;
    assert!(loss.is_finite());
    assert!(!pair_survives_bare_terrain_with_settings(
        &settings,
        915.0,
        10.0,
        8.0,
        30.0,
        &profile,
        loss - 20.0,
        0.0,
    ));
}

#[test]
fn uncertain_bare_earth_inputs_keep_the_lidar_request() {
    let settings = crate::engine::propagation::PropagationSettings::default();
    let profile = flat_profile(21);
    for (budget, threshold) in [(f64::NAN, 0.0), (100.0, f64::NAN)] {
        assert!(pair_survives_bare_terrain_with_settings(
            &settings, 915.0, 10.0, 8.0, 30.0, &profile, budget, threshold,
        ));
    }
}

#[test]
fn a_pair_that_closes_over_bare_ground_is_kept_for_lidar() {
    // 600 m of flat ground with a generous budget: nothing about landform
    // rules this out, so it must reach the point-cloud plan.
    assert!(pair_survives_with_default_settings(
        911.0,
        10.0,
        8.0,
        30.0,
        &flat_profile(21),
        150.0,
        10.0,
    ));
}

#[test]
fn a_pair_a_ridge_already_kills_is_not_worth_downloading() {
    // The same link with a hill through the middle, and a budget that
    // cannot absorb the diffraction. Clutter only ever adds loss, so no
    // amount of LiDAR could rescue this.
    let mut profile = flat_profile(21);
    for (index, height) in profile.iter_mut().enumerate() {
        if (8..=12).contains(&index) {
            *height += 220.0;
        }
    }
    assert!(!pair_survives_with_default_settings(
        911.0, 10.0, 8.0, 30.0, &profile, 95.0, 10.0,
    ));
}

#[test]
fn pruning_keeps_a_borderline_pair_rather_than_guessing() {
    // Sitting just under the threshold, inside the margin: the profile is
    // coarse and the terminals move once clutter is known, so refusing to
    // fetch here would be an irreversible decision made on a rough number.
    let profile = flat_profile(21);
    let loss = crate::engine::propagation::calculate_path_loss_with_settings(
        &crate::engine::propagation::PropagationSettings::default(),
        911.0,
        10.0,
        8.0,
        30.0,
        &profile,
    )
    .path_loss_db;
    let threshold = 10.0;
    // A budget that lands the pair 3 dB below the threshold.
    let budget = loss + threshold - 3.0;
    assert!(
        pair_survives_with_default_settings(911.0, 10.0, 8.0, 30.0, &profile, budget, threshold),
        "a pair {BARE_TERRAIN_PRUNE_MARGIN_DB} dB of slack should have kept was dropped"
    );
    // Far enough below and it goes.
    let hopeless = loss + threshold - BARE_TERRAIN_PRUNE_MARGIN_DB - 10.0;
    assert!(!pair_survives_with_default_settings(
        911.0, 10.0, 8.0, 30.0, &profile, hopeless, threshold,
    ));
}

#[test]
fn a_profile_too_short_to_judge_is_never_pruned() {
    // Nothing to learn from two points; let the full pass decide.
    assert!(pair_survives_with_default_settings(
        911.0,
        10.0,
        8.0,
        30.0,
        &[120.0, 120.0],
        0.0,
        99.0
    ));
    assert!(pair_survives_with_default_settings(
        911.0,
        10.0,
        8.0,
        0.0,
        &flat_profile(21),
        0.0,
        99.0
    ));
}

#[test]
fn a_miss_builds_wider_than_it_was_asked_to() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let asked = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.002, -121.998),
        settings.link_half_width_m,
        vec![vec![(-122.0, 47.0), (-121.998, 47.002)]],
        &settings,
    );
    let built = expanded_for_miss(&asked);

    assert_eq!(
        built.surface_context_m,
        asked.surface_context_m * MISS_CONTEXT_EXPANSION
    );
    // Only the margin moves: the corridor the answer depends on, the
    // resolution and the provider must all be what was asked for, or the
    // surface would no longer mean the same thing.
    assert_eq!(built.corridor_half_width_m, asked.corridor_half_width_m);
    assert_eq!(built.dsm_resolution_m, asked.dsm_resolution_m);
    assert_eq!(built.dsm_source, asked.dsm_source);
    assert_eq!(built.a.lat, asked.a.lat);
    assert_eq!(built.b.lon, asked.b.lon);
    assert_eq!(built.clutter_footprints, asked.clutter_footprints);
}

#[test]
fn a_generous_configured_margin_cannot_run_away_when_doubled() {
    let settings = crate::engine::propagation::ItmDsmSettings {
        catalog_source_id: None,
        surface_context_m: MAX_EXPANDED_CONTEXT_M - 100.0,
        ..Default::default()
    };
    let asked = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.002, -121.998),
        settings.link_half_width_m,
        vec![vec![(-122.0, 47.0), (-121.998, 47.002)]],
        &settings,
    );
    assert_eq!(
        expanded_for_miss(&asked).surface_context_m,
        MAX_EXPANDED_CONTEXT_M
    );
}

#[test]
fn a_link_miss_has_no_node_context_margin() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let link = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.002, -121.998),
        settings.link_half_width_m,
        Vec::new(),
        &settings,
    );
    let built = expanded_for_miss(&link);

    assert_eq!(link.surface_context_m, 0.0);
    assert_eq!(built.surface_context_m, 0.0);
    assert_eq!(built.corridor_half_width_m, link.corridor_half_width_m);
}

#[test]
fn compatible_larger_area_can_satisfy_a_smaller_link_request() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let requested = request(
        ("a".to_string(), 47.0, -122.0),
        ("b".to_string(), 47.002, -121.998),
        settings.link_half_width_m,
        Vec::new(),
        &settings,
    );
    let requested_frame = geometry::LocalFrame::for_pair(&requested);
    let requested_rings = geometry::surface_rings(&requested, &requested_frame);
    let requested_ring = ring_to_wgs84(&requested_rings[0], &requested_frame);
    let requested_bounds =
        bounds_for_rings(&requested_rings, &requested_frame).expect("request bounds");

    let mut larger = requested.clone();
    larger.surface_context_m += 100.0;
    let larger_frame = geometry::LocalFrame::for_pair(&larger);
    let larger_rings = geometry::surface_rings(&larger, &larger_frame);
    let descriptor = SurfaceDescriptor {
        key: "larger".to_string(),
        directory: PathBuf::new(),
        bounds: bounds_for_rings(&larger_rings, &larger_frame).expect("larger bounds"),
        frame: larger_frame,
        dsm_source: Some(larger.dsm_source),
        catalog_source_id: larger.catalog_source_id.clone(),
        catalog_revision: larger.catalog_revision,
        resolution_m: larger.dsm_resolution_m,
        coverage_ring: ring_to_wgs84(&larger_rings[0], &larger_frame),
        coverage_rings: multipart_coverage(&larger_rings, &larger_frame),
        request_kind: Some(SurfaceRequestKind::Link),
        attribution: CoverageAttribution::default(),
        disk_bytes: 0,
        support_summary: SupportSummary::default(),
        source_complete: true,
        content_digest: None,
        fingerprint: None,
        has_supplied_surfaces: false,
        validated_inventory: None,
    };
    assert!(descriptor_covers(
        &descriptor,
        &requested,
        std::slice::from_ref(&requested_ring),
        requested_bounds,
    ));

    let mut wrong_source = descriptor;
    wrong_source.dsm_source = Some(DsmSource::NoaaDigitalCoast);
    assert!(!descriptor_covers(
        &wrong_source,
        &requested,
        &[requested_ring],
        requested_bounds,
    ));
}

// Each request reads the process-wide catalog, which other tests replace.
// Hold its revision fixed while comparing snapped geometry across requests.
const SNAP_TEST_REVISION: Option<[u8; 32]> = Some([1; 32]);

#[test]
fn neighbouring_blobs_share_one_surface_instead_of_one_each() {
    // Twenty-five nodes scattered over about a square kilometer, the shape
    // of a real neighbourhood. Each prepares a blob, and before the crops
    // were snapped to a shared grid each got its own surface: same ground,
    // twenty-five downloads, twenty-five entries. Snapped, the ones that
    // sit in the same cell collapse onto one another.
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let mut keys = std::collections::HashSet::new();
    for row in 0..5 {
        for col in 0..5 {
            // ~90 m apart in latitude, ~130 m in longitude: comfortably
            // inside one snap cell in places, across a boundary in others.
            let lat = 47.0 + f64::from(row) * 0.0008;
            let lon = -122.0 + f64::from(col) * 0.0017;
            let footprint = vec![
                (lon - 0.0002, lat - 0.0002),
                (lon + 0.0002, lat - 0.0002),
                (lon + 0.0002, lat + 0.0002),
                (lon - 0.0002, lat + 0.0002),
                (lon - 0.0002, lat - 0.0002),
            ];
            let mut request = request(
                ("blob".to_string(), lat, lon),
                ("edge".to_string(), lat, lon + 0.00001),
                1.0,
                vec![footprint],
                &settings,
            );
            request.catalog_revision = SNAP_TEST_REVISION;
            keys.insert(surface_key_for(&request));
        }
    }
    assert!(
        keys.len() < 25,
        "snapping bought nothing: {} nodes still produced {} surfaces",
        25,
        keys.len()
    );
}

#[test]
fn the_same_ground_reached_from_two_frames_is_one_surface() {
    // The two requests are centered in different places, so their local
    // frames differ; snapping puts them on the same rectangle of ground.
    // If the key were expressed in frame coordinates they would still be
    // two entries, and the snapping above would be wasted.
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let tiny = |lat: f64, lon: f64| {
        vec![vec![
            (lon - 0.00002, lat - 0.00002),
            (lon + 0.00002, lat - 0.00002),
            (lon + 0.00002, lat + 0.00002),
            (lon - 0.00002, lat + 0.00002),
            (lon - 0.00002, lat - 0.00002),
        ]]
    };
    let mut near = request(
        ("a".to_string(), 47.0005, -122.0005),
        ("b".to_string(), 47.0005, -122.00049),
        1.0,
        tiny(47.0005, -122.0005),
        &settings,
    );
    near.catalog_revision = SNAP_TEST_REVISION;
    let mut far = request(
        ("c".to_string(), 47.0007, -122.0007),
        ("d".to_string(), 47.0007, -122.00069),
        1.0,
        tiny(47.0007, -122.0007),
        &settings,
    );
    far.catalog_revision = SNAP_TEST_REVISION;
    assert_eq!(
        surface_key_for(&near),
        surface_key_for(&far),
        "one rectangle of ground resolved to two cache entries"
    );

    let mut changed = far.clone();
    changed.catalog_revision = Some([2; 32]);
    assert_ne!(surface_key_for(&far), surface_key_for(&changed));
    changed.catalog_revision = SNAP_TEST_REVISION;
    changed.catalog_source_id = Some("microsoft-3dep-copc".into());
    assert_ne!(surface_key_for(&far), surface_key_for(&changed));
}

#[test]
fn blob_footprint_gets_one_regular_context_rectangle() {
    let settings = crate::engine::propagation::ItmDsmSettings::default();
    let footprint = vec![
        (-122.001, 47.001),
        (-122.000, 47.001),
        (-122.000, 47.002),
        (-122.001, 47.002),
        (-122.001, 47.001),
    ];
    let request = request(
        ("blob".to_string(), 47.0, -122.0),
        ("edge".to_string(), 47.0, -121.99999),
        1.0,
        vec![footprint],
        &settings,
    );
    let frame = geometry::LocalFrame::for_pair(&request);
    let footprint_local: Vec<_> = request.clutter_footprints[0]
        .iter()
        .map(|(lon, lat)| frame.forward(*lat, *lon))
        .collect();
    let footprint_min_x = footprint_local
        .iter()
        .map(|(x, _)| *x)
        .fold(f64::INFINITY, f64::min);
    let footprint_max_y = footprint_local
        .iter()
        .map(|(_, y)| *y)
        .fold(f64::NEG_INFINITY, f64::max);
    let rings = geometry::surface_rings(&request, &frame);

    assert_eq!(rings.len(), 1);
    assert_eq!(rings[0].len(), 5);
    let crop_min_x = rings[0]
        .iter()
        .map(|(x, _)| *x)
        .fold(f64::INFINITY, f64::min);
    let crop_max_y = rings[0]
        .iter()
        .map(|(_, y)| *y)
        .fold(f64::NEG_INFINITY, f64::max);
    // The margin is a floor, not an exact figure: the crop is rounded out
    // to the shared grid so neighbouring requests land on one rectangle.
    // It may therefore be up to a cell larger, but never smaller.
    assert!(
        footprint_min_x - crop_min_x >= 250.0 - 0.01,
        "crop came inside the requested margin"
    );
    assert!(crop_max_y - footprint_max_y >= 250.0 - 0.01);
    assert!(
        footprint_min_x - crop_min_x < 250.0 + 260.0,
        "crop grew by more than one grid cell"
    );
    let bounds = bounds_for_rings(&rings, &frame).expect("crop bounds");
    assert!(bounds.north >= 47.002);
    assert!(bounds.west <= -122.001);
}
