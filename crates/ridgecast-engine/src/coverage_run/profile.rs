use super::*;

/// One radial-sweep ray: `(ray index, elevations in m, land-cover classes, clutter heights in m,
/// terrain_missing)`. The vectors are cut short at the first missing terrain sample, and
/// `terrain_missing` records that the cut happened.
pub type CoverageRayProfile = (usize, Vec<f64>, Vec<u8>, Vec<f64>, bool);

/// Point `range_m` from `origin` along a math-convention angle (0 = east, counter-clockwise),
/// with longitude kept within 180 degrees of the origin's so antimeridian rays stay continuous.
pub(super) fn coverage_radial_point(
    origin: (f64, f64),
    angle_deg: f64,
    range_m: f64,
) -> (f64, f64) {
    let (lat, lon) = crate::engine::terrain::geodesic_destination(
        origin.0,
        origin.1,
        (90.0 - angle_deg).to_radians(),
        range_m,
    );
    (
        lat,
        origin.1 + (lon - origin.1 + 180.0).rem_euclid(360.0) - 180.0,
    )
}

/// Point `fraction` (0 to 1) of the way between two endpoints, interpolated linearly in
/// lat/lon along the shorter longitude difference so it works across the antimeridian.
pub(super) fn coverage_profile_point(endpoints: [(f64, f64); 2], fraction: f64) -> (f64, f64) {
    let [(lat1, lon1), (lat2, lon2)] = endpoints;
    let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
    (
        lat1 + (lat2 - lat1) * fraction,
        (lon1 + longitude_delta * fraction + 180.0).rem_euclid(360.0) - 180.0,
    )
}

/// Extra land-cover radius, in meters, to prefetch so ambient-noise histograms near the edge
/// of coverage have data. Zero for coverage referenced to rated sensitivity.
pub(super) fn coverage_land_cover_padding(
    noise: &AmbientNoiseConfig,
    use_effective_noise: bool,
) -> f64 {
    if use_effective_noise {
        // Histograms inspect a bounding rectangle around each receiver.
        // Its corners reach sqrt(2) times the configured circular radius.
        noise.context_radius_m.max(noise.local_radius_m) * std::f64::consts::SQRT_2
    } else {
        0.0
    }
}

/// Sentinel fade margin (`f32::MAX`) for a cell whose terrain was unavailable, not a real
/// signal level. Kept out of persistent coverage caches so missing terrain is retried later.
/// The name is retained for callers of the original offline-only API.
pub const COVERAGE_UNAVAILABLE_OFFLINE: f32 = f32::MAX;

#[cfg(test)]
pub(super) static TEST_RADIAL_GPU_DISPATCHES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

/// Elevation samples along a path. Previews may fetch missing terrain on the spot; full runs
/// read only what the preparation queue already cached, so calculation workers never block on
/// the network. Returns an empty `Vec` if the run was cancelled mid-way.
pub(super) fn sample_coverage_terrain(
    terrain: &TerrainManager,
    endpoints: [(f64, f64); 2],
    points: usize,
    generation: &CoverageGeneration<'_>,
    is_preview: bool,
) -> Vec<crate::engine::terrain::ElevationSample> {
    let [(lat1, lon1), (lat2, lon2)] = endpoints;
    if is_preview {
        return terrain.generate_profile_samples(
            lat1,
            lon1,
            lat2,
            lon2,
            points,
            Some(generation.current),
            generation.version,
        );
    }
    // All acquisitions belong to the preparation queue. Missing/failed data
    // remains unavailable; calculation workers never wait on a new download.
    let mut terrain = terrain.cached_worker_sampler();
    let mut samples = Vec::with_capacity(points);
    for index in 0..points {
        if index % 10 == 0 && !generation.is_current() {
            return Vec::new();
        }
        let fraction = index as f64 / points.saturating_sub(1).max(1) as f64;
        let (lat, lon) = coverage_profile_point(endpoints, fraction);
        samples.push(terrain.sample(lat, lon));
    }
    samples
}

/// Which radio and coordinate the receiver-side noise floor is evaluated at: the test node at
/// each cell for Tx coverage, the fixed node itself for Rx coverage.
pub(super) fn coverage_receiver_location<'a>(
    mode: CoverageMode,
    node: &'a ResolvedNodeProfile,
    test_node: &'a ResolvedNodeProfile,
    point: (f64, f64),
) -> crate::engine::ambient_noise::ReceiverNoiseLocation<'a> {
    match mode {
        CoverageMode::TxCoverage => crate::engine::ambient_noise::ReceiverNoiseLocation {
            radio: test_node,
            coordinate: point,
        },
        CoverageMode::RxCoverage => crate::engine::ambient_noise::ReceiverNoiseLocation {
            radio: node,
            coordinate: (node.lat, node.lon),
        },
        CoverageMode::TwoWayCoverage => unreachable!("two-way runner evaluates each direction"),
    }
}

/// Receiver reference level in dBm. Ordinary coverage uses rated sensitivity
/// unless atmospheric noise is enabled. Packet Delivery uses the modeled floor.
pub(super) fn coverage_receiver_reference<'a>(
    location: crate::engine::ambient_noise::ReceiverNoiseLocation<'a>,
    use_effective_noise: bool,
    evaluate: impl FnOnce(crate::engine::ambient_noise::ReceiverNoiseLocation<'a>) -> f64,
) -> f64 {
    if use_effective_noise {
        evaluate(location)
    } else {
        // This opt-in must not recalibrate existing coverage or trigger new I/O.
        location.radio.rx_sensitivity_dbm
    }
}

/// Elevations for a vertex-grid profile, or `None` if any sample is a fallback (terrain
/// missing), since a hole anywhere on the path makes the whole result untrustworthy.
pub fn coverage_profile_from_samples(
    samples: impl AsRef<[crate::engine::terrain::ElevationSample]>,
) -> Option<Vec<f64>> {
    let samples = samples.as_ref();
    if samples
        .iter()
        .any(|sample| sample.source == crate::engine::terrain::ElevationSource::Fallback)
    {
        None
    } else {
        Some(samples.iter().map(|sample| sample.elevation_m).collect())
    }
}

/// Elevations for a radial ray up to its first fallback sample, plus whether the ray was cut.
pub fn coverage_ray_from_samples(
    samples: impl AsRef<[crate::engine::terrain::ElevationSample]>,
) -> (Vec<f64>, bool) {
    // Later valid samples cannot repair a missing point along the path, but
    // the surveyed prefix still supports coverage closer to the transmitter.
    let samples = samples.as_ref();
    let valid_len = samples
        .iter()
        .position(|sample| sample.source == crate::engine::terrain::ElevationSource::Fallback)
        .unwrap_or(samples.len());
    let missing = valid_len < samples.len();
    (
        samples
            .iter()
            .take(valid_len)
            .map(|sample| sample.elevation_m)
            .collect(),
        missing,
    )
}
