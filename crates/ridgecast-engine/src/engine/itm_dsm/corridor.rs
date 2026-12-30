//! Terrain clearance and the corridor spans that need measured surfaces.

/// Whether a pair is worth preparing LiDAR for, judged on bare earth alone.
///
/// The free-space gate that precedes this is very permissive — at 36 dBm into
/// −105 dBm it passes pairs tens of kilometers out. Running the path model over
/// terrain that is already cached costs microseconds and rejects everything
/// that fails on landform regardless of clutter, which is where the corridor
/// count actually falls. Only the survivors are worth a point-cloud download.
///
/// Deliberately optimistic: no clutter, and the terrain-only answer is compared
/// against a threshold with margin. Antenna elevations must already be fixed:
/// callers must retain requests for unresolved surface-relative mounts.
/// This decides what to *fetch*, and refusing to fetch is irreversible
/// within a run, while fetching one corridor too many merely costs time.
pub fn pair_survives_bare_terrain(
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    bare_profile: &[f64],
    budget_db: f64,
    threshold_db: f64,
) -> bool {
    pair_survives_bare_terrain_with_settings(
        &crate::engine::propagation::settings(),
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        bare_profile,
        budget_db,
        threshold_db,
    )
}

/// [`pair_survives_bare_terrain`] with captured settings. `bare_profile` is DEM elevation in
/// meters at `step_m` spacing; `budget_db` is the link budget and `threshold_db` the required
/// margin. Returns true (keep the pair) whenever the model cannot give a trustworthy bare-earth
/// answer: unsupported model, a profile under three points, or a non-finite loss.
#[expect(
    clippy::too_many_arguments,
    reason = "Match the link budget and bare profile inputs of the public screening API"
)]
pub fn pair_survives_bare_terrain_with_settings(
    settings: &crate::engine::propagation::PropagationSettings,
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    bare_profile: &[f64],
    budget_db: f64,
    threshold_db: f64,
) -> bool {
    // This evaluates the captured ITM environment itself, rather than assuming
    // that free space bounds an arbitrary environment's variability terms.
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice {
        return true;
    }
    if bare_profile.len() < 3
        || !step_m.is_finite()
        || step_m <= 0.0
        || !budget_db.is_finite()
        || !threshold_db.is_finite()
        || !tx_height_agl_m.is_finite()
        || !rx_height_agl_m.is_finite()
        || bare_profile.iter().any(|height| !height.is_finite())
    {
        // Incomplete or invalid inputs cannot justify refusing a download.
        return true;
    }
    let loss = crate::engine::propagation::calculate_path_loss_with_settings(
        settings,
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        bare_profile,
    )
    .path_loss_db;
    if !loss.is_finite() {
        return true;
    }
    budget_db - loss >= threshold_db - BARE_TERRAIN_PRUNE_MARGIN_DB
}

/// Slack allowed when pruning on terrain alone.
///
/// Clutter only ever adds loss, so a pair that fails on bare earth cannot be
/// rescued by it at fixed antenna elevations. A margin keeps borderline pairs
/// in despite terrain sampling and source uncertainty. Surface-relative mounts
/// must bypass the screen until their mounting elevations are known.
pub(super) const BARE_TERRAIN_PRUNE_MARGIN_DB: f64 = 6.0;

/// How far above bare ground a measured surface is expected to reach.
///
/// This is the height of the tallest thing a DSM is asked to represent —
/// canopy, masts, buildings — not of the tallest thing that exists. The
/// categorical model it supplements tops out at 25 m for evergreen forest and
/// 20 m for dense development, so 120 m is already several times the clutter
/// any of this ground is modeled as carrying.
pub const MAX_SURFACE_CLUTTER_M: f64 = 120.0;

/// The same allowance where NLCD calls the ground densely developed.
///
/// A city center is the one place a building can stand far above anything the
/// categorical model would predict, and the point of measuring the surface
/// there is precisely to catch it. Still bounded: a path three kilometers over
/// a downtown is clear of it, and fetching point clouds for that is waste.
///
/// This is a *planning* ceiling (which paths are worth acquiring LiDAR for), not a limit on
/// stored heights. Measured heights are clamped to 150 m by `class_aware_surface_height`, which
/// the one-byte obstruction storage (`OBSTRUCTION_CEILING_M`) cannot exceed anyway; the planning
/// ceiling is deliberately looser so a tall tower beside a path still triggers the fetch.
pub const MAX_DENSE_URBAN_SURFACE_CLUTTER_M: f64 = 400.0;

/// Effective earth radius at the usual k = 4/3, for the bulge a straight ray
/// has to clear.
const EFFECTIVE_EARTH_RADIUS_M: f64 = 8_500_000.0;

/// One path's clearance over the ground beneath it.
///
/// The profiles are evenly spaced from `a` to `b` and must be the same length
/// when `classes` is populated at all.
pub struct CorridorClearance<'a> {
    /// Bare-earth elevations from `a` to `b`.
    pub bare_profile: &'a [f64],
    /// NLCD class at each profile point. Empty when land cover is unavailable,
    /// in which case nowhere earns the dense-urban allowance.
    pub classes: &'a [u8],
    pub distance_m: f64,
    pub freq_mhz: f64,
    pub a_height_agl_m: f64,
    pub b_height_agl_m: f64,
}

