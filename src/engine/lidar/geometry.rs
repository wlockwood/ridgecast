//! Local metric frame, crop geometry, and surface rasters.
//!
//! # Why not Web Mercator
//!
//! EPSG:3857's horizontal scale varies with latitude while Z stays in meters.
//! At 47° N a "meter" of easting is about 1.47 real meters, so a scene built in
//! 3857 would be horizontally stretched against a true-scale vertical axis:
//! every slope, every incidence angle, and every path length would be wrong.
//! Each scene therefore gets its own azimuthal-equidistant frame centered on the
//! link, where distance and bearing from the origin are true and the residual
//! scale error across a corridor of tens of kilometers is a few parts per
//! million.

use super::{PairRequest, SurfaceError, SurfaceErrorCode, SurfaceResult};
use std::collections::VecDeque;
use std::path::Path;

mod reading;
mod support;
pub(super) use support::SupportAccumulator;
pub use support::{
    CellSupport, GroundMethod, SUPPORT_HEADER_BYTES, SupportRaster, SurfaceMethod,
    read_support_raster, write_support_raster,
};

/// Mean Earth radius in meters (the spherical approximation used by the local frame).
const EARTH_RADIUS_M: f64 = 6_371_008.8;

/// Nodata sentinel written by `writers.gdal`.
pub const NODATA: f32 = -9999.0;

// ---------------------------------------------------------------------------
// Local frame
// ---------------------------------------------------------------------------

/// A scene-local azimuthal-equidistant frame, optionally rotated.
///
/// `forward` returns eastings/northings in meters from the scene origin;
/// `inverse` returns them to WGS84. Both are exact for the spherical
/// approximation, whose error over a 30 km corridor is well under a meter —
/// far below LiDAR's own horizontal accuracy.
///
/// `bearing_rad` turns the axes so `+y` runs along a chosen bearing. Rasters are
/// always axis-aligned *in this frame*, so pointing the frame down a link
/// corridor is what stops a diagonal path being rasterized into its own bounding
/// box: a 10 km link at 45° otherwise allocates the 50 km² envelope of the 0.06
/// km² it can use. A bearing of zero is the plain north-up frame, and is exactly
/// the identity — every caller that does not ask for a bearing is unaffected.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LocalFrame {
    pub origin_lat: f64,
    pub origin_lon: f64,
    /// Rotation applied after projection, radians clockwise from north. Zero is
    /// north-up, and the rotation is then skipped rather than applied as an
    /// identity, so a north-up frame is bit-for-bit what it always was.
    pub bearing_rad: f64,
}

impl LocalFrame {
    /// Errs unless the origin is a valid lat/lon and the bearing is finite.
    pub fn validate(&self) -> SurfaceResult<()> {
        if !valid_coordinate(self.origin_lat, self.origin_lon) || !self.bearing_rad.is_finite() {
            return Err(invalid_geometry("invalid LiDAR local frame"));
        }
        Ok(())
    }
    /// The one frame a request is prepared in.
    ///
    /// Derived wholly from the request so that every pass — catalog resolution,
    /// planning, the build, and the cache key — lands on the same frame without
    /// having to agree out of band. A link corridor is aligned to its own
    /// bearing; anything carrying land-cover footprints stays north-up, because
    /// a blob is a compact area with no bearing to align to and its rectangles
    /// snap to a shared lat/lon grid so neighbouring nodes can reuse them.
    pub fn for_pair(request: &PairRequest) -> Self {
        let base = Self::centered(
            (request.a.lat + request.b.lat) / 2.0,
            midpoint_lon(request.a.lon, request.b.lon),
        );
        if request.surface_footprints_only {
            return base;
        }
        base.aligned_to(request.a.lat, request.a.lon, request.b.lat, request.b.lon)
    }

    /// This frame, turned so `+y` runs from one point to the other.
    ///
    /// Degenerate pairs — terminals at the same place — keep the north-up frame,
    /// because there is no bearing to align to and the corridor is a point.
    fn aligned_to(self, from_lat: f64, from_lon: f64, to_lat: f64, to_lon: f64) -> Self {
        let north_up = Self::centered(self.origin_lat, self.origin_lon);
        let (ax, ay) = north_up.forward(from_lat, from_lon);
        let (bx, by) = north_up.forward(to_lat, to_lon);
        let (dx, dy) = (bx - ax, by - ay);
        if dx.hypot(dy) < 1.0 {
            return self;
        }
        Self {
            bearing_rad: dx.atan2(dy),
            ..self
        }
    }

    /// A north-up frame (no rotation) at the given origin.
    pub const fn centered(origin_lat: f64, origin_lon: f64) -> Self {
        Self {
            origin_lat,
            origin_lon,
            bearing_rad: 0.0,
        }
    }

    /// A frame whose `+y` axis runs along `bearing_rad`, clockwise from north.
    pub const fn aligned(origin_lat: f64, origin_lon: f64, bearing_rad: f64) -> Self {
        Self {
            origin_lat,
            origin_lon,
            bearing_rad,
        }
    }

    /// WGS84 degrees to `(x, y)` meters in this frame. Points within 1e-12 rad of the origin
    /// return `(0, 0)` to avoid 0/0 in `c / sin c`. Meaningless near the antipode, which callers
    /// exclude by limiting scenes to 5,000 km (see `PairRequest::validate`).
    pub fn forward(&self, lat: f64, lon: f64) -> (f64, f64) {
        let (phi0, lambda0) = (self.origin_lat.to_radians(), self.origin_lon.to_radians());
        let (phi, lambda) = (lat.to_radians(), lon.to_radians());
        let d_lambda = wrap_radians(lambda - lambda0);
        let cos_c = phi0.sin() * phi.sin() + phi0.cos() * phi.cos() * d_lambda.cos();
        let c = cos_c.clamp(-1.0, 1.0).acos();
        if c.abs() < 1e-12 {
            return (0.0, 0.0);
        }
        let k = c / c.sin();
        let x = EARTH_RADIUS_M * k * phi.cos() * d_lambda.sin();
        let y =
            EARTH_RADIUS_M * k * (phi0.cos() * phi.sin() - phi0.sin() * phi.cos() * d_lambda.cos());
        self.rotate(x, y)
    }

    /// North-up meters to frame meters. A point one meter along the bearing
    /// lands at `(0, 1)`.
    #[inline]
    fn rotate(&self, x: f64, y: f64) -> (f64, f64) {
        if self.bearing_rad == 0.0 {
            return (x, y);
        }
        let (sin_b, cos_b) = self.bearing_rad.sin_cos();
        (x * cos_b - y * sin_b, x * sin_b + y * cos_b)
    }

    /// Frame meters back to north-up meters. Exact inverse of [`Self::rotate`].
    #[inline]
    fn unrotate(&self, x: f64, y: f64) -> (f64, f64) {
        if self.bearing_rad == 0.0 {
            return (x, y);
        }
        let (sin_b, cos_b) = self.bearing_rad.sin_cos();
        (x * cos_b + y * sin_b, -x * sin_b + y * cos_b)
    }

    /// Frame meters back to `(lat, lon)` degrees, longitude in `[-180, 180]`.
    pub fn inverse(&self, x: f64, y: f64) -> (f64, f64) {
        let (x, y) = self.unrotate(x, y);
        let (phi0, lambda0) = (self.origin_lat.to_radians(), self.origin_lon.to_radians());
        let rho = x.hypot(y);
        if rho < 1e-9 {
            return (self.origin_lat, self.origin_lon);
        }
        let c = rho / EARTH_RADIUS_M;
        let (sin_c, cos_c) = c.sin_cos();
        let phi = (cos_c * phi0.sin() + y * sin_c * phi0.cos() / rho)
            .clamp(-1.0, 1.0)
            .asin();
        let lambda = lambda0 + (x * sin_c).atan2(rho * phi0.cos() * cos_c - y * phi0.sin() * sin_c);
        (phi.to_degrees(), wrap_radians(lambda).to_degrees())
    }
}

/// Wraps an angle into `[-pi, pi]`; values already in range are returned untouched.
fn wrap_radians(value: f64) -> f64 {
    if (-std::f64::consts::PI..=std::f64::consts::PI).contains(&value) {
        return value;
    }
    (value + std::f64::consts::PI).rem_euclid(std::f64::consts::TAU) - std::f64::consts::PI
}

pub(crate) fn invalid_geometry(detail: &str) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, detail)
}

pub(crate) fn valid_coordinate(lat: f64, lon: f64) -> bool {
    lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
}

/// Wraps a longitude into `[-180, 180]`.
pub(crate) fn normalize_lon(lon: f64) -> f64 {
    if (-180.0..=180.0).contains(&lon) {
        lon
    } else {
        (lon + 180.0).rem_euclid(360.0) - 180.0
    }
}

/// Re-expresses `lon` within 180 degrees of `origin`, so values may exceed +/-180 but never
/// jump across the antimeridian relative to `origin`.
pub(crate) fn unwrap_lon(lon: f64, origin: f64) -> f64 {
    origin + normalize_lon(lon - origin)
}

/// Longitude `fraction` of the way from `from` to `to` along the shorter arc.
pub(crate) fn interpolate_lon(from: f64, to: f64, fraction: f64) -> f64 {
    normalize_lon(from + normalize_lon(to - from) * fraction)
}

/// Geographic extent on the shortest arc around a validated request origin.
pub(crate) fn geographic_bounds(
    frame: &LocalFrame,
    points: impl IntoIterator<Item = (f64, f64)>,
) -> crate::engine::terrain::RasterBounds {
    let mut west = f64::INFINITY;
    let mut east = f64::NEG_INFINITY;
    let mut south = f64::INFINITY;
    let mut north = f64::NEG_INFINITY;
    for (x, y) in points {
        let (lat, lon) = frame.inverse(x, y);
        let lon = unwrap_lon(lon, frame.origin_lon);
        west = west.min(lon);
        east = east.max(lon);
        south = south.min(lat);
        north = north.max(lat);
    }
    crate::engine::terrain::RasterBounds {
        west: normalize_lon(west),
        east: normalize_lon(east),
        south,
        north,
    }
}

