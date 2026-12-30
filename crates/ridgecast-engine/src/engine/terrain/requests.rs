//! Geographic terrain requests. Physical footprints select native raster blocks;
//! profile sampling has no user-supplied width and includes bilinear support.

use super::{RasterBounds, TerrainReadError};
use std::collections::BTreeSet;

const EARTH_RADIUS_M: f64 = 6_371_000.;
const MAX_REQUEST_POINTS: usize = 1_000_000;
const MAX_BLOCKS: usize = 1_000_000;
const MAX_INTERSECTION_TESTS: usize = 16_000_000;
// Bound the deviation of a straight-lat/lon segment from its short-arc cover.
// The extra centimetre is conservative geographic selection, never a change
// to sampled elevations or the requested profile coordinates.
const CORRIDOR_ARC_ERROR_M: f64 = 0.01;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeoPoint {
    pub lat: f64,
    pub lon: f64,
}

/// Half-open raster coordinates; end values may equal the raster dimensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelWindow {
    pub x_start: usize,
    pub y_start: usize,
    pub x_end: usize,
    pub y_end: usize,
}

#[derive(Debug, Clone)]
pub enum TerrainFootprint {
    Circle {
        center: GeoPoint,
        radius_m: f64,
    },
    Corridor {
        path: Vec<GeoPoint>,
        half_width_m: f64,
    },
    Samples(Vec<GeoPoint>),
    Bounds(RasterBounds),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ProfileSampling {
    Count(usize),
    SpacingMeters(f64),
}

impl TerrainFootprint {
    pub fn block_indices(
        &self,
        bounds: RasterBounds,
        width: usize,
        height: usize,
        block_width: usize,
        block_height: usize,
    ) -> Result<Vec<usize>, TerrainReadError> {
        self.block_indices_with_cancel(bounds, width, height, block_width, block_height, &|| true)
    }

    /// Whether the point lies in the physical footprint (without interpolation
    /// padding). Prepared views use this to refuse unrelated queries.
    pub fn contains_point(&self, point: GeoPoint) -> bool {
        if self.validate().is_err() || validate_points(std::slice::from_ref(&point)).is_err() {
            return false;
        }
        match self {
            Self::Circle { center, radius_m } => {
                angular_distance(*center, point) * EARTH_RADIUS_M <= radius_m + 1e-6
            }
            Self::Corridor { path, half_width_m } => {
                if !self.bounds().iter().any(|b| point_in_bounds(point, *b)) {
                    return false;
                }
                if path.len() == 1 {
                    angular_distance(path[0], point) * EARTH_RADIUS_M <= half_width_m + 1e-6
                } else {
                    path.windows(2).any(|pair| {
                        if point_on_profile_segment(point, pair[0], pair[1]) {
                            return true;
                        }
                        let count = linear_arc_count(pair[0], pair[1]);
                        let pad = linear_arc_error(pair[0], pair[1], count);
                        (0..count).any(|i| {
                            point_arc_distance(
                                point,
                                profile_coordinate(pair[0], pair[1], i as f64 / count as f64),
                                profile_coordinate(pair[0], pair[1], (i + 1) as f64 / count as f64),
                            ) <= half_width_m + pad
                        })
                    })
                }
            }
            Self::Samples(points) => points.iter().any(|p| {
                (p.lat - point.lat).abs() <= 1e-12 && short_delta(p.lon - point.lon).abs() <= 1e-12
            }),
            Self::Bounds(bounds) => point_in_bounds(point, *bounds),
        }
    }

    pub fn validate(&self) -> Result<(), TerrainReadError> {
        match self {
            Self::Circle { center, radius_m } => {
                validate_points(std::slice::from_ref(center))?;
                validate_distance(*radius_m)
            }
            Self::Corridor { path, half_width_m } => {
                validate_points(path)?;
                validate_distance(*half_width_m)?;
                let mut arcs = 0usize;
                for pair in path.windows(2) {
                    arcs = arcs
                        .checked_add(linear_arc_count(pair[0], pair[1]))
                        .ok_or_else(|| limit("corridor complexity overflows"))?;
                    if arcs > MAX_REQUEST_POINTS {
                        return Err(limit("corridor exceeds one million bounded curve segments"));
                    }
                }
                Ok(())
            }
            Self::Samples(points) => validate_points(points),
            Self::Bounds(bounds) => {
                if ![bounds.west, bounds.east, bounds.south, bounds.north]
                    .iter()
                    .all(|edge| edge.is_finite())
                    || bounds.west < -180.0
                    || bounds.east > 180.0
                    || bounds.west > bounds.east
                    || bounds.south < -90.0
                    || bounds.north > 90.0
                    || bounds.south > bounds.north
                {
                    Err(invalid(
                        "bounds must be finite and ordered within [-90, 90] x [-180, 180]",
                    ))
                } else {
                    Ok(())
                }
            }
        }
    }

    /// Conservative geographic bounds, split at the antimeridian. Corridors
    /// follow the same straight-latitude/longitude segments as profiles. The
    /// longitude span takes the short crossing at the antimeridian.
    pub fn bounds(&self) -> Vec<RasterBounds> {
        if self.validate().is_err() {
            return Vec::new();
        }
        match self {
            Self::Circle { center, radius_m } => circle_bounds(*center, *radius_m),
            Self::Samples(points) => points
                .iter()
                .flat_map(|&point| circle_bounds(point, 0.))
                .collect(),
            Self::Corridor { path, half_width_m } => {
                if path.len() == 1 {
                    return circle_bounds(path[0], *half_width_m);
                }
                path.windows(2)
                    .flat_map(|pair| linear_corridor_bounds(pair[0], pair[1], *half_width_m))
                    .collect()
            }
            Self::Bounds(bounds) => vec![*bounds],
        }
    }

