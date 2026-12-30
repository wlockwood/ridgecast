use crate::engine::terrain::RasterBounds;

/// Pointy-top axial `(q, r)` hex containing `(lat, lon)` for cells of radius `sf_res` meters,
/// using the supplied meters-per-degree scales. Rounds in cube coordinates (the component with
/// the largest rounding error is re-derived) so every point lands in exactly one cell.
pub fn latlon_to_hex_local(
    lat: f64,
    lon: f64,
    sf_res: f64,
    lat_to_m: f64,
    lon_to_m: f64,
) -> (i32, i32) {
    let x = lon * lon_to_m;
    let y = lat * lat_to_m;
    let q = (3.0f64.sqrt() / 3.0 * x - 1.0 / 3.0 * y) / sf_res;
    let r = (2.0 / 3.0 * y) / sf_res;

    let frac_s = -q - r;
    let mut q_round = q.round();
    let mut r_round = r.round();
    let s_round = frac_s.round();
    let q_diff = (q_round - q).abs();
    let r_diff = (r_round - r).abs();
    let s_diff = (s_round - frac_s).abs();
    if q_diff > r_diff && q_diff > s_diff {
        q_round = -r_round - s_round;
    } else if r_diff > s_diff {
        r_round = -q_round - s_round;
    }
    (q_round as i32, r_round as i32)
}

/// Meters per degree of latitude the global hex grid is defined against.
pub const GRID_LAT_M_PER_DEG: f64 = 111_320.0;

/// Meters per degree of longitude the global hex grid is defined against —
/// `111320 · cos(45°)`.
///
/// This is deliberately one constant rather than `cos(latitude)`. The grid is
/// anchored at (0, 0), so any real site sits on the order of 10^5 cells east of
/// the origin. A longitude scale that varies with latitude therefore slides the
/// whole lattice sideways by *many cells* from one row to the next: at 47° a
/// single row's worth of latitude changes the scale by ~1.3e-5, which against a
/// 9200 km easting is a 117 m shift — more than two cells at 50 m resolution.
/// The grid shears instead of tiling, which is what made coverage hexes land
/// off-center and jitter as a node moved.
///
/// Fixing the scale makes the projection a plain affine map, so the forward and
/// inverse are exact inverses and the lattice tiles everywhere. The cost is
/// that a cell's east-west ground size is `cos(latitude)/cos(45°)` of nominal:
/// within 5% across the mid-latitudes, 1.41x at the equator, 0.71x at 60°.
pub const GRID_LON_M_PER_DEG: f64 = 111_320.0 * std::f64::consts::FRAC_1_SQRT_2;

/// Cell containing a point on the global grid anchored at (0, 0); `sf_res` is the cell radius in
/// meters. See `GRID_LON_M_PER_DEG` for why the longitude scale is fixed.
pub fn latlon_to_hex_global(lat: f64, lon: f64, sf_res: f64) -> (i32, i32) {
    latlon_to_hex_local(lat, lon, sf_res, GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG)
}

/// Exact inverse of [`latlon_to_hex_global`] at the cell's center, as `(lat, lon)` degrees.
pub fn hex_to_latlon_global(q: i32, r: i32, sf_res: f64) -> (f64, f64) {
    let y = sf_res * (1.5 * r as f64);
    let x = sf_res * (3.0f64.sqrt() * q as f64 + 3.0f64.sqrt() / 2.0 * r as f64);
    (y / GRID_LAT_M_PER_DEG, x / GRID_LON_M_PER_DEG)
}

/// The six `(lat, lon)` corners of a cell, pointy-topped, in the same
/// projection the cell coordinates come from.
///
/// Callers must draw cells from this rather than from a hexagon sized in ground
/// meters: the grid's longitude scale is fixed, so a cell's east-west extent in
/// ground meters varies with latitude and a "regular" hexagon leaves gaps or
/// overlaps away from the reference latitude.
pub fn hex_cell_polygon(q: i32, r: i32, sf_res: f64) -> [(f64, f64); 6] {
    let (lat, lon) = hex_to_latlon_global(q, r, sf_res);
    std::array::from_fn(|index| {
        let angle = (60.0 * index as f64 - 30.0).to_radians();
        (
            lat + sf_res * angle.sin() / GRID_LAT_M_PER_DEG,
            lon + sf_res * angle.cos() / GRID_LON_M_PER_DEG,
        )
    })
}

/// How wide a cell is east-west, in ground meters, relative to its nominal
/// size. Screen drawing that sizes a hexagon in ground meters must scale its
/// horizontal radius by this to match [`hex_cell_polygon`].
pub fn hex_ground_x_scale(lat: f64) -> f64 {
    111_320.0 * lat.to_radians().cos().abs().max(0.01) / GRID_LON_M_PER_DEG
}

/// Bounding box of terrain a scan needs: the scan bounds, or just the given `points` when
/// non-empty, padded by `range_m` on every side. Longitude padding widens with latitude (cosine
/// clamped at 0.01, latitude capped at 89 degrees) so high-latitude scans still reach `range_m`.
pub fn required_terrain_bounds(
    scan_bounds: (f64, f64, f64, f64),
    points: Option<&[(f64, f64)]>,
    range_m: f64,
) -> RasterBounds {
    let (mut west, mut south, mut east, mut north) =
        (scan_bounds.0, scan_bounds.1, scan_bounds.2, scan_bounds.3);
    if let Some(points) = points
        && !points.is_empty()
    {
        west = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::INFINITY, f64::min);
        east = points
            .iter()
            .map(|(_, lon)| *lon)
            .fold(f64::NEG_INFINITY, f64::max);
        south = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::INFINITY, f64::min);
        north = points
            .iter()
            .map(|(lat, _)| *lat)
            .fold(f64::NEG_INFINITY, f64::max);
    }
    let latitude_padding = range_m.max(0.0) / 111_320.0;
    let outer_latitude = (south.abs().max(north.abs()) + latitude_padding).min(89.0);
    let longitude_padding =
        range_m.max(0.0) / (111_320.0 * outer_latitude.to_radians().cos().abs().max(0.01));
    RasterBounds {
        west: (west - longitude_padding).clamp(-180.0, 180.0),
        south: (south - latitude_padding).clamp(-90.0, 90.0),
        east: (east + longitude_padding).clamp(-180.0, 180.0),
        north: (north + latitude_padding).clamp(-90.0, 90.0),
    }
}

