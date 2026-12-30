//! Geographic bounds and footprint containment for cached surfaces.

use super::overlay::GeoBounds;
use crate::engine::lidar::geometry;

pub(super) fn ring_to_wgs84(ring: &[(f64, f64)], frame: &geometry::LocalFrame) -> Vec<(f64, f64)> {
    ring.iter()
        .map(|(x, y)| {
            let (lat, lon) = frame.inverse(*x, *y);
            (lon, lat)
        })
        .collect()
}

pub(super) fn geo_bounds_area(bounds: GeoBounds) -> f64 {
    bounds.longitude_width() * (bounds.north - bounds.south).abs()
}

/// Even-odd point-in-polygon on a closed `(lon, lat)` ring; points on the boundary (within 1e-9
/// degrees) count as inside. Rings need at least four points (three plus the closing one).
pub(super) fn point_in_ring_inclusive(ring: &[(f64, f64)], point: (f64, f64)) -> bool {
    if ring.len() < 4 {
        return false;
    }
    // Shift each ring longitude to within 180 degrees of the point so antimeridian rings work.
    let unwrap_lon = |lon: f64| point.0 + (lon - point.0 + 540.0).rem_euclid(360.0) - 180.0;
    let (px, py) = point;
    let mut inside = false;
    for edge in ring.windows(2) {
        let (ax, ay) = (unwrap_lon(edge[0].0), edge[0].1);
        let (bx, by) = (unwrap_lon(edge[1].0), edge[1].1);
        let cross = (px - ax) * (by - ay) - (py - ay) * (bx - ax);
        let on_segment = cross.abs() <= 1e-9 * (bx - ax).hypot(by - ay)
            && px >= ax.min(bx) - 1e-9
            && px <= ax.max(bx) + 1e-9
            && py >= ay.min(by) - 1e-9
            && py <= ay.max(by) + 1e-9;
        if on_segment {
            return true;
        }
        if (ay > py) != (by > py) {
            let intersection_x = (bx - ax) * (py - ay) / (by - ay) + ax;
            if px < intersection_x {
                inside = !inside;
            }
        }
    }
    inside
}

/// Persist the full footprint only for multi-part products, preserving existing
/// single-ring selection identities and manifest compatibility.
pub(super) fn multipart_coverage(
    rings: &[Vec<(f64, f64)>],
    frame: &geometry::LocalFrame,
) -> Vec<Vec<(f64, f64)>> {
    if rings.len() > 1 {
        rings
            .iter()
            .map(|ring| ring_to_wgs84(ring, frame))
            .collect()
    } else {
        Vec::new()
    }
}

/// Each requested polygon must fit one known prepared polygon. Bounding boxes
/// and vertices alone cannot prove coverage across gaps or concave boundaries.
/// This deliberately makes no claim about unions of separate partial products.
pub(super) fn coverage_contains(
    first: &[(f64, f64)],
    all: &[Vec<(f64, f64)>],
    requested: &[Vec<(f64, f64)>],
) -> bool {
    // Includes every point-in-ring edge visit as well as intersection work.
    // Complex imported footprints fail closed and retain exact-key reuse.
    let mut work = 65_536_usize;
    !requested.is_empty()
        && requested.iter().all(|ring| {
            if all.is_empty() {
                ring_contains_ring(first, ring, &mut work)
            } else {
                all.iter()
                    .any(|prepared| ring_contains_ring(prepared, ring, &mut work))
            }
        })
}

fn ring_contains_ring(prepared: &[(f64, f64)], requested: &[(f64, f64)], work: &mut usize) -> bool {
    let spend = |work: &mut usize, count: usize| {
        if let Some(left) = work.checked_sub(count) {
            *work = left;
            true
        } else {
            *work = 0;
            false
        }
    };
    if prepared.len() < 4
        || requested.len() < 4
        || prepared.first() != prepared.last()
        || requested.first() != requested.last()
        || !spend(work, prepared.len().saturating_mul(requested.len()))
        || !requested
            .iter()
            .all(|&point| point_in_ring_inclusive(prepared, point))
    {
        return false;
    }
    // Split each requested edge at every prepared boundary crossing and test
    // every open interval. This also catches exits through concave vertices,
    // where a proper-crossing-only test would miss an uncovered interval.
    let reference = requested[0].0;
    let unwrap = |p: (f64, f64)| {
        (
            reference + (p.0 - reference + 540.0).rem_euclid(360.0) - 180.0,
            p.1,
        )
    };
    let cross = |a: (f64, f64), b: (f64, f64)| a.0 * b.1 - a.1 * b.0;
    let sub = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0, a.1 - b.1);
    for edge in requested.windows(2) {
        let a = unwrap(edge[0]);
        let delta = sub(unwrap(edge[1]), a);
        let length2 = delta.0 * delta.0 + delta.1 * delta.1;
        if length2 == 0.0 {
            continue;
        }
        let mut cuts = vec![0.0, 1.0];
        if !spend(work, prepared.len()) {
            return false;
        }
        for boundary in prepared.windows(2) {
            let c = unwrap(boundary[0]);
            let side = sub(unwrap(boundary[1]), c);
            let offset = sub(c, a);
            let denominator = cross(delta, side);
            if denominator != 0.0 {
                let t = cross(offset, side) / denominator;
                let u = cross(offset, delta) / denominator;
                if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                    cuts.push(t);
                }
            } else if cross(offset, delta).abs() <= f64::EPSILON * length2 {
                // Collinear boundary ends are cuts too.
                for point in boundary {
                    let offset = sub(unwrap(*point), a);
                    let t = (offset.0 * delta.0 + offset.1 * delta.1) / length2;
                    if (0.0..=1.0).contains(&t) {
                        cuts.push(t);
                    }
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        if !spend(work, prepared.len().saturating_mul(cuts.len() - 1)) {
            return false;
        }
        if cuts.windows(2).any(|range| {
            let t = (range[0] + range[1]) * 0.5;
            !point_in_ring_inclusive(prepared, (a.0 + t * delta.0, a.1 + t * delta.1))
        }) {
            return false;
        }
    }
    true
}
pub(super) fn bounds_for_rings(
    rings: &[Vec<(f64, f64)>],
    frame: &geometry::LocalFrame,
) -> Option<GeoBounds> {
    frame.validate().ok()?;
    if rings.iter().all(Vec::is_empty) {
        return None;
    }
    let b = geometry::geographic_bounds(frame, rings.iter().flatten().copied());
    Some(GeoBounds {
        west: b.west,
        east: b.east,
        south: b.south,
        north: b.north,
    })
}

/// Fallback bounds for manifests that did not store them, from the raster corner cells.
pub(super) fn bounds_for_rasters(
    rasters: &[geometry::ObstructionRaster],
    frame: &geometry::LocalFrame,
) -> Option<GeoBounds> {
    let mut rings = Vec::new();
    for raster in rasters {
        if raster.width == 0 || raster.height == 0 {
            continue;
        }
        let (west, north) = raster.position(0, 0);
        let (east, south) = raster.position(raster.width - 1, raster.height - 1);
        rings.push(vec![
            (west, north),
            (east, north),
            (east, south),
            (west, south),
        ]);
    }
    bounds_for_rings(&rings, frame)
}