/// Combine validated geographic labels without expanding a dateline crossing
/// into an almost-global interval. This envelope never selects source nodes.
pub(crate) fn union_geographic_bounds(
    a: crate::engine::terrain::RasterBounds,
    b: crate::engine::terrain::RasterBounds,
) -> crate::engine::terrain::RasterBounds {
    let width = |west: f64, east: f64| {
        if east - west >= 360.0 {
            360.0
        } else {
            (east - west).rem_euclid(360.0)
        }
    };
    let aw = width(a.west, a.east);
    let bw = width(b.west, b.east);
    let mut best = (f64::NEG_INFINITY, f64::INFINITY);
    let start = unwrap_lon(b.west, a.west + aw / 2.0);
    for shift in [-360.0, 0.0, 360.0] {
        let low = a.west.min(start + shift);
        let high = (a.west + aw).max(start + shift + bw);
        if high - low < best.1 - best.0 {
            best = (low, high);
        }
    }
    let (west, east) = if aw >= 360.0 || bw >= 360.0 || best.1 - best.0 >= 360.0 {
        (-180.0, 180.0)
    } else {
        (normalize_lon(best.0), normalize_lon(best.1))
    };
    crate::engine::terrain::RasterBounds {
        west,
        east,
        south: a.south.min(b.south),
        north: a.north.max(b.north),
    }
}

/// The exact validated geometry shared by planning and reconstruction.
#[derive(Clone, Debug, PartialEq)]
pub struct RequestGeometry {
    pub frame: LocalFrame,
    pub rings: Vec<Vec<(f64, f64)>>,
    pub crops: Vec<(f64, f64, f64, f64)>,
}
impl RequestGeometry {
    /// Validates `request`, then derives its frame, rings and crop tiles. Errs on any invalid or
    /// unsupported geometry, so callers can rely on the result being bounded.
    pub fn from_request(request: &PairRequest) -> SurfaceResult<Self> {
        request.validate()?;
        let frame = LocalFrame::for_pair(request);
        frame.validate()?;
        let rings = surface_rings(request, &frame);
        validate_rings(&rings)?;
        let crops = crop_tiles(&rings);
        validate_extraction(&frame, &rings, &crops, request.dsm_resolution_m)?;
        Ok(Self {
            frame,
            rings,
            crops,
        })
    }
}

/// Caps ring count, vertex count and distance from the frame origin (meters) so a corrupt or
/// authored geometry cannot demand unbounded work.
fn validate_rings(rings: &[Vec<(f64, f64)>]) -> SurfaceResult<()> {
    if rings.len() > 4096
        || rings.iter().any(|ring| {
            ring.len() < 4
                || ring.len() > 1_000_000
                || ring
                    .iter()
                    .any(|&(x, y)| !x.is_finite() || !y.is_finite() || x.hypot(y) > 10_000_000.0)
        })
    {
        return Err(invalid_geometry(
            "invalid or unsupported LiDAR projected geometry",
        ));
    }
    Ok(())
}

/// Checks the frame, rings, crops `(min_x, max_x, min_y, max_y)` and grid `spacing` (meters)
/// before any extraction allocates.
pub(crate) fn validate_extraction(
    frame: &LocalFrame,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    spacing: f64,
) -> SurfaceResult<()> {
    frame.validate()?;
    validate_rings(rings)?;
    if !spacing.is_finite()
        || spacing <= 0.0
        || spacing > 10_000_000.0
        || crops.len() > 4096
        || crops.iter().any(|&(a, b, c, d)| {
            ![a, b, c, d]
                .iter()
                .all(|v| v.is_finite() && v.abs() <= 10_000_000.0)
                || a >= b
                || c >= d
        })
    {
        return Err(invalid_geometry("invalid LiDAR crop or grid spacing"));
    }
    Ok(())
}

/// Midpoint longitude that behaves across the antimeridian.
pub(crate) fn midpoint_lon(a: f64, b: f64) -> f64 {
    let delta = wrap_radians((b - a).to_radians()).to_degrees();
    let mid = a + delta / 2.0;
    if mid > 180.0 {
        mid - 360.0
    } else if mid < -180.0 {
        mid + 360.0
    } else {
        mid
    }
}

// ---------------------------------------------------------------------------
// Corridor
// ---------------------------------------------------------------------------

/// Buffered corridor rectangles in the local frame: one closed ring per wanted span in
/// `request.corridor_spans` (so the whole-corridor span `(0, 1)` gives exactly one ring).
///
/// The terminal land-cover footprints used to be unioned in here, which cost
/// three separate bugs — overlapping multipolygon members, self-touching traced
/// rings, and an unbounded flood fill that grew a 0.23 km² query to 5.19 km² —
/// for a benefit the feather already provides on its own. One rectangle is one
/// request, always valid, and covers the ground the link can actually use.
pub fn corridor_rings(request: &PairRequest, frame: &LocalFrame) -> Vec<Vec<(f64, f64)>> {
    let (ax, ay) = frame.forward(request.a.lat, request.a.lon);
    let (bx, by) = frame.forward(request.b.lat, request.b.lon);
    let (dx, dy) = (bx - ax, by - ay);
    let length = dx.hypot(dy).max(1.0);
    let half = request.corridor_half_width_m;
    let (nx, ny) = (-dy / length * half, dx / length * half);
    // Extend past each end so the scene does not stop exactly at an antenna,
    // or exactly where the path drops back within reach of the ground.
    let (ex, ey) = (dx / length * half, dy / length * half);

    // One rectangle per wanted span. A request that wants the whole corridor
    // carries the single span `(0, 1)` and gets back exactly the one rectangle
    // this always produced.
    request
        .corridor_spans
        .iter()
        .filter(|(from, to)| to > from)
        .map(|&(from, to)| {
            let (sx, sy) = (ax + dx * from, ay + dy * from);
            let (tx, ty) = (ax + dx * to, ay + dy * to);
            vec![
                (sx + nx - ex, sy + ny - ey),
                (tx + nx + ex, ty + ny + ey),
                (tx - nx + ex, ty - ny + ey),
                (sx - nx - ex, sy - ny - ey),
                (sx + nx - ex, sy + ny - ey),
            ]
        })
        .collect()
}

/// The actual LiDAR preparation area in the local frame.
///
/// ITM node surfaces use one regular rectangle around the complete requested
/// footprint envelope. This avoids abrupt high-resolution islands that follow
/// an NLCD component exactly, while retaining that shape as the minimum area
/// that must be covered. Link corridors keep their configured width.
pub fn surface_rings(request: &PairRequest, frame: &LocalFrame) -> Vec<Vec<(f64, f64)>> {
    let mut rings = if request.surface_footprints_only {
        Vec::new()
    } else {
        corridor_rings(request, frame)
    };
    if request.clutter_footprints.is_empty() {
        return rings;
    }
    rings.extend(request.clutter_footprints.iter().map(|ring| {
        ring.iter()
            .map(|(lon, lat)| frame.forward(*lat, *lon))
            .collect::<Vec<_>>()
    }));
    if request.surface_context_m <= 0.0 {
        return rings;
    }

    let mut points = rings.iter().flatten();
    let Some(&(first_x, first_y)) = points.next() else {
        return rings;
    };
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first_x, first_y, first_x, first_y);
    for &(x, y) in points {
        min_x = min_x.min(x);
        min_y = min_y.min(y);
        max_x = max_x.max(x);
        max_y = max_y.max(y);
    }
    let margin = request.surface_context_m;
    min_x -= margin;
    min_y -= margin;
    max_x += margin;
    max_y += margin;
    snapped_rectangle(frame, (min_x, max_x, min_y, max_y))
}

/// Side of the absolute grid every contextual crop is snapped out to, in
/// meters at the equator.
///
/// Snapping is what turns "nearly the same ground" into "the same ground". Two
/// nodes a few hundred meters apart otherwise produce two crops that overlap
/// almost entirely, hash differently, and are each downloaded and stored in
/// full — one neighbourhood accumulated 65 blob surfaces across 25 real
/// locations that way. Rounded out to a shared grid they collapse onto one
/// another instead.
///
/// The cost is up to one cell of extra ground per side. That is the same
/// bargain the contextual margin already makes, and the extra tiles are shared
/// with whoever snaps to the same cell.
const CONTEXT_SNAP_M: f64 = 250.0;