/// Enumerates the hexagonal grid centers within the given rectangular geographic bounds
/// `(min_lon, min_lat, max_lon, max_lat)`.
///
/// Returns `(lat, lon)` centers inside the bounds, each one an exact cell center of the global
/// lattice (`hex_to_latlon_global`), so `latlon_to_hex_global` maps it back to its own cell and
/// coverage filtering and cluster suppression bin it consistently. Order is deterministic
/// (ascending `q`, then `r`). Empty for non-finite bounds or a non-positive `sf_res`.
pub fn scan_points_for_bounds(bounds: (f64, f64, f64, f64), sf_res: f64) -> Vec<(f64, f64)> {
    if !sf_res.is_finite() || sf_res <= 0.0 {
        return Vec::new();
    }
    let min_lon = bounds.0.min(bounds.2);
    let max_lon = bounds.0.max(bounds.2);
    let min_lat = bounds.1.min(bounds.3);
    let max_lat = bounds.1.max(bounds.3);
    if !min_lon.is_finite() || !min_lat.is_finite() || !max_lon.is_finite() || !max_lat.is_finite()
    {
        return Vec::new();
    }
    let hex_to_latlon = |q: i32, r: i32| -> (f64, f64) { hex_to_latlon_global(q, r, sf_res) };
    let latlon_to_hex =
        |lat: f64, lon: f64| -> (i32, i32) { latlon_to_hex_global(lat, lon, sf_res) };

    // In axial coordinates, q depends on both x and y (q = c1*x - c2*y).
    // An axis-aligned rectangle's extreme q values occur at the off-diagonal
    // corners (min_lon, max_lat) and (max_lon, min_lat). Evaluating all four
    // corners guarantees full coverage of the bounding box without skipping
    // points in the off-diagonal quadrants.
    let c1 = latlon_to_hex(min_lat, min_lon);
    let c2 = latlon_to_hex(min_lat, max_lon);
    let c3 = latlon_to_hex(max_lat, min_lon);
    let c4 = latlon_to_hex(max_lat, max_lon);

    let q_start = c1.0.min(c2.0).min(c3.0).min(c4.0).saturating_sub(1);
    let q_end = c1.0.max(c2.0).max(c3.0).max(c4.0).saturating_add(1);
    let r_start = c1.1.min(c2.1).min(c3.1).min(c4.1).saturating_sub(1);
    let r_end = c1.1.max(c2.1).max(c3.1).max(c4.1).saturating_add(1);
    let longitude_step = 3.0_f64.sqrt() * sf_res / GRID_LON_M_PER_DEG;

    let mut test_points = Vec::new();
    for q in q_start..=q_end {
        // At fixed q, longitude is proportional to q + r/2. Visit only the rows
        // that can fit in this column, especially for tall, narrow scan areas.
        let west_row = (2.0 * (min_lon / longitude_step - f64::from(q))).floor() as i32;
        let east_row = (2.0 * (max_lon / longitude_step - f64::from(q))).ceil() as i32;
        for r in r_start.max(west_row.saturating_sub(1))..=r_end.min(east_row.saturating_add(1)) {
            let (lat, lon) = hex_to_latlon(q, r);
            if lat >= min_lat && lat <= max_lat && lon >= min_lon && lon <= max_lon {
                test_points.push((lat, lon));
            }
        }
    }
    test_points
}

/// Count centers in the same fixed lattice as the scan without allocating the grid.
pub(crate) fn count_scan_points(bounds: (f64, f64, f64, f64), resolution_m: f64) -> u64 {
    let (west, south, east, north) = bounds;
    if ![west, south, east, north, resolution_m]
        .into_iter()
        .all(f64::is_finite)
        || resolution_m <= 0.0
        || west > east
        || south > north
    {
        return 0;
    }
    let latitude_step = 1.5 * resolution_m / GRID_LAT_M_PER_DEG;
    let longitude_step = 3.0_f64.sqrt() * resolution_m / GRID_LON_M_PER_DEG;
    let first_row = ((south / latitude_step).floor() as i32).saturating_sub(1);
    let last_row = ((north / latitude_step).ceil() as i32).saturating_add(1);
    let mut count = 0;
    for row in first_row..=last_row {
        let latitude = hex_to_latlon_global(0, row, resolution_m).0;
        if latitude < south || latitude > north {
            continue;
        }
        let q_min =
            ((west / longitude_step - f64::from(row) / 2.0).floor() as i32).saturating_sub(1);
        let q_max =
            ((east / longitude_step - f64::from(row) / 2.0).ceil() as i32).saturating_add(1);
        // Round outwards, then use the exact coordinate operation the scan uses. The
        // inverse calculation can land an ulp to either side of a boundary center.
        let longitude = |q| hex_to_latlon_global(q, row, resolution_m).1;
        if let Some(min) = (q_min..=q_max).find(|&q| longitude(q) >= west)
            && let Some(max) = (min..=q_max).rfind(|&q| longitude(q) <= east)
        {
            count += (i64::from(max) - i64::from(min) + 1) as u64;
        }
    }
    count
}