/// Which fractions of a corridor, from `a` to `b`, could still be obstructed by
/// something a measured surface would find.
///
/// A point cloud is the most expensive thing a run downloads — hundreds of
/// megabytes for one long link — and a corridor buys it for the *whole* path
/// even where the path is a thousand meters in the air. Nothing a DSM can
/// represent reaches that high, so those stretches are bought for nothing.
///
/// This is also self-reinforcing in the useful direction: a long link is only
/// possible between two sites that are already high, which is exactly the case
/// where most of the corridor is far above the ground and most of the download
/// is waste.
///
/// The test is deliberately pessimistic — an under-fetch is a silent modeling
/// error, an over-fetch merely costs bytes — so a stretch is kept whenever the
/// ray clears the ground by less than [`MAX_SURFACE_CLUTTER_M`] *plus* the
/// first Fresnel radius, the earth's bulge is charged against the clearance
/// rather than ignored, both terminals are kept unconditionally, and every span
/// is widened by a sample at each end.
///
/// An empty result means no part of the path can be obstructed and no point
/// cloud is needed at all. See "Two gates, before anything is fetched" in
/// docs/concepts/clutter-and-lidar.md.
pub fn obstructable_corridor_spans(clearance: &CorridorClearance<'_>) -> Vec<(f64, f64)> {
    let profile = clearance.bare_profile;
    let count = profile.len();
    // Nothing to judge on: ask for the whole corridor, as if there were no
    // clearance information at all.
    if count < 2
        || !(clearance.distance_m.is_finite() && clearance.distance_m > 0.0)
        || !clearance.freq_mhz.is_finite()
    {
        return vec![(0.0, 1.0)];
    }
    let last = count - 1;
    let a_elevation_m = profile[0] + clearance.a_height_agl_m;
    let b_elevation_m = profile[last] + clearance.b_height_agl_m;
    let wavelength_m = 299.792_458 / clearance.freq_mhz.max(0.001);

    let mut wanted = vec![false; count];
    for (index, &ground_m) in profile.iter().enumerate() {
        // The terminals always count. The ground under an antenna sets its own
        // immersion in clutter, and a mast high enough to clear the test still
        // has to stand on something.
        if index == 0 || index == last {
            wanted[index] = true;
            continue;
        }
        let along = index as f64 / last as f64;
        let near_m = along * clearance.distance_m;
        let far_m = clearance.distance_m - near_m;
        let ray_m = a_elevation_m + (b_elevation_m - a_elevation_m) * along;
        // Curvature lifts the ground relative to a straight ray. Charging the
        // bulge against the clearance keeps a long path from looking higher
        // over its midpoint than it really is.
        let bulge_m = near_m * far_m / (2.0 * EFFECTIVE_EARTH_RADIUS_M);
        // Clutter outside the first Fresnel zone does not obstruct, so the
        // zone's radius is part of the reach that has to be cleared.
        let fresnel_m = (wavelength_m * near_m * far_m / clearance.distance_m).sqrt();
        let reach_m = clutter_ceiling_m(clearance.classes.get(index).copied()) + fresnel_m;
        wanted[index] = ray_m - bulge_m - ground_m <= reach_m;
    }
    obstructable_spans_from(&wanted)
}

/// How high the surface under one profile point could plausibly stand.
///
/// Read through `effective_class` rather than the raw NLCD value so this agrees
/// with the clutter heights the model itself derives: if the rest of the
/// pipeline would treat a cell as dense development, so does this.
fn clutter_ceiling_m(class: Option<u8>) -> f64 {
    let dense = class.is_some_and(|value| {
        crate::engine::landcover::LandCoverConfig::effective_class(value)
            == crate::engine::landcover::LandCoverClass::DevelopedHighIntensity
    });
    if dense {
        MAX_DENSE_URBAN_SURFACE_CLUTTER_M
    } else {
        MAX_SURFACE_CLUTTER_M
    }
}

/// Merges marked samples into fractional spans, widening each by one sample at
/// both ends so a span never stops exactly where the ground starts to matter.
fn obstructable_spans_from(wanted: &[bool]) -> Vec<(f64, f64)> {
    let Some(last) = wanted.len().checked_sub(1).filter(|last| *last > 0) else {
        return vec![(0.0, 1.0)];
    };
    let step = 1.0 / last as f64;
    let mut spans: Vec<(f64, f64)> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (index, &marked) in wanted.iter().enumerate() {
        match (marked, run_start) {
            (true, None) => run_start = Some(index),
            (false, Some(start)) => {
                push_span(&mut spans, start, index - 1, step);
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        push_span(&mut spans, start, last, step);
    }
    spans
}

fn push_span(spans: &mut Vec<(f64, f64)>, start: usize, end: usize, step: f64) {
    let from = (start as f64 * step - step).max(0.0);
    let to = (end as f64 * step + step).min(1.0);
    // Widening can make two runs touch. One rectangle over the join is cheaper
    // to plan and to crop than two that overlap.
    match spans.last_mut() {
        Some(previous) if from <= previous.1 => previous.1 = previous.1.max(to),
        _ => spans.push((from, to)),
    }
}