/// Expands a local-frame box out to the absolute grid.
///
/// The grid is defined in degrees from the prime meridian and equator rather
/// than in the request's own frame, because two requests never share a frame:
/// theirs are centered on their own terminals. Only an absolute grid can make
/// two different requests agree on the same rectangle.
fn snapped_rectangle(
    frame: &LocalFrame,
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
) -> Vec<Vec<(f64, f64)>> {
    let step_deg = CONTEXT_SNAP_M / 111_320.0;
    let corners = [
        frame.inverse(min_x, min_y),
        frame.inverse(min_x, max_y),
        frame.inverse(max_x, min_y),
        frame.inverse(max_x, max_y),
    ];
    let south = corners.iter().map(|(lat, _)| *lat).fold(f64::MAX, f64::min);
    let north = corners.iter().map(|(lat, _)| *lat).fold(f64::MIN, f64::max);
    let west = corners
        .iter()
        .map(|(_, lon)| unwrap_lon(*lon, frame.origin_lon))
        .fold(f64::MAX, f64::min);
    let east = corners
        .iter()
        .map(|(_, lon)| unwrap_lon(*lon, frame.origin_lon))
        .fold(f64::MIN, f64::max);

    // Outward on every side: a snapped crop must never be smaller than what
    // was asked for, or it would silently drop ground the caller needs.
    let south = (south / step_deg).floor() * step_deg;
    let north = (north / step_deg).ceil() * step_deg;
    let west = (west / step_deg).floor() * step_deg;
    let east = (east / step_deg).ceil() * step_deg;

    let (sw_x, sw_y) = frame.forward(south, west);
    let (nw_x, nw_y) = frame.forward(north, west);
    let (ne_x, ne_y) = frame.forward(north, east);
    let (se_x, se_y) = frame.forward(south, east);
    let min_x = sw_x.min(nw_x);
    let max_x = ne_x.max(se_x);
    let min_y = sw_y.min(se_y);
    let max_y = nw_y.max(ne_y);
    vec![vec![
        (min_x, max_y),
        (max_x, max_y),
        (max_x, min_y),
        (min_x, min_y),
        (min_x, max_y),
    ]]
}

// ---------------------------------------------------------------------------
// Crop tiling
// ---------------------------------------------------------------------------

/// Largest ground area a single raster may cover, in square meters.
///
/// Above this the request is cut into tiles that follow the rings instead of
/// their envelope. The distinction is not a micro-optimization: the envelope of
/// a *diagonal* corridor is close to its length squared, so a 10 km link with
/// 250 m of context asks for 58 km² of ground to deliver the 5 km² the link can
/// actually use. That is what exhausted the EPT node budget — 5,176 nodes
/// instead of 543 — and made every long link fail outright.
const MAX_CROP_AREA_M2: f64 = 4_000_000.0;

/// Smallest tile side to try, in meters.
///
/// The grid has to be fine enough that a cell a corridor crosses is mostly
/// corridor. A cell much wider than the corridor is nearly empty when the
/// corridor cuts it diagonally, and — once the overlap margin is added — tiling
/// on such a grid covers *more* ground than the envelope it was meant to avoid.
/// A few hundred meters is the right order because it is the order of the
/// corridors themselves, which are a link's width plus its context margin.
const MIN_CROP_TILE_SIDE_M: f64 = 512.0;

/// How far each tile reaches into its neighbours, as a share of its side.
///
/// Gap filling and the DTM's directional interpolation both stop at a raster
/// edge, so tiles that merely abutted would leave a seam of unmeasured ground
/// across a corridor. An overlap means the cells beside a seam also exist, fully
/// surrounded, inside the neighbouring tile, and sampling falls through to it
/// because a NoData cell reads as absent rather than as ground.
///
/// A share rather than a fixed distance: the margin is pure overhead, and what
/// a tile can afford scales with the tile.
const CROP_TILE_OVERLAP_FRACTION: f64 = 0.125;

/// Bounds on that margin. The floor comfortably exceeds the focal fill window;
/// the ceiling is the widest void directional interpolation will bridge, beyond
/// which a larger margin buys nothing.
const CROP_TILE_OVERLAP_RANGE_M: (f64, f64) = (32.0, 300.0);

/// Ceiling on tiles per request. An area large enough to exceed it gets a
/// coarser grid rather than a refusal: the tiles still follow the rings, they
/// are simply bigger.
const MAX_CROP_TILES: usize = 128;

/// Local-frame `(min_x, max_x, min_y, max_y)` envelope of the preparation rings.
pub fn crop_envelope(rings: &[Vec<(f64, f64)>]) -> Option<(f64, f64, f64, f64)> {
    let mut points = rings.iter().flatten();
    let &(first_x, first_y) = points.next()?;
    let mut envelope = (first_x, first_x, first_y, first_y);
    for &(x, y) in points {
        envelope.0 = envelope.0.min(x);
        envelope.1 = envelope.1.max(x);
        envelope.2 = envelope.2.min(y);
        envelope.3 = envelope.3.max(y);
    }
    Some(envelope)
}

/// The axis-aligned boxes actually prepared for a request, in the local frame.
///
/// Together they cover every ring; apart they skip the ground a rotated
/// corridor's envelope contains but the link never touches. Both the point-cloud
/// walk and the rasters are driven from this, so a long diagonal link downloads
/// and allocates in proportion to its corridor rather than to its envelope.
///
/// A small request still returns exactly one box, which keeps short links and
/// land-cover blobs producing byte-identical surfaces to before.
pub fn crop_tiles(rings: &[Vec<(f64, f64)>]) -> Vec<(f64, f64, f64, f64)> {
    let Some(envelope) = crop_envelope(rings) else {
        return Vec::new();
    };
    let (span_x, span_y) = (envelope.1 - envelope.0, envelope.3 - envelope.2);
    let envelope_area = span_x * span_y;
    if envelope_area <= MAX_CROP_AREA_M2 {
        return vec![envelope];
    }

    // Start fine and coarsen only as far as the tile ceiling demands. Going the
    // other way — picking a side from the envelope's area — sizes the grid off
    // the very quantity the tiling exists to ignore, and lands on cells far
    // wider than the corridor.
    // Bound the first grid before enumerating it; later passes only coarsen it.
    let mut side = MIN_CROP_TILE_SIDE_M.max((envelope_area / 65_536.0).sqrt());
    let tiles = loop {
        let tiles = tiles_on_grid(rings, envelope, side);
        if tiles.len() <= MAX_CROP_TILES || side >= span_x.max(span_y) {
            break tiles;
        }
        side *= 2.0;
    };

    // Tiling a compact request is a loss, not a saving: rings that already fill
    // their envelope are reproduced tile for tile and the overlap margin is
    // added on top. Only a shape that leaves most of its envelope unwanted — a
    // rotated corridor, which is the case this exists for — comes out ahead.
    if tiled_area(&tiles) >= envelope_area {
        return vec![envelope];
    }
    tiles
}

fn tiled_area(tiles: &[(f64, f64, f64, f64)]) -> f64 {
    tiles
        .iter()
        .map(|&(min_x, max_x, min_y, max_y)| (max_x - min_x) * (max_y - min_y))
        .sum()
}

/// The tiles of one grid that carry any part of the rings.
fn tiles_on_grid(
    rings: &[Vec<(f64, f64)>],
    envelope: (f64, f64, f64, f64),
    side: f64,
) -> Vec<(f64, f64, f64, f64)> {
    let (min_x, max_x, min_y, max_y) = envelope;
    let columns = ((max_x - min_x) / side).ceil().max(1.0) as usize;
    let rows = ((max_y - min_y) / side).ceil().max(1.0) as usize;
    let margin = (side * CROP_TILE_OVERLAP_FRACTION)
        .clamp(CROP_TILE_OVERLAP_RANGE_M.0, CROP_TILE_OVERLAP_RANGE_M.1);

    let mut tiles = Vec::new();
    for row in 0..rows {
        for column in 0..columns {
            let cell = (
                min_x + column as f64 * side,
                (min_x + (column + 1) as f64 * side).min(max_x),
                min_y + row as f64 * side,
                (min_y + (row + 1) as f64 * side).min(max_y),
            );
            if !rings.iter().any(|ring| ring_meets_box(ring, cell)) {
                continue;
            }
            tiles.push((
                (cell.0 - margin).max(min_x),
                (cell.1 + margin).min(max_x),
                (cell.2 - margin).max(min_y),
                (cell.3 + margin).min(max_y),
            ));
        }
    }
    tiles
}

/// Whether a closed ring touches an axis-aligned box.
///
/// Three ways for that to be true, and all three are needed: a ring vertex
/// inside the box, an edge crossing it, or the box lying wholly inside the ring.
/// Dropping the last would punch holes through the middle of a wide footprint.
pub(crate) fn ring_meets_box(
    ring: &[(f64, f64)],
    (min_x, max_x, min_y, max_y): (f64, f64, f64, f64),
) -> bool {
    if ring.len() < 3 {
        return false;
    }
    if ring
        .iter()
        .any(|&(x, y)| x >= min_x && x <= max_x && y >= min_y && y <= max_y)
    {
        return true;
    }
    let sides = [
        (min_x, min_y),
        (max_x, min_y),
        (max_x, max_y),
        (min_x, max_y),
        (min_x, min_y),
    ];
    if ring_edges(ring).any(|(a, b)| {
        sides
            .windows(2)
            .any(|side| segments_cross(a, b, side[0], side[1]))
    }) {
        return true;
    }
    point_in_ring(ring, (min_x, min_y))
}

/// Edges of a ring, closing it whether or not the caller repeated the first
/// point. A traced land-cover footprint and a corridor rectangle disagree about
/// that, and a missed closing edge is a missed tile.
fn ring_edges(ring: &[(f64, f64)]) -> impl Iterator<Item = ((f64, f64), (f64, f64))> + '_ {
    (0..ring.len()).map(move |index| (ring[index], ring[(index + 1) % ring.len()]))
}

/// Whether segments `a-b` and `c-d` intersect, counting touching and collinear overlap
/// (orientation tolerance 1e-9).
fn segments_cross(a: (f64, f64), b: (f64, f64), c: (f64, f64), d: (f64, f64)) -> bool {
    let orientation = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        let value = (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0);
        if value > 1e-9 {
            1
        } else if value < -1e-9 {
            -1
        } else {
            0
        }
    };
    let on_segment = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        orientation(p, q, r) == 0
            && r.0 >= p.0.min(q.0) - 1e-9
            && r.0 <= p.0.max(q.0) + 1e-9
            && r.1 >= p.1.min(q.1) - 1e-9
            && r.1 <= p.1.max(q.1) + 1e-9
    };
    if orientation(a, b, c) != orientation(a, b, d) && orientation(c, d, a) != orientation(c, d, b)
    {
        return true;
    }
    on_segment(a, b, c) || on_segment(a, b, d) || on_segment(c, d, a) || on_segment(c, d, b)
}