    /// Native block indices in row-major order. Circles use spherical distance
    /// to each block rectangle. Corridors use conservative enclosing caps for
    /// blocks: a little extra data can be selected, but an arc/block crossing is
    /// never omitted. Physical footprints include a one-pixel interpolation
    /// margin; discrete samples select precisely their four support pixels.
    pub fn block_indices_with_cancel(
        &self,
        bounds: RasterBounds,
        width: usize,
        height: usize,
        block_width: usize,
        block_height: usize,
        active: &dyn Fn() -> bool,
    ) -> Result<Vec<usize>, TerrainReadError> {
        if !active() {
            return Err(TerrainReadError::Canceled);
        }
        self.validate()?;
        validate_grid(bounds, width, height, block_width, block_height)?;
        let across = width.div_ceil(block_width);
        let down = height.div_ceil(block_height);
        let count = across
            .checked_mul(down)
            .ok_or_else(|| limit("block grid overflows"))?;
        if count > MAX_BLOCKS {
            return Err(limit("terrain request exceeds one million raster blocks"));
        }
        let mut result = BTreeSet::new();
        if let Self::Samples(points) = self {
            for (i, &p) in points.iter().enumerate() {
                if i % 256 == 0 && !active() {
                    return Err(TerrainReadError::Canceled);
                }
                let Some(lon) = equivalent_longitude(p.lon, bounds.west, bounds.east) else {
                    continue;
                };
                if p.lat < bounds.south || p.lat > bounds.north {
                    continue;
                }
                let x = (((lon - bounds.west) / (bounds.east - bounds.west)) * width as f64 - 0.5)
                    .clamp(0., (width - 1) as f64);
                let y = (((bounds.north - p.lat) / (bounds.north - bounds.south)) * height as f64
                    - 0.5)
                    .clamp(0., (height - 1) as f64);
                let x0 = (x.floor() as usize).min(width - 1);
                let y0 = (y.floor() as usize).min(height - 1);
                for (x, y) in [
                    (x0, y0),
                    ((x0 + 1).min(width - 1), y0),
                    (x0, (y0 + 1).min(height - 1)),
                    ((x0 + 1).min(width - 1), (y0 + 1).min(height - 1)),
                ] {
                    result.insert((y / block_height) * across + x / block_width);
                }
            }
            return Ok(result.into_iter().collect());
        }
        let dx = (bounds.east - bounds.west) / width as f64;
        let dy = (bounds.north - bounds.south) / height as f64;
        let arcs = if let Self::Corridor { path, .. } = self {
            approximate_linear_arcs(path)?
        } else {
            Vec::new()
        };
        let mut candidates = BTreeSet::new();
        let mut candidate_visits = 0usize;
        for request_bounds in self.bounds() {
            if !active() {
                return Err(TerrainReadError::Canceled);
            }
            // Clip expanded request bounds into this raster, considering wrapped
            // neighbors so interpolation crosses the +/-180-degree seam.
            for shift in [-360., 0., 360.] {
                let west = (request_bounds.west + shift - dx).max(bounds.west);
                let east = (request_bounds.east + shift + dx).min(bounds.east);
                let south = (request_bounds.south - dy).max(bounds.south);
                let north = (request_bounds.north + dy).min(bounds.north);
                if west > east || south > north {
                    continue;
                }
                let x0 =
                    (((west - bounds.west) / dx).floor() as usize).min(width - 1) / block_width;
                let x1 =
                    (((east - bounds.west) / dx).floor() as usize).min(width - 1) / block_width;
                let y0 =
                    (((bounds.north - north) / dy).floor() as usize).min(height - 1) / block_height;
                let y1 =
                    (((bounds.north - south) / dy).floor() as usize).min(height - 1) / block_height;
                for y in y0..=y1 {
                    if !active() {
                        return Err(TerrainReadError::Canceled);
                    }
                    for x in x0..=x1 {
                        candidate_visits += 1;
                        if candidate_visits > MAX_INTERSECTION_TESTS {
                            return Err(limit(
                                "terrain footprint enumeration is too large; prepare it in smaller batches",
                            ));
                        }
                        candidates.insert(y * across + x);
                    }
                }
            }
        }
        let segments = match self {
            Self::Corridor { .. } => arcs.len().max(1),
            _ => 1,
        };
        if candidates
            .len()
            .checked_mul(segments)
            .is_none_or(|n| n > MAX_INTERSECTION_TESTS)
        {
            return Err(limit(
                "terrain footprint is too complex; prepare it in smaller batches",
            ));
        }
        if matches!(self, Self::Bounds(_)) {
            return Ok(candidates.into_iter().collect());
        }
        for (i, index) in candidates.into_iter().enumerate() {
            if i % 256 == 0 && !active() {
                return Err(TerrainReadError::Canceled);
            }
            let x = index % across;
            let y = index / across;
            let block = RasterBounds {
                west: (bounds.west + (x * block_width) as f64 * dx - dx).max(-180.),
                east: (bounds.west
                    + (x * block_width).saturating_add(block_width).min(width) as f64 * dx
                    + dx)
                    .min(180.),
                north: (bounds.north - (y * block_height) as f64 * dy + dy).min(90.),
                south: (bounds.north
                    - (y * block_height).saturating_add(block_height).min(height) as f64 * dy
                    - dy)
                    .max(-90.),
            };
            let hit = match self {
                Self::Circle { center, radius_m } => {
                    point_rectangle_distance(*center, block) <= radius_m + 1e-6
                }
                Self::Corridor { path, half_width_m } => {
                    let center = GeoPoint {
                        lat: (block.south + block.north) * 0.5,
                        lon: (block.west + block.east) * 0.5,
                    };
                    let reach = rectangle_cap_radius(center, block) + half_width_m;
                    if path.len() == 1 {
                        angular_distance(center, path[0]) * EARTH_RADIUS_M <= reach + 1e-6
                    } else {
                        arcs.iter().any(|arc| {
                            point_arc_distance(center, arc.a, arc.b) <= reach + arc.error_m
                        })
                    }
                }
                Self::Samples(_) | Self::Bounds(_) => unreachable!(),
            };
            if hit {
                result.insert(index);
            }
        }
        Ok(result.into_iter().collect())
    }
}

/// Sample a polyline including its endpoints. Latitude/longitude interpolate
/// linearly as existing link profiles do; wrapped links use the short longitude
/// crossing. Distances integrate that actual path on a sphere, including the
/// longer parallels followed by east/west profiles at high latitudes.
///
/// `Count` returns exactly that many samples (one means the first point), and
/// preserves coordinate arithmetic for legacy two-point links. `SpacingMeters`
/// bounds physical separation along each segment and retains polyline vertices;
/// it may return more points than a minimum-distance resampling would require.
pub(crate) fn sample_path_with_cancel(
    path: &[GeoPoint],
    sampling: ProfileSampling,
    active: &dyn Fn() -> bool,
) -> Result<Vec<(GeoPoint, f64)>, TerrainReadError> {
    if !active() {
        return Err(TerrainReadError::Canceled);
    }
    validate_points(path)?;
    let mut cumulative = Vec::new();
    cumulative
        .try_reserve_exact(path.len())
        .map_err(|e| limit(&e.to_string()))?;
    cumulative.push(0.);
    for (i, pair) in path.windows(2).enumerate() {
        if i % 64 == 0 && !active() {
            return Err(TerrainReadError::Canceled);
        }
        cumulative.push(
            cumulative.last().copied().unwrap_or(0.) + profile_segment_length(pair[0], pair[1], 1.),
        );
    }
    let total = *cumulative.last().unwrap_or(&0.);
    if let ProfileSampling::SpacingMeters(spacing) = sampling {
        if !spacing.is_finite() || spacing <= 0. {
            return Err(invalid("profile spacing must be finite and positive"));
        }
        let intervals: Vec<usize> = path
            .windows(2)
            .enumerate()
            .map(|(i, pair)| {
                if i % 64 == 0 && !active() {
                    return Err(TerrainReadError::Canceled);
                }
                let speed = profile_max_speed(pair[0], pair[1]);
                let required = (speed / spacing).ceil();
                if required >= MAX_REQUEST_POINTS as f64 {
                    return Err(limit("profile exceeds one million samples"));
                }
                Ok(required as usize)
            })
            .collect::<Result<_, _>>()?;
        let count = intervals
            .iter()
            .try_fold(1usize, |sum, &n| sum.checked_add(n))
            .ok_or_else(|| limit("profile sample count overflows"))?;
        if count > MAX_REQUEST_POINTS {
            return Err(limit("profile exceeds one million samples"));
        }
        let mut samples = Vec::new();
        samples
            .try_reserve_exact(count)
            .map_err(|e| limit(&e.to_string()))?;
        samples.push((path[0], 0.));
        for (segment, &count) in intervals.iter().enumerate() {
            for i in 1..=count {
                if i % 64 == 0 && !active() {
                    return Err(TerrainReadError::Canceled);
                }
                let t = i as f64 / count as f64;
                let point = if i == count {
                    path[segment + 1]
                } else {
                    profile_coordinate(path[segment], path[segment + 1], t)
                };
                let distance = if i == count {
                    cumulative[segment + 1]
                } else {
                    cumulative[segment]
                        + profile_segment_length(path[segment], path[segment + 1], t)
                };
                samples.push((point, distance));
            }
        }
        return Ok(samples);
    }
    let count = match sampling {
        ProfileSampling::Count(n) => n,
        ProfileSampling::SpacingMeters(_) => unreachable!(),
    };
    if count == 0 {
        return Err(invalid("profile sample count must be positive"));
    }
    if count > MAX_REQUEST_POINTS {
        return Err(limit("profile exceeds one million samples"));
    }
    let mut samples = Vec::new();
    samples
        .try_reserve_exact(count)
        .map_err(|e| limit(&e.to_string()))?;
    let mut segment = 0;
    for i in 0..count {
        if i % 64 == 0 && !active() {
            return Err(TerrainReadError::Canceled);
        }
        let distance = if count == 1 {
            0.
        } else {
            total * i as f64 / (count - 1) as f64
        };
        if total == 0. || count == 1 {
            samples.push((path[0], 0.));
            continue;
        }
        if path.len() == 2 {
            let t = i as f64 / (count - 1) as f64;
            samples.push((
                profile_coordinate(path[0], path[1], t),
                profile_segment_length(path[0], path[1], t),
            ));
            continue;
        }
        if i + 1 == count {
            samples.push((*path.last().unwrap(), total));
            continue;
        }
        while segment + 1 < cumulative.len() - 1 && cumulative[segment + 1] <= distance {
            segment += 1;
        }
        let length = cumulative[segment + 1] - cumulative[segment];
        let a = path[segment];
        let b = path[segment + 1];
        let t = profile_fraction_at_length(a, b, distance - cumulative[segment], length);
        samples.push((profile_coordinate(a, b, t), distance));
    }
    Ok(samples)
}

#[cfg(test)]
fn sample_path(
    path: &[GeoPoint],
    sampling: ProfileSampling,
) -> Result<Vec<(GeoPoint, f64)>, TerrainReadError> {
    sample_path_with_cancel(path, sampling, &|| true)
}

pub(crate) fn profile_coordinate(a: GeoPoint, b: GeoPoint, t: f64) -> GeoPoint {
    let delta = b.lon - a.lon;
    GeoPoint {
        lat: a.lat + (b.lat - a.lat) * t,
        lon: if delta.abs() <= 180. {
            a.lon + delta * t
        } else {
            wrap_lon(a.lon + short_delta(delta) * t)
        },
    }
}

fn profile_longitude_delta(a: GeoPoint, b: GeoPoint) -> f64 {
    let delta = b.lon - a.lon;
    if delta.abs() <= 180. {
        delta
    } else {
        short_delta(delta)
    }
}

fn point_in_bounds(point: GeoPoint, bounds: RasterBounds) -> bool {
    point.lat >= bounds.south
        && point.lat <= bounds.north
        && equivalent_longitude(point.lon, bounds.west, bounds.east).is_some()
}

fn point_on_profile_segment(point: GeoPoint, a: GeoPoint, b: GeoPoint) -> bool {
    let dlat = b.lat - a.lat;
    let dlon = profile_longitude_delta(a, b);
    let t = if dlat.abs() >= dlon.abs() && dlat != 0. {
        (point.lat - a.lat) / dlat
    } else if dlon != 0. {
        short_delta(point.lon - a.lon) / dlon
    } else {
        return angular_distance(point, a) * EARTH_RADIUS_M <= 1e-6;
    };
    (0.0..=1.0).contains(&t)
        && angular_distance(point, profile_coordinate(a, b, t)) * EARTH_RADIUS_M <= 1e-6
}

fn linear_arc_count(a: GeoPoint, b: GeoPoint) -> usize {
    let variation = ((b.lat - a.lat).abs() + profile_longitude_delta(a, b).abs()).to_radians();
    (variation / (4. * CORRIDOR_ARC_ERROR_M / EARTH_RADIUS_M).sqrt())
        .ceil()
        .max(1.) as usize
}

fn linear_arc_error(a: GeoPoint, b: GeoPoint, count: usize) -> f64 {
    let variation =
        ((b.lat - a.lat).abs() + profile_longitude_delta(a, b).abs()).to_radians() / count as f64;
    // For the unit-sphere curve r(t), ||r''|| <= (|dphi|+|dlambda|)^2.
    // Curve-to-chord and short-arc-to-chord deviations are each <= variation²/8.
    // Their sum is converted from chord distance to angular distance here.
    2. * (variation * variation / 8.).min(1.).asin() * EARTH_RADIUS_M + 1e-6
}

struct ApproximateArc {
    a: GeoPoint,
    b: GeoPoint,
    error_m: f64,
}

fn approximate_linear_arcs(path: &[GeoPoint]) -> Result<Vec<ApproximateArc>, TerrainReadError> {
    let count = path
        .windows(2)
        .try_fold(0usize, |n, pair| {
            n.checked_add(linear_arc_count(pair[0], pair[1]))
        })
        .ok_or_else(|| limit("corridor complexity overflows"))?;
    if count > MAX_REQUEST_POINTS {
        return Err(limit("corridor exceeds one million bounded curve segments"));
    }
    let mut arcs = Vec::new();
    arcs.try_reserve_exact(count)
        .map_err(|e| limit(&e.to_string()))?;
    for pair in path.windows(2) {
        let n = linear_arc_count(pair[0], pair[1]);
        let error_m = linear_arc_error(pair[0], pair[1], n);
        for i in 0..n {
            arcs.push(ApproximateArc {
                a: profile_coordinate(pair[0], pair[1], i as f64 / n as f64),
                b: profile_coordinate(pair[0], pair[1], (i + 1) as f64 / n as f64),
                error_m,
            });
        }
    }
    Ok(arcs)
}

fn linear_corridor_bounds(a: GeoPoint, b: GeoPoint, half_width_m: f64) -> Vec<RasterBounds> {
    let angle = (half_width_m / EARTH_RADIUS_M).min(std::f64::consts::PI);
    let south = (a.lat.min(b.lat) - angle.to_degrees()).max(-90.);
    let north = (a.lat.max(b.lat) + angle.to_degrees()).min(90.);
    if south <= -90. || north >= 90. {
        return vec![RasterBounds {
            west: -180.,
            south,
            east: 180.,
            north,
        }];
    }
    let latitude = a.lat.abs().max(b.lat.abs());
    let margin = (angle.sin() / latitude.to_radians().cos())
        .clamp(-1., 1.)
        .asin()
        .abs()
        .to_degrees();
    let end = a.lon + profile_longitude_delta(a, b);
    let west = a.lon.min(end) - margin;
    let east = a.lon.max(end) + margin;
    let span = east - west;
    if span >= 360. {
        return vec![RasterBounds {
            west: -180.,
            south,
            east: 180.,
            north,
        }];
    }
    let west = short_delta(west);
    let east = west + span;
    if east > 180. {
        vec![
            RasterBounds {
                west,
                south,
                east: 180.,
                north,
            },
            RasterBounds {
                west: -180.,
                south,
                east: east - 360.,
                north,
            },
        ]
    } else {
        vec![RasterBounds {
            west,
            south,
            east,
            north,
        }]
    }
}

fn profile_speed(a: GeoPoint, b: GeoPoint, t: f64) -> f64 {
    let latitude = (a.lat + (b.lat - a.lat) * t).to_radians();
    let dphi = (b.lat - a.lat).to_radians();
    let dlon = short_delta(b.lon - a.lon).to_radians();
    EARTH_RADIUS_M * dphi.hypot(dlon * latitude.cos())
}

fn profile_max_speed(a: GeoPoint, b: GeoPoint) -> f64 {
    let nearest_equator = if a.lat * b.lat <= 0. {
        0.
    } else {
        a.lat.abs().min(b.lat.abs())
    };
    EARTH_RADIUS_M
        * (b.lat - a.lat)
            .to_radians()
            .hypot(short_delta(b.lon - a.lon).to_radians() * nearest_equator.to_radians().cos())
}

fn profile_segment_length(a: GeoPoint, b: GeoPoint, t: f64) -> f64 {
    if a.lat == b.lat || a.lon == b.lon {
        return profile_speed(a, b, 0.) * t;
    }
    fn simpson(speed: &impl Fn(f64) -> f64, lo: f64, hi: f64) -> f64 {
        (hi - lo) * (speed(lo) + 4. * speed((lo + hi) * 0.5) + speed(hi)) / 6.
    }
    fn integrate(
        speed: &impl Fn(f64) -> f64,
        lo: f64,
        hi: f64,
        whole: f64,
        tolerance: f64,
        depth: u8,
    ) -> f64 {
        let mid = (lo + hi) * 0.5;
        let left = simpson(speed, lo, mid);
        let right = simpson(speed, mid, hi);
        let delta = left + right - whole;
        if depth == 0 || delta.abs() <= 15. * tolerance {
            left + right + delta / 15.
        } else {
            integrate(speed, lo, mid, left, tolerance * 0.5, depth - 1)
                + integrate(speed, mid, hi, right, tolerance * 0.5, depth - 1)
        }
    }
    let speed = |fraction| profile_speed(a, b, fraction);
    integrate(&speed, 0., t, simpson(&speed, 0., t), 1e-5, 12)
}

fn profile_fraction_at_length(a: GeoPoint, b: GeoPoint, target: f64, total: f64) -> f64 {
    if total <= 0. {
        return 0.;
    }
    let mut low = 0.;
    let mut high = 1.;
    let mut t = (target / total).clamp(0., 1.);
    for _ in 0..40 {
        let residual = profile_segment_length(a, b, t) - target;
        if residual.abs() < 1e-5 {
            break;
        }
        if residual > 0. {
            high = t;
        } else {
            low = t;
        }
        let next = t - residual / profile_speed(a, b, t);
        t = if next > low && next < high {
            next
        } else {
            (low + high) * 0.5
        };
    }
    t
}

fn invalid(message: &str) -> TerrainReadError {
    TerrainReadError::InvalidRequest(message.to_string())
}
fn limit(message: &str) -> TerrainReadError {
    TerrainReadError::LimitExceeded(message.to_string())
}
fn validate_distance(value: f64) -> Result<(), TerrainReadError> {
    if !value.is_finite() || value < 0. {
        Err(invalid(
            "radius and half-width must be finite and nonnegative",
        ))
    } else {
        Ok(())
    }
}
fn validate_points(points: &[GeoPoint]) -> Result<(), TerrainReadError> {
    if points.is_empty() {
        return Err(invalid("terrain request must contain at least one point"));
    }
    if points.len() > MAX_REQUEST_POINTS {
        return Err(limit("terrain request exceeds one million points"));
    }
    if points.iter().any(|p| {
        !p.lat.is_finite() || !p.lon.is_finite() || p.lat.abs() > 90. || p.lon.abs() > 180.
    }) {
        return Err(invalid(
            "terrain coordinates must be finite WGS84 latitude/longitude",
        ));
    }
    Ok(())
}
fn validate_grid(
    b: RasterBounds,
    w: usize,
    h: usize,
    bw: usize,
    bh: usize,
) -> Result<(), TerrainReadError> {
    if [b.west, b.east, b.south, b.north]
        .iter()
        .any(|v| !v.is_finite())
        || b.west < -180.
        || b.east > 180.
        || b.south < -90.
        || b.north > 90.
        || b.west >= b.east
        || b.south >= b.north
        || w == 0
        || h == 0
        || bw == 0
        || bh == 0
        || w.checked_mul(h).is_none()
    {
        return Err(invalid(
            "invalid raster extent, dimensions or block dimensions",
        ));
    }
    Ok(())
}
fn short_delta(degrees: f64) -> f64 {
    (degrees + 180.).rem_euclid(360.) - 180.
}
fn wrap_lon(lon: f64) -> f64 {
    let wrapped = short_delta(lon);
    if wrapped == -180. && lon > 0. {
        180.
    } else {
        wrapped
    }
}
fn equivalent_longitude(lon: f64, west: f64, east: f64) -> Option<f64> {
    [lon, lon - 360., lon + 360.]
        .into_iter()
        .find(|v| *v >= west && *v <= east)
}
fn angular_distance(a: GeoPoint, b: GeoPoint) -> f64 {
    let phi_a = a.lat.to_radians();
    let phi_b = b.lat.to_radians();
    let h = ((phi_b - phi_a) * 0.5).sin().powi(2)
        + phi_a.cos()
            * phi_b.cos()
            * (short_delta(b.lon - a.lon).to_radians() * 0.5)
                .sin()
                .powi(2);
    2. * h.clamp(0., 1.).sqrt().asin()
}
fn circle_bounds(center: GeoPoint, radius: f64) -> Vec<RasterBounds> {
    let angle = (radius / EARTH_RADIUS_M).min(std::f64::consts::PI);
    let south = (center.lat - angle.to_degrees()).max(-90.);
    let north = (center.lat + angle.to_degrees()).min(90.);
    if south <= -90. || north >= 90. {
        return vec![RasterBounds {
            west: -180.,
            south,
            east: 180.,
            north,
        }];
    }
    let delta = (angle.sin() / center.lat.to_radians().cos())
        .clamp(-1., 1.)
        .asin()
        .abs()
        .to_degrees();
    let west = center.lon - delta;
    let east = center.lon + delta;
    if west < -180. {
        vec![
            RasterBounds {
                west: west + 360.,
                south,
                east: 180.,
                north,
            },
            RasterBounds {
                west: -180.,
                south,
                east,
                north,
            },
        ]
    } else if east > 180. {
        vec![
            RasterBounds {
                west,
                south,
                east: 180.,
                north,
            },
            RasterBounds {
                west: -180.,
                south,
                east: east - 360.,
                north,
            },
        ]
    } else {
        vec![RasterBounds {
            west,
            south,
            east,
            north,
        }]
    }
}
fn point_rectangle_distance(p: GeoPoint, b: RasterBounds) -> f64 {
    if p.lat >= b.south && p.lat <= b.north && equivalent_longitude(p.lon, b.west, b.east).is_some()
    {
        return 0.;
    }
    let dl = [p.lon - 360., p.lon, p.lon + 360.]
        .into_iter()
        .map(|lon| (lon - lon.clamp(b.west, b.east)).abs())
        .fold(f64::INFINITY, f64::min)
        .to_radians();
    let a = p.lat.to_radians().sin();
    let c = p.lat.to_radians().cos() * dl.cos();
    let south = b.south.to_radians();
    let north = b.north.to_radians();
    let eval = |phi: f64| a * phi.sin() + c * phi.cos();
    let mut maximum = eval(south).max(eval(north));
    let phi = a.atan2(c);
    if phi >= south && phi <= north {
        maximum = maximum.max(eval(phi));
    }
    maximum.clamp(-1., 1.).acos() * EARTH_RADIUS_M
}
fn rectangle_cap_radius(center: GeoPoint, b: RasterBounds) -> f64 {
    let a = center.lat.to_radians().sin();
    let c = center.lat.to_radians().cos() * ((b.east - b.west) * 0.5).to_radians().cos();
    let south = b.south.to_radians();
    let north = b.north.to_radians();
    let eval = |phi: f64| a * phi.sin() + c * phi.cos();
    let mut minimum = eval(south).min(eval(north));
    for k in -2..=2 {
        let phi = a.atan2(c) + f64::from(k) * std::f64::consts::PI;
        if phi >= south && phi <= north {
            minimum = minimum.min(eval(phi));
        }
    }
    minimum.clamp(-1., 1.).acos() * EARTH_RADIUS_M
}
type Vector = [f64; 3];
fn unit(p: GeoPoint) -> Vector {
    let phi = p.lat.to_radians();
    let lam = p.lon.to_radians();
    [phi.cos() * lam.cos(), phi.cos() * lam.sin(), phi.sin()]
}
fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}
fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}
fn normalize(v: Vector) -> Option<Vector> {
    let n = dot(v, v).sqrt();
    (n > 1e-14).then(|| [v[0] / n, v[1] / n, v[2] / n])
}
fn vector_angle(a: Vector, b: Vector) -> f64 {
    let c = cross(a, b);
    dot(c, c).sqrt().atan2(dot(a, b))
}
fn point_arc_distance(point: GeoPoint, a: GeoPoint, b: GeoPoint) -> f64 {
    let p = unit(point);
    let a = unit(a);
    let b = unit(b);
    let mut distance = vector_angle(p, a).min(vector_angle(p, b));
    if let Some(normal) = normalize(cross(a, b)) {
        let projection = dot(p, normal);
        if let Some(closest) = normalize([
            p[0] - projection * normal[0],
            p[1] - projection * normal[1],
            p[2] - projection * normal[2],
        ]) && vector_angle(a, closest) + vector_angle(closest, b) <= vector_angle(a, b) + 1e-10
        {
            distance = distance.min(vector_angle(p, closest));
        }
    }
    distance * EARTH_RADIUS_M
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(lat: f64, lon: f64) -> GeoPoint {
        GeoPoint { lat, lon }
    }

    fn region(west: f64, south: f64, east: f64, north: f64) -> RasterBounds {
        RasterBounds {
            west,
            south,
            east,
            north,
        }
    }

    #[test]
    fn a_point_on_four_block_boundary_selects_all_interpolation_neighbors() {
        let blocks = TerrainFootprint::Samples(vec![point(4., 4.)])
            .block_indices(region(0., 0., 8., 8.), 8, 8, 4, 4)
            .unwrap();
        assert_eq!(blocks, vec![0, 1, 2, 3]);
    }

    #[test]
    fn circle_excludes_bounding_box_corners_but_includes_crossed_edges() {
        let blocks = TerrainFootprint::Circle {
            center: point(0., 0.),
            radius_m: 111_195.,
        }
        .block_indices(region(-2., -2., 2., 2.), 4000, 4000, 500, 500)
        .unwrap();
        // Cell 18 spans [-1,-0.5] longitude and [0.5,1] latitude: its
        // north-west corner is outside, but its south-east corner is inside.
        assert!(blocks.contains(&18));
        assert!(
            !blocks.contains(&9),
            "[-1.5,-1] x [1,1.5] is wholly outside"
        );
        assert!(!blocks.contains(&0));
        assert!(!blocks.contains(&63));
    }

    #[test]
    fn circle_tangent_to_block_edge_includes_the_block() {
        let blocks = TerrainFootprint::Circle {
            center: point(0., 0.),
            radius_m: 111_195.,
        }
        .block_indices(region(-2., -2., 2., 2.), 4000, 4000, 500, 500)
        .unwrap();
        assert!(
            blocks.contains(&30),
            "east block [1,1.5] touches the 1-degree circle"
        );
    }

    #[test]
    fn dateline_circle_has_two_bounds_and_selects_both_sides() {
        let circle = TerrainFootprint::Circle {
            center: point(0., 179.9),
            radius_m: 30_000.,
        };
        let bounds = circle.bounds();
        assert_eq!(bounds.len(), 2);
        assert!(bounds.iter().any(|b| b.west == -180.));
        assert!(bounds.iter().any(|b| b.east == 180.));
        assert!(
            !circle
                .block_indices(region(-180., -1., -179., 1.), 100, 200, 20, 20)
                .unwrap()
                .is_empty()
        );
        assert!(
            !circle
                .block_indices(region(179., -1., 180., 1.), 100, 200, 20, 20)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn circle_reaching_pole_has_all_longitudes() {
        let bounds = TerrainFootprint::Circle {
            center: point(89.9, 20.),
            radius_m: 30_000.,
        }
        .bounds();
        assert_eq!(bounds.len(), 1);
        assert_eq!(
            (bounds[0].west, bounds[0].east, bounds[0].north),
            (-180., 180., 90.)
        );
    }

    #[test]
    fn diagonal_corridor_omits_distant_corners_and_includes_end_caps() {
        let corridor = TerrainFootprint::Corridor {
            path: vec![point(-1., -1.), point(1., 1.)],
            half_width_m: 100.,
        };
        let blocks = corridor
            .block_indices(region(-2., -2., 2., 2.), 4000, 4000, 500, 500)
            .unwrap();
        assert!(!blocks.contains(&0));
        assert!(!blocks.contains(&63));
        assert!(blocks.contains(&21), "north-east endpoint block");
        assert!(blocks.contains(&42), "south-west endpoint block");
        assert!(
            blocks.contains(&27) && blocks.contains(&36),
            "middle diagonal crossing"
        );
    }

    #[test]
    fn dateline_corridor_uses_short_segment_and_avoids_greenwich() {
        let corridor = TerrainFootprint::Corridor {
            path: vec![point(0., 179.), point(0., -179.)],
            half_width_m: 100.,
        };
        assert!(
            corridor
                .block_indices(region(-1., -1., 1., 1.), 100, 100, 10, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            !corridor
                .block_indices(region(179., -1., 180., 1.), 100, 100, 10, 10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn profile_sampling_preserves_endpoints_and_short_dateline_interpolation() {
        let samples = sample_path(
            &[point(10., 179.), point(12., -179.)],
            ProfileSampling::Count(3),
        )
        .unwrap();
        assert_eq!(samples.len(), 3);
        assert_eq!(samples[0], (point(10., 179.), 0.));
        assert_eq!(samples[1].0.lat, 11.);
        assert_eq!(samples[1].0.lon.abs(), 180.);
        assert_eq!(samples[2].0, point(12., -179.));
        assert!(samples[2].1 > 300_000. && samples[2].1 < 320_000.);
    }

    #[test]
    fn spacing_is_a_maximum_and_polyline_distance_is_cumulative() {
        let samples = sample_path(
            &[point(0., 0.), point(0., 0.01), point(0.01, 0.01)],
            ProfileSampling::SpacingMeters(500.),
        )
        .unwrap();
        assert_eq!(samples.len(), 7);
        assert_eq!(samples[0].0, point(0., 0.));
        assert_eq!(samples.last().unwrap().0, point(0.01, 0.01));
        assert!(samples.windows(2).all(|s| s[1].1 - s[0].1 <= 500.));
        assert!((samples.last().unwrap().1 - 2223.8985).abs() < 0.01);
    }

    #[test]
    fn stationary_path_is_finite_and_spacing_returns_one_sample() {
        let p = point(47., -122.);
        assert_eq!(
            sample_path(&[p, p], ProfileSampling::SpacingMeters(10.)).unwrap(),
            vec![(p, 0.)]
        );
        assert_eq!(
            sample_path(&[p], ProfileSampling::Count(3)).unwrap(),
            vec![(p, 0.); 3]
        );
    }

    #[test]
    fn invalid_inputs_and_excessive_requests_are_errors() {
        for request in [
            TerrainFootprint::Circle {
                center: point(f64::NAN, 0.),
                radius_m: 1.,
            },
            TerrainFootprint::Circle {
                center: point(0., 0.),
                radius_m: -1.,
            },
            TerrainFootprint::Corridor {
                path: vec![],
                half_width_m: 1.,
            },
            TerrainFootprint::Corridor {
                path: vec![point(0., 0.)],
                half_width_m: f64::INFINITY,
            },
        ] {
            assert!(request.validate().is_err());
        }
        assert!(sample_path(&[], ProfileSampling::Count(2)).is_err());
        assert!(sample_path(&[point(0., 0.)], ProfileSampling::Count(0)).is_err());
        assert!(
            sample_path(
                &[point(0., 0.), point(1., 1.)],
                ProfileSampling::SpacingMeters(0.)
            )
            .is_err()
        );
        assert!(
            sample_path(
                &[point(0., 0.), point(1., 1.)],
                ProfileSampling::Count(1_000_001)
            )
            .is_err()
        );
        assert!(
            TerrainFootprint::Samples(vec![point(0., 0.)])
                .block_indices(region(-1., -1., 1., 1.), 1, 1, 0, 1)
                .is_err()
        );
    }

    #[test]
    fn prepared_footprint_contains_points_without_crossing_its_boundary() {
        let circle = TerrainFootprint::Circle {
            center: point(0., 0.),
            radius_m: 1000.,
        };
        assert!(circle.contains_point(point(0., 0.005)));
        assert!(!circle.contains_point(point(0., 0.02)));
        let corridor = TerrainFootprint::Corridor {
            path: vec![point(0., 179.), point(0., -179.)],
            half_width_m: 1000.,
        };
        assert!(corridor.contains_point(point(0., 180.)));
        assert!(!corridor.contains_point(point(0.02, 180.)));
        assert!(!corridor.contains_point(point(0., 0.)));
        assert!(TerrainFootprint::Samples(vec![point(1., 180.)]).contains_point(point(1., -180.)));
        assert!(
            !TerrainFootprint::Samples(vec![point(1., 180.)]).contains_point(point(1.001, -180.))
        );
        assert!(!circle.contains_point(point(f64::NAN, 0.)));
    }

    #[test]
    fn block_selection_observes_cancellation_during_enumeration() {
        let footprint = TerrainFootprint::Circle {
            center: point(0., 0.),
            radius_m: 1_000_000.,
        };
        let calls = std::cell::Cell::new(0);
        let active = || {
            let count = calls.get() + 1;
            calls.set(count);
            count < 3
        };
        assert!(matches!(
            footprint.block_indices_with_cancel(
                region(-5., -5., 5., 5.),
                1000,
                1000,
                1,
                1,
                &active
            ),
            Err(TerrainReadError::Canceled)
        ));
        assert!(calls.get() >= 3);
    }

    #[test]
    fn high_latitude_corridor_follows_the_same_latitude_longitude_path_as_profiles() {
        let corridor = TerrainFootprint::Corridor {
            path: vec![point(80., -60.), point(80., 60.)],
            half_width_m: 0.,
        };
        assert!(corridor.contains_point(point(80., 0.)));
        assert!(!corridor.contains_point(point(84.9616312267, 0.)));
        assert!(
            corridor
                .block_indices(region(-1., 84.5, 1., 85.5), 100, 100, 10, 10)
                .unwrap()
                .is_empty()
        );
        assert!(
            !corridor
                .block_indices(region(-1., 79.5, 1., 80.5), 100, 100, 10, 10)
                .unwrap()
                .is_empty()
        );
        for (point, _) in sample_path(
            &[point(80., -60.), point(80., 60.)],
            ProfileSampling::Count(17),
        )
        .unwrap()
        {
            assert!(corridor.contains_point(point));
        }
    }

    #[test]
    fn spacing_and_distance_follow_actual_high_latitude_profile_path() {
        let samples = sample_path(
            &[point(80., -60.), point(80., 60.)],
            ProfileSampling::SpacingMeters(100_000.),
        )
        .unwrap();
        // At a constant latitude the preserved profile follows the parallel,
        // whose length is R*cos(80 degrees)*(120 degrees in radians).
        assert!((samples.last().unwrap().1 - 2_317_055.565315).abs() < 0.001);
        assert!(
            samples
                .windows(2)
                .all(|pair| pair[1].1 - pair[0].1 <= 100_000.000_001)
        );
        assert!(samples.iter().all(|sample| sample.0.lat == 80.));
    }

    #[test]
    fn count_preserves_legacy_two_point_coordinate_bits() {
        let samples = sample_path(
            &[
                point(47.123456789, 122.987654321),
                point(47.987654321, 123.123456789),
            ],
            ProfileSampling::Count(37),
        )
        .unwrap();
        // These are independently evaluated old sampler coordinates at t=17/36.
        assert_eq!(samples[17].0.lat.to_bits(), 0x4047c409d5271f90);
        assert_eq!(samples[17].0.lon.to_bits(), 0x405ec3506ac09422);
    }

    #[test]
    fn profile_planning_observes_cancellation_before_emitting_all_samples() {
        let calls = std::cell::Cell::new(0);
        let active = || {
            let count = calls.get() + 1;
            calls.set(count);
            count < 3
        };
        assert!(matches!(
            sample_path_with_cancel(
                &[point(0., 0.), point(1., 1.)],
                ProfileSampling::Count(10000),
                &active
            ),
            Err(TerrainReadError::Canceled)
        ));
        assert!(calls.get() >= 3);
    }

    #[test]
    fn bounds_footprint_validates_contains_points_and_selects_interpolated_blocks() {
        let valid = TerrainFootprint::Bounds(region(1.0, 2.0, 3.0, 4.0));
        assert!(valid.validate().is_ok());
        assert!(valid.contains_point(point(3.0, 2.0)));
        assert!(valid.contains_point(point(2.0, 1.0)));
        assert!(!valid.contains_point(point(4.1, 2.0)));
        assert_eq!(valid.bounds().len(), 1);

        for invalid_bounds in [
            region(2.0, 0.0, 1.0, 1.0),
            region(0.0, 2.0, 1.0, 1.0),
            region(-181.0, 0.0, 0.0, 1.0),
            region(0.0, 0.0, 1.0, 91.0),
            region(f64::NAN, 0.0, 1.0, 1.0),
        ] {
            assert!(TerrainFootprint::Bounds(invalid_bounds).validate().is_err());
        }

        // Raster 0..8 x 0..8, 8x8 pixels (1 deg/px), 4x4 blocks => 2x2 blocks (0,1,2,3).
        // Rectangle (3.5..4.5, 3.5..4.5) expanded by 1 pixel touches pixels across the center seam,
        // so all 4 blocks must be selected; (0.5..1.5, 6.5..7.5) sits strictly in block 0.
        let center_blocks = TerrainFootprint::Bounds(region(3.5, 3.5, 4.5, 4.5))
            .block_indices(region(0.0, 0.0, 8.0, 8.0), 8, 8, 4, 4)
            .unwrap();
        assert_eq!(center_blocks, vec![0, 1, 2, 3]);

        let corner_blocks = TerrainFootprint::Bounds(region(0.5, 6.5, 1.5, 7.5))
            .block_indices(region(0.0, 0.0, 8.0, 8.0), 8, 8, 4, 4)
            .unwrap();
        assert_eq!(corner_blocks, vec![0]);
    }
}