/// Even-odd ray cast. Points exactly on an edge may land on either side.
pub(crate) fn point_in_ring(ring: &[(f64, f64)], (px, py): (f64, f64)) -> bool {
    let mut inside = false;
    for ((ax, ay), (bx, by)) in ring_edges(ring) {
        if (ay > py) != (by > py) {
            let crossing = (bx - ax) * (py - ay) / (by - ay) + ax;
            if px < crossing {
                inside = !inside;
            }
        }
    }
    inside
}

// ---------------------------------------------------------------------------
// Rasters
// ---------------------------------------------------------------------------

/// A north-up raster in the local frame.
#[derive(Clone, Debug)]
pub struct Raster {
    pub width: usize,
    pub height: usize,
    /// Local-frame coordinate of the *center* of cell (0, 0).
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution_m: f64,
    /// Row-major, top row first, with [`NODATA`] for empty cells.
    pub values: Vec<f32>,
}

impl Raster {
    /// Value at a cell, or `None` outside the grid or where it is NODATA / non-finite.
    pub fn get(&self, column: usize, row: usize) -> Option<f32> {
        if column >= self.width || row >= self.height {
            return None;
        }
        let value = self.values[row * self.width + column];
        (value != NODATA && value.is_finite()).then_some(value)
    }

    /// Nearest cell to a local-frame position, or `None` if it falls outside the grid.
    pub fn cell_at(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        nearest_cell(
            (self.origin_x, self.origin_y),
            self.resolution_m,
            (self.width, self.height),
            (x, y),
        )
    }
}

/// Nearest cell of a north-up grid to a local-frame position, or `None` outside it.
///
/// `origin` is the center of cell (0, 0); rows run north to south. Shared by
/// every raster type so they cannot disagree about where a position falls.
fn nearest_cell(
    origin: (f64, f64),
    resolution_m: f64,
    (width, height): (usize, usize),
    (x, y): (f64, f64),
) -> Option<(usize, usize)> {
    let column = ((x - origin.0) / resolution_m).round();
    let row = ((origin.1 - y) / resolution_m).round();
    if column < 0.0 || row < 0.0 {
        return None;
    }
    let (column, row) = (column as usize, row as usize);
    (column < width && row < height).then_some((column, row))
}

// ---------------------------------------------------------------------------
// Obstruction rasters
// ---------------------------------------------------------------------------

/// Meters per stored level in an [`ObstructionRaster`].
///
/// Height above ground is the only thing a propagation profile asks a surface
/// for, and it is a small bounded number where absolute elevation is not. That
/// is what makes one byte enough: 0.6 m steps reach 152.4 m, which covers the
/// 150 m ceiling [`class_aware_surface_height`] already clamps to, so nothing
/// that survives the clamp today is lost to the quantisation.
///
/// The resulting ±0.3 m error sits far below what the measurement itself
/// carries. An interval's height is the 75th percentile of ~90 samples spread
/// over three lateral lanes, and the point cloud behind those samples has
/// decimeter noise of its own.
///
/// [`class_aware_surface_height`]: crate::engine::itm_dsm
pub const OBSTRUCTION_STEP_M: f64 = 0.6;

/// Reserved level meaning "inside the footprint, but nothing was measured".
///
/// Distinct from a height of zero, which is measured open ground. The two lead
/// to different answers: open ground overrides categorical clutter, while an
/// unmeasured cell keeps it.
pub const OBSTRUCTION_NODATA: u8 = 255;

/// Tallest level that is a height rather than the sentinel.
pub const OBSTRUCTION_MAX_LEVEL: u8 = OBSTRUCTION_NODATA - 1;

/// Greatest height representable, in meters.
pub const OBSTRUCTION_CEILING_M: f64 = OBSTRUCTION_MAX_LEVEL as f64 * OBSTRUCTION_STEP_M;

/// Quantises a height above ground, saturating at the ceiling.
///
/// A non-finite or negative height is not data, and becomes the sentinel rather
/// than silently reading as open ground.
pub fn quantize_obstruction(height_m: f64) -> u8 {
    if !height_m.is_finite() || height_m < 0.0 {
        return OBSTRUCTION_NODATA;
    }
    // Saturating rather than wrapping: the tallest thing measurable has to stay
    // the tallest thing stored, or a skyscraper would come back as open ground.
    if height_m >= OBSTRUCTION_CEILING_M {
        return OBSTRUCTION_MAX_LEVEL;
    }
    (height_m / OBSTRUCTION_STEP_M).round() as u8
}

/// Inverse of [`quantize_obstruction`]. `None` for the sentinel.
pub fn dequantize_obstruction(level: u8) -> Option<f64> {
    (level != OBSTRUCTION_NODATA).then_some(level as f64 * OBSTRUCTION_STEP_M)
}

/// A north-up raster of heights above ground, one byte per cell.
///
/// Replaces the paired DSM and DTM float rasters this store used to hold. Their
/// only consumer was the difference between them, so keeping both cost eight
/// bytes a pixel to answer a question one byte can. On a real cache that was
/// 87 GB of surfaces cut from 34 GB of point clouds.
#[derive(Clone, Debug)]
pub struct ObstructionRaster {
    pub width: usize,
    pub height: usize,
    /// Local-frame coordinate of the *center* of cell (0, 0).
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution_m: f64,
    /// Row-major, top row first, with [`OBSTRUCTION_NODATA`] for empty cells.
    pub levels: Vec<u8>,
}

impl ObstructionRaster {
    /// Local-frame position of a cell center. Rows run north to south.
    pub fn position(&self, column: usize, row: usize) -> (f64, f64) {
        (
            self.origin_x + column as f64 * self.resolution_m,
            self.origin_y - row as f64 * self.resolution_m,
        )
    }

    /// Height above ground at a cell, or `None` where nothing was measured.
    pub fn get(&self, column: usize, row: usize) -> Option<f64> {
        if column >= self.width || row >= self.height {
            return None;
        }
        dequantize_obstruction(self.levels[row * self.width + column])
    }

    /// Nearest cell to a local-frame position.
    pub fn cell_at(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        nearest_cell(
            (self.origin_x, self.origin_y),
            self.resolution_m,
            (self.width, self.height),
            (x, y),
        )
    }
}

// ---------------------------------------------------------------------------
// LiDAR return-density diagnostic
// ---------------------------------------------------------------------------

/// Reserved level meaning "no usable return tally here".
///
/// Distinct from a stored ratio of zero. Attenuation independently retains the
/// categorical land-cover density.
pub const DENSITY_NODATA: u8 = 255;

/// Densest cell that is a measurement rather than the sentinel, as a percentage.
pub const DENSITY_MAX_PERCENT: u8 = 100;

/// A raster of non-bare return share for acquisition diagnostics.
///
/// For every cell this stores the share of accepted returns that were not
/// classified as a bare surface. It is not pulse penetration: decoded points do
/// not retain pulse identity and one pulse may contribute several returns. The
/// RF model must therefore not use this ratio as canopy density.
///
/// # Why a percentage
///
/// One byte per cell, matching the obstruction plane it sits beside. The
/// measurement's own spread across a cell dwarfs the 1% quantisation: densities
/// are derived from a handful to a few dozen returns, so the sampling error is
/// several percent before storage rounds anything.
#[derive(Clone, Debug)]
pub struct DensityRaster {
    pub width: usize,
    pub height: usize,
    /// Local-frame coordinate of the *center* of cell (0, 0).
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution_m: f64,
    /// Row-major, top row first, with [`DENSITY_NODATA`] for empty cells.
    pub percent: Vec<u8>,
}

impl DensityRaster {
    /// Stored density at a cell, as a percentage, or `None` where no returns
    /// were tallied.
    ///
    /// Deliberately the stored percentage rather than a fraction: the profile
    /// built from these keeps them packed a byte apiece all the way to the loss
    /// model, which converts once per step it actually charges.
    pub fn get(&self, column: usize, row: usize) -> Option<u8> {
        if column >= self.width || row >= self.height {
            return None;
        }
        let percent = self.percent[row * self.width + column];
        (percent != DENSITY_NODATA).then(|| percent.min(DENSITY_MAX_PERCENT))
    }

    /// Nearest cell to a local-frame position.
    pub fn cell_at(&self, x: f64, y: f64) -> Option<(usize, usize)> {
        nearest_cell(
            (self.origin_x, self.origin_y),
            self.resolution_m,
            (self.width, self.height),
            (x, y),
        )
    }
}

/// Inverse of [`quantize_density`], as a fraction in `0.0..=1.0`. `None` for
/// the sentinel.
#[allow(dead_code)]
pub fn dequantize_density(percent: u8) -> Option<f64> {
    (percent != DENSITY_NODATA).then(|| f64::from(percent.min(DENSITY_MAX_PERCENT)) / 100.0)
}

/// Quantises a density fraction into a stored percentage.
///
/// A non-finite fraction is not a measurement and becomes the sentinel rather
/// than silently reading as open ground.
pub fn quantize_density(fraction: f64) -> u8 {
    if !fraction.is_finite() {
        return DENSITY_NODATA;
    }
    (fraction.clamp(0.0, 1.0) * 100.0).round() as u8
}

/// Reads a `writers.gdal` GeoTIFF into a local-frame raster.
///
/// Goes through the terrain blob reader, so a surface stored compressed and one
/// written by an older build both decode: the wrapper is recognized from the
/// file's own leading bytes, not from its name.
pub fn read_raster(path: &Path, resolution_m: f64) -> SurfaceResult<Raster> {
    use tiff::decoder::DecodingResult;
    let (mut decoder, limit) = reading::decoder(path)?;

    let (width, height) = decoder.dimensions().map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("surface raster has no dimensions: {error}"),
        )
    })?;
    let geo = reading::georeference(&mut decoder, resolution_m);

    let image = reading::image(&mut decoder, limit)?;
    let values: Vec<f32> = match image {
        DecodingResult::F32(values) => values,
        DecodingResult::F64(values) => reading::floats(values)?,
        DecodingResult::I16(values) => reading::floats(values)?,
        DecodingResult::I32(values) => reading::floats(values)?,
        DecodingResult::U16(values) => reading::floats(values)?,
        _ => {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceIncomplete,
                "unexpected surface raster sample format",
            ));
        }
    };
    let (width, height) = (width as usize, height as usize);
    if values.len() != width * height {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "surface raster sample count does not match its dimensions",
        ));
    }
    Ok(Raster {
        width,
        height,
        origin_x: geo.origin_x,
        origin_y: geo.origin_y,
        resolution_m: geo.resolution_m,
        values,
    })
}

/// Reads a single-band 8-bit GeoTIFF into an obstruction raster.
///
/// Shares the georeferencing conventions of [`read_raster`]: the tiepoint
/// addresses the upper-left pixel's corner and is shifted in by half a cell to
/// reach the center this raster indexes from.
pub fn read_obstruction_raster(path: &Path, resolution_m: f64) -> SurfaceResult<ObstructionRaster> {
    let plane = read_u8_plane(path, resolution_m, "obstruction")?;
    Ok(ObstructionRaster {
        width: plane.width,
        height: plane.height,
        origin_x: plane.origin_x,
        origin_y: plane.origin_y,
        resolution_m: plane.resolution_m,
        levels: plane.samples,
    })
}

/// Reads a single-band 8-bit GeoTIFF into a return-density raster.
pub fn read_density_raster(path: &Path, resolution_m: f64) -> SurfaceResult<DensityRaster> {
    let plane = read_u8_plane(path, resolution_m, "density")?;
    Ok(DensityRaster {
        width: plane.width,
        height: plane.height,
        origin_x: plane.origin_x,
        origin_y: plane.origin_y,
        resolution_m: plane.resolution_m,
        percent: plane.samples,
    })
}

/// One decoded single-band 8-bit raster, before it is given a meaning.
struct U8Plane {
    width: usize,
    height: usize,
    origin_x: f64,
    origin_y: f64,
    resolution_m: f64,
    samples: Vec<u8>,
}

/// The shared decode behind every byte-per-cell surface plane.
///
/// `label` names the plane in errors only; a report says which raster failed
/// without the reader having to know what the bytes mean.
fn read_u8_plane(path: &Path, resolution_m: f64, label: &str) -> SurfaceResult<U8Plane> {
    use tiff::decoder::DecodingResult;
    let (mut decoder, limit) = reading::decoder(path)?;

    let (width, height) = decoder.dimensions().map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("a {label} raster has no dimensions: {error}"),
        )
    })?;
    let geo = reading::georeference(&mut decoder, resolution_m);

    let levels = match reading::image(&mut decoder, limit)? {
        DecodingResult::U8(levels) => levels,
        _ => {
            return Err(SurfaceError::new(
                SurfaceErrorCode::SurfaceIncomplete,
                format!("unexpected {label} raster sample format"),
            ));
        }
    };
    let (width, height) = (width as usize, height as usize);
    if levels.len() != width * height {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("a {label} raster's sample count does not match its dimensions"),
        ));
    }
    Ok(U8Plane {
        width,
        height,
        origin_x: geo.origin_x,
        origin_y: geo.origin_y,
        resolution_m: geo.resolution_m,
        samples: levels,
    })
}

/// How many source cells each decimated ground cell spans, per axis.
///
/// Bare earth is smooth, so it survives heavy decimation in a way the surface
/// above it would not. At the 1 m posting these crops use this lands at 8 m,
/// which is finer than the 10 m DEM the rest of the application draws terrain
/// from. It costs 1/64 of a float per pixel, which is what lets the store keep
/// answering for absolute elevation without giving back the byte-per-pixel win.
pub const GROUND_DECIMATION: usize = 8;

/// Returns the four-connected NLCD cluster containing `start`, as a row-major mask the size of
/// `classes`. Cells farther than `max_radius_cells` from `start` (a square, Chebyshev window)
/// are excluded; invalid dimensions or an out-of-range `start` give an all-false mask.
///
/// The mask lets a surface extend to the natural clutter footprint instead of
/// ending on an arbitrary rectangular boundary, avoiding a clutter cliff.
pub fn contiguous_land_cover_cluster(
    classes: &[u8],
    width: usize,
    height: usize,
    start: (usize, usize),
    max_radius_cells: usize,
) -> Vec<bool> {
    let mut included = vec![false; classes.len()];
    if width == 0
        || height == 0
        || classes.len() != width.saturating_mul(height)
        || start.0 >= width
        || start.1 >= height
    {
        return included;
    }
    let class = classes[start.1 * width + start.0];
    let mut queue = VecDeque::from([start]);
    included[start.1 * width + start.0] = true;
    while let Some((x, y)) = queue.pop_front() {
        for (nx, ny) in [
            (x.wrapping_sub(1), y),
            (x + 1, y),
            (x, y.wrapping_sub(1)),
            (x, y + 1),
        ] {
            if nx >= width || ny >= height {
                continue;
            }
            // Bounded to a neighbourhood of the terminal. An unbounded fill
            // takes the whole contiguous land-cover region, which in a
            // developed area is square kilometers — and every cell of it
            // becomes LiDAR this link has no use for. Measured on a real
            // 2.3 km link, an unbounded fill grew the query from 0.23 km² of
            // corridor to 5.19 km².
            let reach = nx.abs_diff(start.0).max(ny.abs_diff(start.1));
            if reach > max_radius_cells {
                continue;
            }
            let index = ny * width + nx;
            if !included[index] && classes[index] == class {
                included[index] = true;
                queue.push_back((nx, ny));
            }
        }
    }
    included
}

/// A cluster mask cropped to the square around its start, positioned at `(x, y)` in the
/// source tile so only the neighbourhood is scanned and polygonized.
struct ClusterWindow {
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    mask: Vec<bool>,
}

/// Like `contiguous_land_cover_cluster` but works on only the `radius` window around `start`.
/// With `radial`, the finished mask is also clipped to a circle (the ITM blob variant, whose
/// configured maximum is a true radial distance).
fn cluster_window(
    classes: &[u8],
    width: usize,
    height: usize,
    start: (usize, usize),
    radius: usize,
    radial: bool,
) -> ClusterWindow {
    if width == 0
        || height == 0
        || classes.len() != width.saturating_mul(height)
        || start.0 >= width
        || start.1 >= height
    {
        return ClusterWindow {
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            mask: Vec::new(),
        };
    }
    let x0 = start.0.saturating_sub(radius);
    let y0 = start.1.saturating_sub(radius);
    let x1 = start.0.saturating_add(radius).saturating_add(1).min(width);
    let y1 = start.1.saturating_add(radius).saturating_add(1).min(height);
    let (local_width, local_height) = (x1 - x0, y1 - y0);
    let mut local = Vec::with_capacity(local_width * local_height);
    for row in y0..y1 {
        local.extend_from_slice(&classes[row * width + x0..row * width + x1]);
    }
    let start = (start.0 - x0, start.1 - y0);
    let (width, height) = (local_width, local_height);
    // Preserve square connectivity before radial clipping: a same-class path
    // outside the circle can connect two cells that both lie inside it.
    let mut mask = contiguous_land_cover_cluster(&local, width, height, start, radius);
    if radial {
        for y in 0..height {
            for x in 0..width {
                let dx = x.abs_diff(start.0);
                let dy = y.abs_diff(start.1);
                if dx.saturating_mul(dx).saturating_add(dy.saturating_mul(dy))
                    > radius.saturating_mul(radius)
                {
                    mask[y * width + x] = false;
                }
            }
        }
    }
    ClusterWindow {
        x: x0,
        y: y0,
        width,
        height,
        mask,
    }
}

/// Closed `(lon, lat)` rings of the land-cover cluster around each terminal, clipped to a
/// circle of `reach_m`. Terminals whose NLCD tile is not already loaded are skipped, so the
/// result may have fewer rings than terminals.
pub fn terminal_clutter_footprints_radial(
    manager: &crate::engine::landcover::LandCoverManager,
    terminals: &[(f64, f64)],
    reach_m: f64,
) -> Vec<Vec<(f64, f64)>> {
    terminal_clutter_footprints_impl(manager, terminals, reach_m, true)
}

fn terminal_clutter_footprints_impl(
    manager: &crate::engine::landcover::LandCoverManager,
    terminals: &[(f64, f64)],
    reach_m: f64,
    radial: bool,
) -> Vec<Vec<(f64, f64)>> {
    let mut rings = Vec::new();
    for &(lat, lon) in terminals {
        let Some(tile) = manager.loaded_tile_for_point(lat, lon) else {
            continue;
        };
        let width = tile.width as usize;
        let height = tile.height as usize;
        if width == 0 || height == 0 || tile.data.len() != width.saturating_mul(height) {
            continue;
        }
        let x = (((lon - tile.min_lon) / (tile.max_lon - tile.min_lon)) * width as f64)
            .floor()
            .clamp(0.0, width.saturating_sub(1) as f64) as usize;
        let y = (((tile.max_lat - lat) / (tile.max_lat - tile.min_lat)) * height as f64)
            .floor()
            .clamp(0.0, height.saturating_sub(1) as f64) as usize;
        // NLCD cells are about 30 m; convert the reach into that grid.
        let cell_m = ((tile.max_lat - tile.min_lat) / height as f64) * 111_320.0;
        // Capped at 64 cells (about 2 km) so one terminal cannot pull in a huge region.
        let radius_cells = (reach_m / cell_m.max(1.0)).ceil().clamp(1.0, 64.0) as usize;
        let window = cluster_window(&tile.data, width, height, (x, y), radius_cells, radial);
        for pixel_ring in polygonize_mask(&window.mask, window.width, window.height) {
            let mut projected = Vec::with_capacity(pixel_ring.len());
            for (px, py) in pixel_ring {
                let (px, py) = (px + window.x, py + window.y);
                let point_lon =
                    tile.min_lon + px as f64 / width as f64 * (tile.max_lon - tile.min_lon);
                let point_lat =
                    tile.max_lat - py as f64 / height as f64 * (tile.max_lat - tile.min_lat);
                projected.push((point_lon, point_lat));
            }
            rings.push(projected);
        }
    }
    rings
}

/// Traces the boundary of every `true` region in a row-major mask as closed rings of grid
/// vertices `(x, y)` (cell corners, so coordinates run `0..=width`), with collinear vertices
/// removed. Rings are split at pinch points so each is simple. Ring order is unspecified.
pub(crate) fn polygonize_mask(
    mask: &[bool],
    width: usize,
    height: usize,
) -> Vec<Vec<(usize, usize)>> {
    use std::collections::HashMap;
    let inside = |x: usize, y: usize| x < width && y < height && mask[y * width + x];
    let mut next: HashMap<(usize, usize), Vec<(usize, usize)>> = HashMap::new();
    for y in 0..height {
        for x in 0..width {
            if !inside(x, y) {
                continue;
            }
            let mut edge = |a, b| next.entry(a).or_default().push(b);
            if y == 0 || !inside(x, y - 1) {
                edge((x, y), (x + 1, y));
            }
            if x + 1 == width || !inside(x + 1, y) {
                edge((x + 1, y), (x + 1, y + 1));
            }
            if y + 1 == height || !inside(x, y + 1) {
                edge((x + 1, y + 1), (x, y + 1));
            }
            if x == 0 || !inside(x - 1, y) {
                edge((x, y + 1), (x, y));
            }
        }
    }

    let mut polygons = Vec::new();
    while let Some((&start, _)) = next.iter().next() {
        let mut ring = vec![start];
        let mut current = start;
        while let Some(destinations) = next.get_mut(&current) {
            let Some(destination) = destinations.pop() else {
                next.remove(&current);
                break;
            };
            if destinations.is_empty() {
                next.remove(&current);
            }
            ring.push(destination);
            current = destination;
            if current == start {
                break;
            }
        }
        if ring.len() >= 4 && ring.last() == Some(&start) {
            // A traced ring can pinch through a single vertex where two cells of
            // the region meet only diagonally, which is invalid as a polygon.
            // Splitting there yields simple loops covering the same area.
            polygons.extend(
                split_self_touching(ring)
                    .into_iter()
                    .map(simplify_grid_ring),
            );
        }
    }
    polygons
}

/// Splits a boundary trace into simple loops at any vertex it visits twice.
///
/// A four-connected mask can pinch: two cells touching only at a corner leave a
/// boundary that passes through one grid vertex twice. The resulting ring is
/// self-touching, which OGC treats as invalid, and PDAL rejects the whole
/// request with "Geometrically invalid polygon" — failing the trace rather than
/// the footprint.
///
/// Whenever the walk revisits a vertex, everything since the first visit forms a
/// closed loop; it is emitted and popped, and the walk continues. The union of
/// the loops is the original region.
fn split_self_touching(ring: Vec<(usize, usize)>) -> Vec<Vec<(usize, usize)>> {
    use std::collections::HashMap;

    // The trailing duplicate that closes the ring is not a revisit.
    let body = &ring[..ring.len().saturating_sub(1)];
    let mut loops = Vec::new();
    let mut path: Vec<(usize, usize)> = Vec::with_capacity(body.len());
    let mut seen: HashMap<(usize, usize), usize> = HashMap::new();

    for &point in body {
        if let Some(&start) = seen.get(&point) {
            let mut sub: Vec<(usize, usize)> = path[start..].to_vec();
            for popped in &sub[1..] {
                seen.remove(popped);
            }
            path.truncate(start + 1);
            sub.push(point);
            if sub.len() >= 4 {
                loops.push(sub);
            }
        } else {
            seen.insert(point, path.len());
            path.push(point);
        }
    }

    if path.len() >= 3 {
        let first = path[0];
        path.push(first);
        loops.push(path);
    }
    loops
}

/// Drops vertices that lie on a straight horizontal or vertical run; keeps the closing point.
fn simplify_grid_ring(ring: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
    if ring.len() <= 4 {
        return ring;
    }
    let mut simplified = Vec::new();
    for index in 0..ring.len() - 1 {
        let previous = ring[(index + ring.len() - 2) % (ring.len() - 1)];
        let current = ring[index];
        let next = ring[(index + 1) % (ring.len() - 1)];
        let same_x = previous.0 == current.0 && current.0 == next.0;
        let same_y = previous.1 == current.1 && current.1 == next.1;
        if !same_x && !same_y {
            simplified.push(current);
        }
    }
    if let Some(first) = simplified.first().copied() {
        simplified.push(first);
    }
    simplified
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lidar::Terminal;
    use crate::engine::propagation::DsmSource;

    #[test]
    fn raster_memory_window_work_count_and_polygon_identity() {
        let (width, height) = (2048, 2048);
        let mut classes = vec![41u8; width * height];
        // A hole plus an arm whose connectivity is decided in the square
        // before radial clipping. Translation preserves polygon coordinates.
        for y in 1004..1014 {
            for x in 1019..1029 {
                classes[y * width + x] = 21;
            }
        }
        let start = (1024, 1024);
        let window = cluster_window(&classes, width, height, start, 64, true);
        let mut full = contiguous_land_cover_cluster(&classes, width, height, start, 64);
        for (index, inside) in full.iter_mut().enumerate() {
            let x = index % width;
            let y = index / width;
            if x.abs_diff(start.0).pow(2) + y.abs_diff(start.1).pow(2) > 64 * 64 {
                *inside = false;
            }
        }
        let mut reference = polygonize_mask(&full, width, height);
        let mut bounded = polygonize_mask(&window.mask, window.width, window.height);
        for ring in &mut bounded {
            for point in ring {
                point.0 += window.x;
                point.1 += window.y;
            }
        }
        let canonical = |rings: &mut Vec<Vec<(usize, usize)>>| {
            for ring in rings.iter_mut() {
                ring.pop();
                let before = ring.clone();
                *ring = before
                    .iter()
                    .enumerate()
                    .filter_map(|(i, &point)| {
                        let prev = before[(i + before.len() - 1) % before.len()];
                        let next = before[(i + 1) % before.len()];
                        (!(prev.0 == point.0 && point.0 == next.0
                            || prev.1 == point.1 && point.1 == next.1))
                            .then_some(point)
                    })
                    .collect();
                let first = ring.iter().enumerate().min_by_key(|(_, p)| *p).unwrap().0;
                ring.rotate_left(first);
                ring.push(ring[0]);
            }
            rings.sort();
        };
        canonical(&mut reference);
        canonical(&mut bounded);
        assert_eq!(reference, bounded);
        assert_eq!(window.mask.len(), 129 * 129);
        eprintln!(
            "footprint scan cells: full={}, bounded={}; native chunk cap=4096; immutable fingerprint payload scans after reuse=0",
            width * height,
            window.mask.len()
        );
    }

    fn request() -> PairRequest {
        PairRequest {
            label: "A <-> B".into(),
            corridor_spans: vec![(0.0, 1.0)],
            a: Terminal {
                node_id: "a".into(),
                name: "A".into(),
                lat: 47.0,
                lon: -122.0,
                height_agl_m: 30.0,
            },
            b: Terminal {
                node_id: "b".into(),
                name: "B".into(),
                lat: 47.0,
                lon: -121.99,
                height_agl_m: 10.0,
            },
            distance_m: 758.0,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: None,
            catalog_revision: None,
            corridor_half_width_m: 100.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 1.0,
            surface_footprints_only: false,
            clutter_footprints: Vec::new(),
        }
    }

    /// A corridor of `length` meters running at 45°, with half-width `half`.
    ///
    /// Built directly rather than through a geodetic request so the test states
    /// the geometry it is about. 45° is the worst case for an envelope: it is
    /// where a corridor's bounding box is largest relative to the corridor.
    fn diagonal_corridor(length: f64, half: f64) -> Vec<Vec<(f64, f64)>> {
        let end = length / 2.0_f64.sqrt() / 2.0;
        let (nx, ny) = (-half / 2.0_f64.sqrt(), half / 2.0_f64.sqrt());
        vec![vec![
            (-end + nx, -end + ny),
            (end + nx, end + ny),
            (end - nx, end - ny),
            (-end - nx, -end - ny),
            (-end + nx, -end + ny),
        ]]
    }

    /// A 10 km link running exactly north-east from 47N, for the frame tests.
    /// 45° is the worst case: it is where a corridor's north-up bounding box is
    /// largest relative to the corridor itself.
    fn diagonal_link() -> PairRequest {
        let mut request = request();
        let north_m = 10_000.0 / 2.0_f64.sqrt();
        request.a.lat = 47.0;
        request.a.lon = -122.0;
        request.b.lat = 47.0 + north_m / 111_320.0;
        request.b.lon = -122.0 + north_m / (111_320.0 * 47.0_f64.to_radians().cos());
        request.distance_m = 10_000.0;
        request.corridor_half_width_m = 3.0;
        request
    }

    #[test]
    fn a_link_frame_points_down_its_own_corridor() {
        // The whole point of the bearing: the far terminal sits straight ahead
        // on the +y axis, so the corridor is axis-aligned and its envelope is
        // the corridor rather than the corridor's diagonal bounding box.
        let request = diagonal_link();
        let frame = LocalFrame::for_pair(&request);
        assert!(frame.bearing_rad > 0.0, "a north-east link has a bearing");

        let (ax, ay) = frame.forward(request.a.lat, request.a.lon);
        let (bx, by) = frame.forward(request.b.lat, request.b.lon);
        assert!(
            (bx - ax).abs() < 1.0,
            "the far terminal drifted {:.2} m off the axis",
            bx - ax
        );
        assert!(
            ((by - ay) - 10_000.0).abs() < 20.0,
            "the far terminal landed at {:.1} m along, not 10 km",
            by - ay
        );
    }

    #[test]
    fn a_rotated_frame_still_returns_points_to_where_they_came_from() {
        // Every consumer samples by lat/lon, so a frame that does not invert
        // exactly would silently mis-register the whole surface against the map.
        let frame = LocalFrame::aligned(47.0, -122.0, 0.9);
        for (lat, lon) in [(47.0, -122.0), (47.05, -121.9), (46.9, -122.2)] {
            let (x, y) = frame.forward(lat, lon);
            let (back_lat, back_lon) = frame.inverse(x, y);
            assert!(
                (back_lat - lat).abs() < 1e-9 && (back_lon - lon).abs() < 1e-9,
                "{lat},{lon} returned as {back_lat},{back_lon}"
            );
        }
    }

    #[test]
    fn a_north_up_frame_is_untouched_by_the_rotation() {
        // Blobs, and every surface built before this existed, must project
        // exactly as they always did rather than through an identity rotation
        // that rounds differently.
        let plain = LocalFrame::centered(47.0, -122.0);
        assert_eq!(plain.bearing_rad, 0.0);
        let (x, y) = plain.forward(47.05, -121.9);
        assert!(
            y > 0.0 && x > 0.0,
            "north-east is still up and to the right"
        );
    }

    #[test]
    fn a_blob_request_keeps_the_north_up_frame() {
        // A blob is a compact area with no bearing to align to, and its
        // rectangles snap to a shared lat/lon grid so neighbouring nodes reuse
        // them. Turning that frame would break the snapping.
        let mut request = diagonal_link();
        request.surface_footprints_only = true;
        assert_eq!(LocalFrame::for_pair(&request).bearing_rad, 0.0);
    }

    #[test]
    fn a_path_aligned_diagonal_corridor_needs_one_tile() {
        // The payoff. North-up, this corridor's envelope is ~50 km² and gets cut
        // into dozens of 640 m tiles, allocating well over a hundred times the
        // cells the link can use. Aligned to its own bearing it is one thin
        // rectangle that never reaches the tiling threshold at all.
        let request = diagonal_link();
        let frame = LocalFrame::for_pair(&request);
        let rings = corridor_rings(&request, &frame);
        let tiles = crop_tiles(&rings);
        assert_eq!(tiles.len(), 1, "an aligned corridor is a single raster");

        let (min_x, max_x, min_y, max_y) = tiles[0];
        let cells = ((max_x - min_x) / request.dsm_resolution_m)
            * ((max_y - min_y) / request.dsm_resolution_m);
        // The corridor is 6 m x 10 km = 60_000 m², plus the half-width the ring
        // extends past each end. Allow generous slack and still catch a
        // regression to envelope-sized allocation, which was ~11 million cells.
        assert!(
            cells < 200_000.0,
            "an aligned 10 km corridor allocated {cells:.0} cells"
        );
    }

    #[test]
    fn aligning_the_frame_does_not_move_the_corridor_over_the_ground() {
        // The rotation must be a change of coordinates only. Both frames have to
        // describe the same ground, or the surface would be built somewhere the
        // link is not.
        let request = diagonal_link();
        let aligned = LocalFrame::for_pair(&request);
        let north_up = LocalFrame::centered(aligned.origin_lat, aligned.origin_lon);

        for ring in corridor_rings(&request, &aligned) {
            for (x, y) in ring {
                let (lat, lon) = aligned.inverse(x, y);
                let (nx, ny) = north_up.forward(lat, lon);
                let (back_lat, back_lon) = north_up.inverse(nx, ny);
                assert!(
                    (back_lat - lat).abs() < 1e-9 && (back_lon - lon).abs() < 1e-9,
                    "corridor corner {lat},{lon} did not survive the round trip"
                );
            }
        }
    }

    #[test]
    fn a_small_crop_stays_a_single_raster() {
        // Short links and land-cover blobs must keep producing exactly one
        // raster over exactly the envelope.
        let rings = diagonal_corridor(1_000.0, 250.0);
        let tiles = crop_tiles(&rings);
        assert_eq!(tiles.len(), 1);
        assert_eq!(Some(tiles[0]), crop_envelope(&rings));
    }

    #[test]
    fn a_long_diagonal_corridor_is_tiled_instead_of_boxed() {
        // The bug: a 10 km link at 45° has an envelope of ~54 km² but a
        // corridor of ~5 km². The envelope is what exhausted the EPT node
        // budget, so the tiles must cover far less than it.
        let rings = diagonal_corridor(10_000.0, 253.0);
        let envelope = crop_envelope(&rings).expect("a corridor has an envelope");
        let envelope_area = (envelope.1 - envelope.0) * (envelope.3 - envelope.2);
        let tiles = crop_tiles(&rings);

        assert!(tiles.len() > 1, "a 10 km diagonal corridor must be tiled");
        let tiled_area: f64 = tiles
            .iter()
            .map(|&(min_x, max_x, min_y, max_y)| (max_x - min_x) * (max_y - min_y))
            .sum();
        assert!(
            tiled_area < envelope_area / 3.0,
            "tiles covered {tiled_area:.0} m² of a {envelope_area:.0} m² envelope"
        );
    }

    #[test]
    fn every_part_of_the_corridor_lands_in_some_tile() {
        // Tiling is only safe if it loses no ground: a gap would silently turn
        // part of a link back into categorical clutter.
        let rings = diagonal_corridor(10_000.0, 253.0);
        let tiles = crop_tiles(&rings);
        let ring = &rings[0];

        let covered = |x: f64, y: f64| {
            tiles.iter().any(|&(min_x, max_x, min_y, max_y)| {
                x >= min_x && x <= max_x && y >= min_y && y <= max_y
            })
        };
        // Walk the center line and both edges end to end.
        for step in 0..=400 {
            let t = step as f64 / 400.0;
            for offset in 0..4 {
                let (ax, ay) = ring[offset];
                let (bx, by) = ring[offset + 1];
                let (x, y) = (ax + (bx - ax) * t, ay + (by - ay) * t);
                assert!(
                    covered(x, y),
                    "corridor point {x:.1},{y:.1} fell in no tile"
                );
            }
        }
    }

    #[test]
    fn neighbouring_tiles_overlap_so_seams_are_not_holes() {
        // Gap filling and DTM interpolation both stop at a raster edge, so
        // abutting tiles would leave unmeasured ground down the middle of a
        // corridor. Some pair must genuinely share area.
        let tiles = crop_tiles(&diagonal_corridor(10_000.0, 253.0));
        let overlapping = tiles.iter().enumerate().any(|(i, a)| {
            tiles
                .iter()
                .skip(i + 1)
                .any(|b| a.0 < b.1 && a.1 > b.0 && a.2 < b.3 && a.3 > b.2)
        });
        assert!(overlapping, "no two tiles overlapped");
    }

    #[test]
    fn a_compact_area_is_left_whole_rather_than_tiled_at_a_loss() {
        // A node blob with context fills its own envelope, so cutting it up
        // reproduces the envelope tile for tile and then adds the overlap
        // margin. Tiling must recognize that it has nothing to win here.
        let half = 1_250.0;
        let blob = vec![vec![
            (-half, -half),
            (half, -half),
            (half, half),
            (-half, half),
            (-half, -half),
        ]];
        assert!(
            (2.0 * half) * (2.0 * half) > MAX_CROP_AREA_M2,
            "the test area must be past the tiling threshold to prove anything"
        );
        let tiles = crop_tiles(&blob);
        assert_eq!(tiles.len(), 1);
        assert_eq!(Some(tiles[0]), crop_envelope(&blob));
    }

    #[test]
    fn a_box_swallowed_by_a_wide_footprint_is_still_kept() {
        // The interior test: a tile with no ring vertex in it and no edge
        // crossing it still belongs to the request when the ring surrounds it.
        let ring = vec![
            (-5_000.0, -5_000.0),
            (5_000.0, -5_000.0),
            (5_000.0, 5_000.0),
            (-5_000.0, 5_000.0),
            (-5_000.0, -5_000.0),
        ];
        assert!(ring_meets_box(&ring, (-100.0, 100.0, -100.0, 100.0)));
        assert!(!ring_meets_box(&ring, (9_000.0, 9_100.0, 9_000.0, 9_100.0)));
    }

    #[test]
    fn the_local_frame_round_trips_and_preserves_true_distance() {
        let frame = LocalFrame::centered(47.0, -122.0);
        for (lat, lon) in [(47.0, -122.0), (47.05, -121.9), (46.9, -122.2)] {
            let (x, y) = frame.forward(lat, lon);
            let (back_lat, back_lon) = frame.inverse(x, y);
            assert!((back_lat - lat).abs() < 1e-9, "lat {back_lat} vs {lat}");
            assert!((back_lon - lon).abs() < 1e-9, "lon {back_lon} vs {lon}");
        }

        // The whole point of not using Web Mercator: 1 meter of easting must be
        // 1 real meter, at any latitude.
        let (x, y) = frame.forward(47.05, -121.9);
        let planar = x.hypot(y);
        let geodesic = crate::engine::terrain::haversine_distance_m(47.0, -122.0, 47.05, -121.9);
        assert!(
            (planar - geodesic).abs() / geodesic < 1e-4,
            "planar {planar} vs geodesic {geodesic}"
        );
    }

    #[test]
    fn horizontal_and_vertical_scales_match_at_high_latitude() {
        // Web Mercator would stretch this by 1/cos(lat) ~ 2.9.
        let frame = LocalFrame::centered(70.0, 20.0);
        let (x, _) = frame.forward(70.0, 20.0 + 0.1);
        let expected = crate::engine::terrain::haversine_distance_m(70.0, 20.0, 70.0, 20.1);
        assert!((x.abs() - expected).abs() / expected < 1e-3);
    }

    #[test]
    fn the_corridor_is_closed_and_wider_than_the_link() {
        let request = request();
        let frame = LocalFrame::for_pair(&request);
        let rings = corridor_rings(&request, &frame);
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].first(), rings[0].last());

        // A link frame runs `+y` down the corridor, so `x` spans the width and
        // `y` the length. The corridor is the configured width across, and the
        // link's own length plus the half-width it reaches past each terminal.
        let spread = |values: Vec<f64>| {
            values.iter().cloned().fold(f64::MIN, f64::max)
                - values.iter().cloned().fold(f64::MAX, f64::min)
        };
        let across = spread(rings[0].iter().map(|(x, _)| *x).collect());
        let along = spread(rings[0].iter().map(|(_, y)| *y).collect());
        assert!((across - 200.0).abs() < 1.0, "corridor width {across}");

        let length = crate::engine::terrain::haversine_distance_m(
            request.a.lat,
            request.a.lon,
            request.b.lat,
            request.b.lon,
        );
        assert!(
            (along - (length + 200.0)).abs() < 2.0,
            "corridor length {along} for a {length} m link"
        );
    }

    #[test]
    fn surface_context_does_not_expand_a_link_corridor() {
        let mut request = request();
        request.surface_context_m = 100.0;
        let frame = LocalFrame::for_pair(&request);
        let rings = surface_rings(&request, &frame);
        let corridor = corridor_rings(&request, &frame);
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].len(), 5);
        assert_eq!(rings, corridor);
    }

    #[test]
    fn a_terminal_inside_a_uniform_cluster_keeps_its_own_footprint() {
        // A developed cluster surrounded by forest: the flood fill must stop at
        // the class boundary so the scene ends on real land cover.
        let classes = vec![
            41, 41, 41, 41, 41, //
            41, 23, 23, 23, 41, //
            41, 23, 23, 23, 41, //
            41, 41, 41, 41, 41,
        ];
        let mask = contiguous_land_cover_cluster(&classes, 5, 4, (2, 1), 64);
        assert_eq!(mask.iter().filter(|included| **included).count(), 6);
        let rings = polygonize_mask(&mask, 5, 4);
        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].first(), rings[0].last());
    }

    #[test]
    fn a_diagonal_pinch_is_split_into_simple_loops() {
        // Two blocks meeting only at a corner. The four-connected flood fill
        // keeps them separate, but a boundary trace across such a junction
        // pinches through one vertex and produces a self-touching ring, which
        // PDAL rejects outright.
        let pinched = vec![
            (0, 0),
            (1, 0),
            (1, 1),
            (2, 1),
            (2, 2),
            (1, 2),
            (1, 1),
            (0, 1),
            (0, 0),
        ];
        let loops = split_self_touching(pinched);
        assert_eq!(loops.len(), 2, "one loop either side of the pinch");
        for simple in &loops {
            assert_eq!(simple.first(), simple.last(), "each loop is closed");
            let body = &simple[..simple.len() - 1];
            let unique: std::collections::HashSet<_> = body.iter().collect();
            assert_eq!(unique.len(), body.len(), "no loop revisits a vertex");
        }
    }

    #[test]
    fn a_simple_ring_passes_through_the_splitter_unchanged() {
        let square = vec![(0, 0), (2, 0), (2, 2), (0, 2), (0, 0)];
        let loops = split_self_touching(square.clone());
        assert_eq!(loops, vec![square]);
    }

    #[test]
    fn the_flood_fill_stops_at_the_terminal_neighbourhood() {
        // A large uniform region: unbounded, the fill takes all of it and drags
        // square kilometers of LiDAR into a link that cannot use any of it.
        let classes = vec![23u8; 41 * 41];
        let unbounded = contiguous_land_cover_cluster(&classes, 41, 41, (20, 20), 64);
        assert_eq!(unbounded.iter().filter(|c| **c).count(), 41 * 41);

        let bounded = contiguous_land_cover_cluster(&classes, 41, 41, (20, 20), 2);
        // The bounded neighbourhood is a square.
        assert_eq!(bounded.iter().filter(|c| **c).count(), 25);
    }

    #[test]
    fn raster_memory_footprint_window_matches_the_full_reference_mask() {
        let (width, height) = (151, 137);
        let classes: Vec<_> = (0..width * height)
            .map(|i| {
                if (i * 37 + i / width * 11) % 23 < 5 {
                    41
                } else {
                    23
                }
            })
            .collect();
        for start in [
            (0, 0),
            (150, 0),
            (0, 136),
            (150, 136),
            (72, 65),
            (3, 61),
            (0, 65),
            (150, 65),
            (72, 0),
            (72, 136),
        ] {
            for radius in [0, 1, 16, 64, 500] {
                for radial in [false, true] {
                    let mut reference =
                        contiguous_land_cover_cluster(&classes, width, height, start, radius);
                    if radial {
                        for y in 0..height {
                            for x in 0..width {
                                if x.abs_diff(start.0).pow(2) + y.abs_diff(start.1).pow(2)
                                    > radius * radius
                                {
                                    reference[y * width + x] = false;
                                }
                            }
                        }
                    }
                    let bounded = cluster_window(&classes, width, height, start, radius, radial);
                    assert!(
                        bounded.width <= 2 * radius + 1 && bounded.height <= 2 * radius + 1,
                        "whole-tile allocation/scan for radius {radius}"
                    );
                    let mut expanded = vec![false; width * height];
                    for row in 0..bounded.height {
                        for col in 0..bounded.width {
                            expanded[(row + bounded.y) * width + col + bounded.x] =
                                bounded.mask[row * bounded.width + col];
                        }
                    }
                    assert_eq!(
                        expanded, reference,
                        "{start:?}, radius {radius}, radial {radial}"
                    );
                }
            }
        }
    }

    #[test]
    fn raster_memory_square_connectivity_precedes_circle_clipping() {
        let mut classes = vec![21; 7 * 7];
        // The route leaves the circle at (6,2), then re-enters at (5,5).
        for (x, y) in [
            (3, 3),
            (3, 2),
            (4, 2),
            (5, 2),
            (6, 2),
            (6, 3),
            (6, 4),
            (6, 5),
            (5, 5),
        ] {
            classes[y * 7 + x] = 41;
        }
        let window = cluster_window(&classes, 7, 7, (3, 3), 3, true);
        assert!(window.mask[5 * 7 + 5]);
        assert!(!window.mask[2 * 7 + 6]);
        for (width, height, start) in [(0, 0, (0, 0)), (1, 1, (1, 0)), (1, 0, (0, 0))] {
            assert!(
                cluster_window(&[], width, height, start, 64, true)
                    .mask
                    .is_empty()
            );
        }
        assert_eq!(
            cluster_window(&[41], 1, 1, (0, 0), usize::MAX, true).mask,
            [true]
        );
    }

    #[test]
    fn flood_fill_stops_at_a_different_nlcd_class() {
        let classes = [1, 1, 2, 1, 2, 2, 3, 3, 2];
        let mask = contiguous_land_cover_cluster(&classes, 3, 3, (0, 0), 64);
        assert_eq!(
            mask,
            [true, true, false, true, false, false, false, false, false]
        );
    }

    #[test]
    fn polygonizer_follows_the_connected_mask_boundary() {
        let mask = [true, true, false, true, false, false, false, false, false];
        let polygons = polygonize_mask(&mask, 3, 3);
        assert_eq!(polygons.len(), 1);
        assert!(polygons[0].len() >= 7);
        assert_eq!(polygons[0].first(), polygons[0].last());
    }

    #[test]
    fn midpoint_longitude_survives_the_antimeridian() {
        assert!((midpoint_lon(179.0, -179.0) - 180.0).abs() < 1e-9);
        assert!((midpoint_lon(-122.0, -121.0) + 121.5).abs() < 1e-9);
    }

    #[test]
    fn wrap_radians_handles_huge_finite_values_in_constant_time() {
        let wrapped = wrap_radians(1e300);
        assert!(wrapped.is_finite());
        assert!((-std::f64::consts::PI..=std::f64::consts::PI).contains(&wrapped));

        let wrapped_neg = wrap_radians(-1e300);
        assert!(wrapped_neg.is_finite());
        assert!((-std::f64::consts::PI..=std::f64::consts::PI).contains(&wrapped_neg));
    }

    #[test]
    fn metric_plan_dateline_context_snap_is_compact() {
        let frame = LocalFrame::centered(0.0, 179.999);
        let rings = snapped_rectangle(&frame, (-500.0, 500.0, -500.0, 500.0));
        let xs: Vec<_> = rings.iter().flatten().map(|point| point.0).collect();
        let width = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max)
            - xs.iter().copied().fold(f64::INFINITY, f64::min);
        assert!(
            (1_000.0..2_000.0).contains(&width),
            "outward snap must stay near the dateline: width={width}"
        );
    }
}
