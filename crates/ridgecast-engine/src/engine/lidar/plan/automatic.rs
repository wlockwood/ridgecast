//! Bounded regional-first acquisition routing. Each provider retains its own
//! immutable dependencies and same-survey ground pairing.
use super::*;
use crate::engine::lidar::SurfaceErrorCode;
use crate::engine::lidar::sources::{SourceCatalog, SourceTier};
use geometry::unwrap_lon;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

type FailureKey = (Option<[u8; 32]>, [u64; 6], String);

fn failure_key(request: &PairRequest, source: &str) -> FailureKey {
    let area = [
        request.a.lat,
        request.a.lon,
        request.b.lat,
        request.b.lon,
        request.corridor_half_width_m,
        request.surface_context_m,
    ]
    .map(f64::to_bits);
    (request.catalog_revision, area, source.to_owned())
}

#[derive(Clone, Copy)]
pub(super) enum RoutingPass<'a> {
    Initial,
    /// Freeze every remaining alternative only after actual extraction failed.
    /// A second provider can have healthy metadata and fail during decode too.
    Recovery(&'a [String]),
}
fn failures() -> &'static Mutex<BTreeMap<FailureKey, Instant>> {
    static FAILURES: OnceLock<Mutex<BTreeMap<FailureKey, Instant>>> = OnceLock::new();
    FAILURES.get_or_init(Mutex::default)
}

pub(crate) fn record_failure(request: &PairRequest, acquisition: &str) {
    if request.catalog_source_id.as_deref() != Some(super::super::sources::AUTOMATIC_SOURCE_ID) {
        return;
    }
    let Some((source, _)) = acquisition.split_once("::") else {
        return;
    };
    let mut failures = failures().lock().unwrap_or_else(|e| e.into_inner());
    failures.retain(|_, time| time.elapsed() < Duration::from_secs(300));
    if failures.len() >= 256 {
        failures.clear();
    }
    failures.insert(failure_key(request, source), Instant::now());
}

pub(crate) fn source_label(acquisition: &str) -> String {
    let source = acquisition
        .split_once("::")
        .map_or(acquisition, |(source, _)| source);
    super::super::sources::snapshot()
        .catalog
        .source(source)
        .map_or_else(|| source.to_owned(), |source| source.name.clone())
}

fn cooling_down(request: &PairRequest, source: &str) -> bool {
    failures()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&failure_key(request, source))
        .is_some_and(|time| time.elapsed() < Duration::from_secs(300))
}

pub(super) fn qualified_id(source: &str, survey: &str) -> SurfaceResult<String> {
    let id = format!("{source}::{survey}");
    if id.len() > 1024 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "qualified LiDAR acquisition identity exceeds 1024 bytes",
        ));
    }
    Ok(id)
}

fn usable(plan: &RequestPlan) -> bool {
    plan.acquisitions
        .iter()
        .enumerate()
        .any(|(index, selection)| {
            selection.as_ref().is_ok_and(|selection| {
                selection.is_some()
                    || plan.remote.is_none()
                    || plan
                        .remote_points
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| !plan.dependencies().is_empty())
                    || plan
                        .remote_rasters
                        .get(index)
                        .and_then(Option::as_ref)
                        .is_some_and(|plan| !plan.dependencies().is_empty())
            })
        })
}

fn planning_failed(plan: &RequestPlan) -> bool {
    !plan.coverage.catalog_complete
        || plan.acquisitions.iter().any(Result::is_err)
        || plan
            .remote_points
            .iter()
            .flatten()
            .any(|plan| plan.planning_failures() != 0)
        || plan
            .remote_rasters
            .iter()
            .flatten()
            .any(|plan| plan.planning_failures() != 0)
}

fn planning_failure_needs_area_cooldown(plan: &RequestPlan) -> bool {
    plan.acquisitions.iter().any(|acquisition| {
        acquisition
            .as_ref()
            .is_err_and(|error| error.code != SurfaceErrorCode::ProviderUnavailable)
    }) || plan
        .remote_points
        .iter()
        .flatten()
        .any(|plan| plan.has_planning_failure_outside_outage())
        || plan
            .remote_rasters
            .iter()
            .flatten()
            .any(|plan| plan.has_planning_failure_outside_outage())
}

fn acquisition_healthy_and_usable(plan: &RequestPlan, index: usize) -> bool {
    let Some(Ok(selection)) = plan.acquisitions.get(index) else {
        return false;
    };
    let remote_points_ok = plan
        .remote_points
        .get(index)
        .and_then(Option::as_ref)
        .is_none_or(|p| p.planning_failures() == 0);
    let remote_rasters_ok = plan
        .remote_rasters
        .get(index)
        .and_then(Option::as_ref)
        .is_none_or(|p| p.planning_failures() == 0);
    if !remote_points_ok || !remote_rasters_ok {
        return false;
    }
    selection.as_ref().is_some_and(|ept| !ept.tiles.is_empty())
        || plan.remote.is_none()
        || plan
            .remote_points
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|p| !p.dependencies().is_empty())
        || plan
            .remote_rasters
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|p| !p.dependencies().is_empty())
}

/// A spatial index envelope identifies candidate files but does not prove
/// measured pixels fill that rectangle. Other providers must still be tried.
fn footprint_can_stop_routing(remote: Option<&super::super::remote::Discovery>, id: &str) -> bool {
    !remote.is_some_and(|discovery| {
        discovery
            .assets
            .iter()
            .any(|asset| asset.acquisition_id == id && asset.surface.bbox_is_envelope)
    })
}

fn complete(plan: &RequestPlan, cancel: &AtomicBool) -> SurfaceResult<bool> {
    let boxes: Vec<_> = plan
        .coverage
        .acquisitions
        .iter()
        .enumerate()
        .filter(|(i, _)| acquisition_healthy_and_usable(plan, *i))
        .filter(|(_, acquisition)| {
            footprint_can_stop_routing(plan.remote.as_deref(), &acquisition.id)
        })
        .filter(|(_, acquisition)| acquisition.polygons.is_empty())
        .flat_map(|(_, acquisition)| acquisition.rings.iter())
        .filter_map(|ring| {
            if ring.len() != 5 || ring.first() != ring.last() {
                return None;
            }
            let west = ring.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
            let east = ring.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
            let south = ring.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
            let north = ring.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
            (west < east
                && east - west < 180.0
                && south < north
                && ring.windows(2).all(|edge| {
                    (edge[0].0 == edge[1].0 || edge[0].1 == edge[1].1)
                        && (edge[0].0 == west || edge[0].0 == east)
                        && (edge[0].1 == south || edge[0].1 == north)
                }))
            .then_some([west, south, east, north])
        })
        .take(1025)
        .collect();
    let boxes_bounded = boxes.len() <= 1024;
    let area = super::super::remote::area_bounds(&plan.geometry);
    let split_boxes: Vec<[f64; 4]> = if area.west > area.east {
        vec![
            [area.west, area.south, 180.0, area.north],
            [-180.0, area.south, area.east, area.north],
        ]
    } else {
        vec![[area.west, area.south, area.east, area.north]]
    };
    let mut work = 262_144_usize;
    for split in split_boxes {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        if boxes_bounded && covers_box_checked(&boxes, split, cancel)? {
            continue;
        }
        let mut covered_by_polygon = false;
        for (i, acquisition) in plan.coverage.acquisitions.iter().enumerate() {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            if !acquisition_healthy_and_usable(plan, i) {
                continue;
            }
            if !footprint_can_stop_routing(plan.remote.as_deref(), &acquisition.id) {
                continue;
            }
            if acquisition_covers_box(acquisition, split, &mut work) {
                covered_by_polygon = true;
                break;
            }
        }
        if !covered_by_polygon {
            return Ok(false);
        }
    }
    Ok(true)
}

fn spend_work(work: &mut usize, count: usize) -> bool {
    if let Some(left) = work.checked_sub(count) {
        *work = left;
        true
    } else {
        *work = 0;
        false
    }
}

fn point_in_ring_inclusive(ring: &[(f64, f64)], point: (f64, f64)) -> bool {
    if ring.len() < 4 || ring.first() != ring.last() {
        return false;
    }
    // Keep the survey continuous even if the probe is across the globe.
    let anchor = ring[0].0;
    let (px, py) = (unwrap_lon(point.0, anchor), point.1);
    let mut inside = false;
    for edge in ring.windows(2) {
        let (ax, ay) = (unwrap_lon(edge[0].0, anchor), edge[0].1);
        let (bx, by) = (unwrap_lon(edge[1].0, anchor), edge[1].1);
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

fn ring_contains_ring(prepared: &[(f64, f64)], requested: &[(f64, f64)], work: &mut usize) -> bool {
    if prepared.len() < 4
        || requested.len() < 4
        || prepared.first() != prepared.last()
        || requested.first() != requested.last()
        || !spend_work(work, prepared.len().saturating_mul(requested.len()))
        || !requested
            .iter()
            .all(|&point| point_in_ring_inclusive(prepared, point))
    {
        return false;
    }
    let reference = prepared[0].0;
    let cross = |a: (f64, f64), b: (f64, f64)| a.0 * b.1 - a.1 * b.0;
    let sub = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0, a.1 - b.1);
    for edge in requested.windows(2) {
        let a = (unwrap_lon(edge[0].0, reference), edge[0].1);
        let delta = sub((unwrap_lon(edge[1].0, reference), edge[1].1), a);
        let length2 = delta.0 * delta.0 + delta.1 * delta.1;
        if length2 == 0.0 {
            continue;
        }
        let mut cuts = vec![0.0, 1.0];
        if !spend_work(work, prepared.len()) {
            return false;
        }
        for boundary in prepared.windows(2) {
            let c = (unwrap_lon(boundary[0].0, reference), boundary[0].1);
            let side = sub((unwrap_lon(boundary[1].0, reference), boundary[1].1), c);
            let offset = sub(c, a);
            let denominator = cross(delta, side);
            if denominator != 0.0 {
                let t = cross(offset, side) / denominator;
                let u = cross(offset, delta) / denominator;
                if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                    cuts.push(t);
                }
            } else if cross(offset, delta).abs() <= f64::EPSILON * length2 {
                for point in boundary {
                    let offset = sub((unwrap_lon(point.0, reference), point.1), a);
                    let t = (offset.0 * delta.0 + offset.1 * delta.1) / length2;
                    if (0.0..=1.0).contains(&t) {
                        cuts.push(t);
                    }
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        if !spend_work(work, prepared.len().saturating_mul(cuts.len() - 1)) {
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

fn segments_intersect(a1: (f64, f64), a2: (f64, f64), b1: (f64, f64), b2: (f64, f64)) -> bool {
    let orient = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        (q.0 - p.0) * (r.1 - p.1) - (q.1 - p.1) * (r.0 - p.0)
    };
    let on_box = |p: (f64, f64), q: (f64, f64), r: (f64, f64)| {
        r.0 >= p.0.min(q.0) - 1e-9
            && r.0 <= p.0.max(q.0) + 1e-9
            && r.1 >= p.1.min(q.1) - 1e-9
            && r.1 <= p.1.max(q.1) + 1e-9
    };
    let o1 = orient(a1, a2, b1);
    let o2 = orient(a1, a2, b2);
    let o3 = orient(b1, b2, a1);
    let o4 = orient(b1, b2, a2);
    let eps1 = 1e-9 * (a2.0 - a1.0).hypot(a2.1 - a1.1);
    let eps2 = 1e-9 * (b2.0 - b1.0).hypot(b2.1 - b1.1);
    if ((o1 > eps1 && o2 < -eps1) || (o1 < -eps1 && o2 > eps1))
        && ((o3 > eps2 && o4 < -eps2) || (o3 < -eps2 && o4 > eps2))
    {
        return true;
    }
    (o1.abs() <= eps1 && on_box(a1, a2, b1))
        || (o2.abs() <= eps1 && on_box(a1, a2, b2))
        || (o3.abs() <= eps2 && on_box(b1, b2, a1))
        || (o4.abs() <= eps2 && on_box(b1, b2, a2))
}

fn ring_disjoint_from_box(
    hole: &[(f64, f64)],
    box_area: [f64; 4],
    req_ring: &[(f64, f64)],
    work: &mut usize,
) -> bool {
    if hole.len() < 4 || hole.first() != hole.last() {
        return false;
    }
    if !spend_work(work, hole.len().saturating_mul(req_ring.len())) {
        return false;
    }
    let [w, s, e, n] = box_area;
    let reference = (w + e) * 0.5;
    if hole.iter().any(|&(hx, hy)| {
        let ux = unwrap_lon(hx, reference);
        ux >= w - 1e-9 && ux <= e + 1e-9 && hy >= s - 1e-9 && hy <= n + 1e-9
    }) {
        return false;
    }
    if req_ring[..4]
        .iter()
        .any(|&corner| point_in_ring_inclusive(hole, corner))
    {
        return false;
    }
    for hole_edge in hole.windows(2) {
        let b1 = (unwrap_lon(hole_edge[0].0, reference), hole_edge[0].1);
        let b2 = (unwrap_lon(hole_edge[1].0, reference), hole_edge[1].1);
        for req_edge in req_ring.windows(2) {
            if segments_intersect(req_edge[0], req_edge[1], b1, b2) {
                return false;
            }
        }
    }
    true
}

fn polygon_contains_box(
    exterior: &[(f64, f64)],
    interiors: &[Vec<(f64, f64)>],
    box_area: [f64; 4],
    work: &mut usize,
) -> bool {
    if exterior.len() < 4 || exterior.first() != exterior.last() {
        return false;
    }
    let [w, s, e, n] = box_area;
    if w >= e || s >= n {
        return false;
    }
    let min_lat = exterior.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_lat = exterior
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    if min_lat > s + 1e-9 || max_lat < n - 1e-9 {
        return false;
    }
    let req_ring = [(w, s), (e, s), (e, n), (w, n), (w, s)];
    ring_contains_ring(exterior, &req_ring, work)
        && interiors
            .iter()
            .all(|hole| ring_disjoint_from_box(hole, box_area, &req_ring, work))
}

fn acquisition_covers_box(
    acquisition: &catalog::Acquisition,
    box_area: [f64; 4],
    work: &mut usize,
) -> bool {
    if !acquisition.polygons.is_empty() {
        acquisition
            .polygons
            .iter()
            .any(|poly| polygon_contains_box(&poly.exterior, &poly.interiors, box_area, work))
    } else {
        acquisition
            .rings
            .iter()
            .any(|ring| polygon_contains_box(ring, &[], box_area, work))
    }
}

#[cfg(test)]
fn covers_box(boxes: &[[f64; 4]], area: [f64; 4]) -> bool {
    covers_box_checked(boxes, area, &AtomicBool::new(false)).unwrap()
}

fn covers_box_checked(
    boxes: &[[f64; 4]],
    area: [f64; 4],
    cancel: &AtomicBool,
) -> SurfaceResult<bool> {
    let mut cuts = vec![area[0], area[2]];
    for b in boxes {
        cuts.extend([b[0].clamp(area[0], area[2]), b[2].clamp(area[0], area[2])]);
    }
    cuts.sort_by(f64::total_cmp);
    cuts.dedup();
    for cut in cuts.windows(2) {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        let mut intervals: Vec<_> = boxes
            .iter()
            .filter(|b| b[0] <= cut[0] && b[2] >= cut[1] && b[3] >= area[1] && b[1] <= area[3])
            .map(|b| (b[1], b[3]))
            .collect();
        intervals.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut north = area[1];
        for (south, top) in intervals {
            if south > north {
                return Ok(false);
            }
            north = north.max(top);
            if north >= area[3] {
                break;
            }
        }
        if north < area[3] {
            return Ok(false);
        }
    }
    Ok(!boxes.is_empty())
}

pub(super) fn resolve(
    request: &PairRequest,
    geometry: geometry::RequestGeometry,
    catalog: &SourceCatalog,
    cancel: &Arc<AtomicBool>,
    pass: RoutingPass<'_>,
) -> SurfaceResult<RequestPlan> {
    let bounds = super::super::remote::area_bounds(&geometry);
    let candidates =
        catalog.automatic_candidates([bounds.west, bounds.south, bounds.east, bounds.north]);
    if candidates.len() > 256 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "automatic LiDAR routing exceeds its 256-source allowance",
        ));
    }
    let mut combined = None;
    let mut first_error = None;
    let mut first_failure: Option<SurfaceError> = None;
    let mut incomplete_discovery = false;
    for source in candidates {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        let excluded = match pass {
            RoutingPass::Initial => &[][..],
            RoutingPass::Recovery(ids) => ids,
        };
        if excluded
            .iter()
            .any(|id| id.starts_with(&format!("{}::", source.id)))
        {
            continue;
        }
        if cooling_down(request, &source.id) {
            incomplete_discovery = true;
            continue;
        }
        crate::engine::itm_dsm::set_last_event(format!(
            "Trying {} LiDAR source: {}",
            if catalog.source_tier(source) == SourceTier::Regional {
                "regional"
            } else {
                "national fallback"
            },
            source.name
        ));
        let mut child = request.clone();
        if let Some(provider) = source.native_provider() {
            child.dsm_source = provider;
            child.catalog_source_id = None;
        } else {
            child.catalog_source_id = Some(source.id.clone());
        }
        child.catalog_revision =
            catalog.request_configuration_id(child.dsm_source, child.catalog_source_id.as_deref());
        match RequestPlan::resolve_with_namespace(&child, cancel, Some(&source.id)) {
            Ok(mut plan) if usable(&plan) => {
                if plan.acquisitions.len() > super::super::report::MAX_SOURCE_FAILURES {
                    return Err(SurfaceError::new(
                        SurfaceErrorCode::SurfaceTooLarge,
                        "automatic LiDAR source exceeds the bounded acquisition allowance",
                    ));
                }
                if planning_failed(&plan) {
                    incomplete_discovery = true;
                    if planning_failure_needs_area_cooldown(&plan) {
                        record_failure(request, &format!("{}::planning", source.id));
                    }
                }
                plan.request = request.clone();
                if let Some(combined) = &mut combined {
                    append(combined, plan)?;
                } else {
                    combined = Some(plan);
                }
                if matches!(pass, RoutingPass::Initial)
                    && let Some(combined) = &combined
                    && complete(combined, cancel)?
                {
                    break;
                }
            }
            Ok(plan) => {
                if planning_failed(&plan) {
                    incomplete_discovery = true;
                    if planning_failure_needs_area_cooldown(&plan) {
                        record_failure(request, &format!("{}::planning", source.id));
                    }
                }
                crate::engine::itm_dsm::set_last_event(format!(
                    "{} has no usable planned LiDAR; trying the next source",
                    source.name
                ));
            }
            Err(error)
                if matches!(
                    error.code,
                    SurfaceErrorCode::Canceled
                        | SurfaceErrorCode::DownloadsOffline
                        | SurfaceErrorCode::CacheSerializationFailed
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                if error.code != SurfaceErrorCode::NoAcquisitionCoverage {
                    incomplete_discovery = true;
                    if error.code != SurfaceErrorCode::ProviderUnavailable {
                        record_failure(request, &format!("{}::discovery", source.id));
                    }
                    first_failure.get_or_insert_with(|| error.clone());
                }
                crate::engine::itm_dsm::set_last_event(format!(
                    "{}: {}; trying the next LiDAR source",
                    source.name,
                    error.reason()
                ));
                first_error.get_or_insert(error);
            }
        }
    }
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(SurfaceError::canceled());
    }
    if request.catalog_revision
        != super::super::sources::snapshot()
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref())
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::CatalogUnavailable,
            "LiDAR source configuration changed during automatic routing; recalculate",
        ));
    }
    if let Some(plan) = &mut combined {
        plan.coverage.catalog_complete &= !incomplete_discovery;
    }
    combined.ok_or_else(|| {
        if incomplete_discovery {
            first_failure.unwrap_or_else(|| {
                SurfaceError::new(
                    SurfaceErrorCode::CatalogUnavailable,
                    "Automatic LiDAR discovery was incomplete; retry when sources recover",
                )
            })
        } else {
            first_error.unwrap_or_else(|| {
                SurfaceError::new(
                    SurfaceErrorCode::NoAcquisitionCoverage,
                    "No enabled regional or national LiDAR source covers this area",
                )
            })
        }
    })
}

/// Resolve unused providers only after an actual transfer or decode failure.
/// The compiler may make this transition once per request; initial frozen
/// dependencies remain intact and fallback dependencies are frozen separately.
pub(crate) fn fallback(
    original: &RequestPlan,
    cancel: &Arc<AtomicBool>,
) -> SurfaceResult<RequestPlan> {
    let snapshot = super::super::sources::snapshot();
    let next = resolve(
        &original.request,
        original.geometry.clone(),
        &snapshot.catalog,
        cancel,
        RoutingPass::Recovery(&original.coverage.ids()),
    )?;
    let mut combined = original.clone();
    append(&mut combined, next)?;
    Ok(combined)
}

pub(crate) fn append(combined: &mut RequestPlan, mut next: RequestPlan) -> SurfaceResult<()> {
    let old_count = combined.acquisitions.len();
    let new_count = next.acquisitions.len();
    if old_count.saturating_add(new_count) > super::super::report::MAX_SOURCE_FAILURES {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "automatic LiDAR routing exceeds the bounded acquisition allowance",
        ));
    }
    let retained = combined
        .retained_bytes()
        .checked_add(next.retained_bytes())
        .and_then(|bytes| bytes.checked_mul(2))
        .ok_or_else(|| {
            SurfaceError::new(
                SurfaceErrorCode::SurfaceTooLarge,
                "automatic LiDAR metadata size overflow",
            )
        })?;
    surface::memory::admit_bytes(retained)?;
    combined.remote_points.resize(old_count, None);
    combined.remote_rasters.resize(old_count, None);
    next.remote_points.resize(new_count, None);
    next.remote_rasters.resize(new_count, None);
    combined.remote_points.append(&mut next.remote_points);
    combined.remote_rasters.append(&mut next.remote_rasters);
    combined.acquisitions.append(&mut next.acquisitions);
    combined
        .coverage
        .acquisitions
        .append(&mut next.coverage.acquisitions);
    combined.coverage.catalog_complete &= next.coverage.catalog_complete;
    combined.coverage.covered_fraction = catalog::evaluate_coverage(
        &combined.request,
        &combined.geometry.frame,
        combined.coverage.acquisitions.clone(),
    )
    .covered_fraction;
    if let Some(remote) = next.remote {
        if let Some(existing) = &mut combined.remote {
            let existing = Arc::make_mut(existing);
            existing.assets.extend(remote.assets.iter().cloned());
            existing.complete &= remote.complete;
            existing.notes.extend(
                remote
                    .notes
                    .iter()
                    .take(16_usize.saturating_sub(existing.notes.len()))
                    .cloned(),
            );
        } else {
            combined.remote = Some(remote);
        }
    }
    surface::memory::admit_bytes(combined.retained_bytes())?;
    Ok(())
}

/// Remove metadata and dependencies for providers whose numerical inputs were
/// never consumed after an earlier provider supplied complete measured coverage.
pub(crate) fn executed_prefix(original: &RequestPlan, count: usize) -> SurfaceResult<RequestPlan> {
    let retained = original.retained_bytes().checked_mul(2).ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceTooLarge,
            "LiDAR receipt size overflow",
        )
    })?;
    surface::memory::admit_bytes(retained)?;
    let mut prefix = original.clone();
    prefix.coverage.acquisitions.truncate(count);
    prefix.acquisitions.truncate(count);
    prefix.remote_points.truncate(count);
    prefix.remote_rasters.truncate(count);
    prefix.coverage.covered_fraction = catalog::evaluate_coverage(
        &prefix.request,
        &prefix.geometry.frame,
        prefix.coverage.acquisitions.clone(),
    )
    .covered_fraction;
    let used: HashSet<_> = prefix
        .coverage
        .acquisitions
        .iter()
        .map(|a| a.id.as_str())
        .collect();
    if let Some(remote) = &mut prefix.remote {
        let remote = Arc::make_mut(remote);
        remote
            .assets
            .retain(|asset| used.contains(asset.acquisition_id.as_str()));
        if remote.assets.is_empty() {
            prefix.remote = None;
        }
    }
    Ok(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lidar::{Terminal, sources};
    use crate::engine::propagation::DsmSource;

    #[test]
    fn unverified_index_envelope_cannot_stop_fallback_routing() {
        use crate::engine::lidar::remote::{AssetKind, AssetSpec, Discovery, RemoteAsset};
        let mut surface = AssetSpec::new("https://example.test/surface.tif");
        surface.bbox_is_envelope = true;
        let discovery = Discovery {
            assets: vec![RemoteAsset {
                id: "mosaic".into(),
                acquisition_id: "wales::mosaic".into(),
                year: 2023,
                kind: AssetKind::RasterPair,
                surface,
                ground: None,
                bbox: Some([-6., 51., -2., 54.]),
            }],
            complete: true,
            notes: Vec::new(),
        };
        assert!(!footprint_can_stop_routing(
            Some(&discovery),
            "wales::mosaic"
        ));
        assert!(footprint_can_stop_routing(
            Some(&discovery),
            "other::survey"
        ));
        assert!(footprint_can_stop_routing(None, "legacy"));
    }

    #[test]
    #[ignore = "requires public CanElevation ArcGIS, STAC and COG/COPC range reads"]
    fn live_canada_automatic_routing_retains_both_overlapping_sources() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let catalog = SourceCatalog::parse(include_str!(concat!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        let mut point = catalog
            .source("canada-canelevation-point-cloud")
            .unwrap()
            .clone();
        let mut raster = catalog
            .source("canada-canelevation-hrdem-lidar")
            .unwrap()
            .clone();
        point.routing_order = 0;
        raster.routing_order = 1;
        let _catalog = install(vec![point, raster]);
        let mut req = request();
        req.a.lat = 43.2125;
        req.a.lon = -79.985;
        req.b.lat = 43.21255;
        req.b.lon = -79.985;
        req.distance_m = 5.6;
        req.dsm_resolution_m = 2.;
        let plan = RequestPlan::resolve(&req, &Arc::new(AtomicBool::new(false))).unwrap();
        let remote = plan
            .remote
            .as_ref()
            .expect("automatic plan has remote assets");
        assert!(remote.assets.iter().any(|asset| {
            asset
                .acquisition_id
                .starts_with("canada-canelevation-point-cloud::")
        }));
        assert!(remote.assets.iter().any(|asset| {
            asset
                .acquisition_id
                .starts_with("canada-canelevation-hrdem-lidar::")
        }));
        assert!(
            remote
                .assets
                .iter()
                .all(|asset| asset.surface.bbox_is_envelope)
        );
        assert!(plan.remote_points.iter().any(Option::is_some));
        assert!(plan.remote_rasters.iter().any(Option::is_some));
    }

    fn request() -> PairRequest {
        let terminal = |id: &str, lon| Terminal {
            node_id: id.into(),
            name: id.into(),
            lat: 0.0,
            lon,
            height_agl_m: 20.0,
        };
        PairRequest {
            label: "automatic fixture".into(),
            a: terminal("a", 0.0),
            b: terminal("b", 0.0002),
            distance_m: 22.3,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: Some(sources::AUTOMATIC_SOURCE_ID.into()),
            catalog_revision: None,
            corridor_spans: vec![(0.0, 1.0)],
            corridor_half_width_m: 2.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 1.0,
            surface_footprints_only: false,
            clutter_footprints: Vec::new(),
        }
    }

    fn source(id: &str, tier: SourceTier, bbox: Option<[f64; 4]>) -> sources::LidarSource {
        let catalog = SourceCatalog::parse(include_str!(concat!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        let mut source = catalog.source("microsoft-3dep-copc").unwrap().clone();
        source.id = id.into();
        source.name = id.into();
        source.tier = Some(tier);
        source.coverage.bbox = bbox;
        source.coverage.regions.clear();
        source.discovery.r#type = "http_directory".into();
        source.discovery.url = format!("http://127.0.0.1:9/{id}/ept.json");
        source.discovery.parameters.clear();
        source.discovery.collections.clear();
        source.integration.status = "adapter_required".into();
        source.integration.adapter = None;
        source.quality.vertical_units = "meter".into();
        source.quality.horizontal_crs = "EPSG:4326".into();
        source.delivery.mirrors.clear();
        source.access.token_url = None;
        source.ground.matching_source_id = None;
        source
    }

    fn install(sources: Vec<sources::LidarSource>) -> sources::TestCatalogRestore {
        let mut catalog = SourceCatalog::parse(include_str!(concat!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        catalog.default_source_id = sources[0].id.clone();
        catalog.sources = sources;
        catalog.states.clear();
        sources::TestCatalogRestore::replace(catalog)
    }

    fn header(id: &str, span: u32) {
        let base = format!("http://127.0.0.1:9/{id}/");
        let path = cache::dataset_document_path(&base, "ept").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            path,
            serde_json::to_vec(&serde_json::json!({
                "bounds":[-0.01,-0.01,0.0,0.01,0.01,0.02], "span":span,
                "points":2, "srs":{"horizontal":"4326"}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            cache::dataset_document_path(&base, "0-0-0-0").unwrap(),
            br#"{"0-0-0-0":2}"#,
        )
        .unwrap();
    }

    #[test]
    fn healthy_regional_coverage_leaves_national_dependencies_unresolved() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let bbox = Some([-0.01, -0.01, 0.01, 0.01]);
        let _catalog = install(vec![
            source("healthy-region", SourceTier::Regional, bbox),
            source("unused-national", SourceTier::National, bbox),
        ]);
        header("healthy-region", 128);
        let plan = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(plan.coverage.ids(), vec!["healthy-region::healthy-region"]);
        assert_eq!(
            plan.remote.as_ref().unwrap().assets[0].surface.url,
            "http://127.0.0.1:9/healthy-region/ept.json"
        );
        assert_eq!(
            plan.request.catalog_source_id.as_deref(),
            Some(sources::AUTOMATIC_SOURCE_ID)
        );
        assert!(plan.request.catalog_revision.is_some());
    }

    #[test]
    fn invalid_regional_metadata_uses_national_frozen_inputs() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let bbox = Some([-0.01, -0.01, 0.01, 0.01]);
        let _catalog = install(vec![
            source("broken-region", SourceTier::Regional, bbox),
            source("working-national", SourceTier::National, bbox),
        ]);
        header("broken-region", 0);
        header("working-national", 128);
        let plan = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(
            plan.coverage.ids(),
            vec!["working-national::working-national"]
        );
        assert_eq!(plan.remote_points.len(), 1);
        assert!(plan.remote_points[0].is_some());
        // A repeated calculation leaves a provider with bad metadata cooling
        // down instead of repeatedly walking or downloading its broken input.
        header("broken-region", 128);
        let repeated = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(
            repeated.coverage.ids(),
            vec!["working-national::working-national"]
        );
    }

    #[test]
    fn empty_regional_coverage_does_not_cool_down_the_provider_for_other_areas() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let bounds = Some([-0.01, -0.01, 0.01, 0.01]);
        let _catalog = install(vec![
            source("empty-region", SourceTier::Regional, bounds),
            source("empty-fallback-national", SourceTier::National, bounds),
        ]);
        header("empty-region", 128);
        header("empty-fallback-national", 128);
        let hierarchy =
            cache::dataset_document_path("http://127.0.0.1:9/empty-region/", "0-0-0-0").unwrap();
        std::fs::write(hierarchy, br#"{"0-0-0-0":0}"#).unwrap();
        let first = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(
            first.coverage.ids(),
            vec!["empty-fallback-national::empty-fallback-national"]
        );
        header("empty-region", 128);
        let second = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(second.coverage.ids(), vec!["empty-region::empty-region"]);
    }

    #[test]
    fn subprobe_gaps_require_national_coverage() {
        assert!(!covers_box(
            &[[0.0, 0.0, 0.49, 1.0], [0.51, 0.0, 1.0, 1.0]],
            [0.0, 0.0, 1.0, 1.0]
        ));
        assert!(covers_box(
            &[[0.0, 0.0, 0.5, 1.0], [0.5, 0.0, 1.0, 1.0]],
            [0.0, 0.0, 1.0, 1.0]
        ));
        assert!(!covers_box(&[], [0.0, 0.0, 1.0, 1.0]));
    }

    #[test]
    fn partial_regional_inputs_precede_national_inputs_without_rewriting_urls() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let _catalog = install(vec![
            source(
                "partial-region",
                SourceTier::Regional,
                Some([-0.01, -0.01, 0.0001, 0.01]),
            ),
            source(
                "full-national",
                SourceTier::National,
                Some([-0.01, -0.01, 0.01, 0.01]),
            ),
        ]);
        header("partial-region", 128);
        header("full-national", 128);
        let plan = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(
            plan.coverage.acquisitions[0].id,
            "partial-region::partial-region"
        );
        assert_eq!(
            plan.coverage.acquisitions[1].id,
            "full-national::full-national"
        );
        assert_eq!(plan.remote_points.len(), 2);
        assert_eq!(
            plan.remote.as_ref().unwrap().assets[1].surface.url,
            "http://127.0.0.1:9/full-national/ept.json"
        );
        assert_eq!(plan.coverage.covered_fraction, 1.0);
    }

    #[test]
    fn incomplete_discovery_is_not_masked_as_no_acquisition_coverage() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let bounds = Some([-0.01, -0.01, 0.01, 0.01]);
        let _catalog = install(vec![
            source("uncovered-region", SourceTier::Regional, bounds),
            source("broken-national", SourceTier::National, bounds),
        ]);
        header("uncovered-region", 128);
        let empty_hierarchy =
            cache::dataset_document_path("http://127.0.0.1:9/uncovered-region/", "0-0-0-0")
                .unwrap();
        std::fs::write(empty_hierarchy, br#"{"0-0-0-0":0}"#).unwrap();
        header("broken-national", 0);

        let first = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false)))
            .expect_err("broken fallback source must fail discovery");
        assert_ne!(
            first.code,
            SurfaceErrorCode::NoAcquisitionCoverage,
            "incomplete discovery must not be masked by earlier NoAcquisitionCoverage: {first}"
        );

        let second = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false)))
            .expect_err("cooling-down source must keep discovery incomplete");
        assert_ne!(
            second.code,
            SurfaceErrorCode::NoAcquisitionCoverage,
            "cooling-down provider must not produce NoAcquisitionCoverage: {second}"
        );
    }

    #[test]
    fn oversized_regional_provider_falls_through_to_national() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let bbox = Some([-0.01, -0.01, 0.01, 0.01]);

        let mut oversized_region = source("oversized-region", SourceTier::Regional, bbox);
        // More than 16 delivery mirrors triggers SurfaceTooLarge in RequestPlan::resolve
        // without aborting automatic routing to subsequent sources.
        oversized_region.delivery.mirrors = (0..17)
            .map(|i| sources::SourceMirror {
                id: format!("m-{i}"),
                label: format!("Mirror {i}"),
                url_template: "{url}".into(),
                enabled: true,
            })
            .collect();
        let working_national = source("working-national", SourceTier::National, bbox);
        let _catalog = install(vec![oversized_region, working_national]);
        header("oversized-region", 128);
        header("working-national", 128);

        let plan = RequestPlan::resolve(&request(), &Arc::new(AtomicBool::new(false)))
            .expect("SurfaceTooLarge on one regional provider must fall through");
        assert_eq!(
            plan.coverage.ids(),
            vec!["working-national::working-national"]
        );
        assert!(!plan.coverage.catalog_complete);
    }

    #[test]
    fn dateline_survey_covers_only_requests_on_its_side_of_the_globe() {
        let survey = [
            (179.0, -2.0),
            (-179.0, -2.0),
            (-179.0, 2.0),
            (179.0, 2.0),
            (179.0, -2.0),
        ];
        let mut work = 262_144;
        assert!(!polygon_contains_box(
            &survey,
            &[],
            [-0.5, -1.0, 0.5, 1.0],
            &mut work,
        ));
        for bounds in [[179.5, -1.0, 180.0, 1.0], [-180.0, -1.0, -179.5, 1.0]] {
            assert!(polygon_contains_box(&survey, &[], bounds, &mut work));
        }
    }

    #[test]
    fn complete_accepts_nonrectangular_polygon_and_rejects_hole_or_concavity() {
        let mut work = 262_144;
        let box_area = [0.0, 0.0, 1.0, 1.0];
        let hex_exterior = vec![
            (-1.0, 0.5),
            (0.0, -1.0),
            (1.5, -0.5),
            (2.0, 0.5),
            (1.5, 1.5),
            (0.0, 2.0),
            (-1.0, 0.5),
        ];
        assert!(polygon_contains_box(
            &hex_exterior,
            &[],
            box_area,
            &mut work
        ));

        let inner_hole = vec![
            (0.25, 0.25),
            (0.75, 0.25),
            (0.75, 0.75),
            (0.25, 0.75),
            (0.25, 0.25),
        ];
        assert!(!polygon_contains_box(
            &hex_exterior,
            &[inner_hole],
            box_area,
            &mut work
        ));

        let concave_exterior = vec![
            (-0.5, -0.5),
            (0.5, 0.25),
            (1.5, -0.5),
            (1.5, 1.5),
            (-0.5, 1.5),
            (-0.5, -0.5),
        ];
        assert!(!polygon_contains_box(
            &concave_exterior,
            &[],
            box_area,
            &mut work
        ));
    }

    #[test]
    fn nonrectangular_polygon_coverage_stops_before_later_national_sources() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let broken_second = source(
            "broken-second-national",
            SourceTier::National,
            Some([-1.0, -1.0, 1.0, 1.0]),
        );
        let mut usgs_like = source(
            "usgs-like",
            SourceTier::National,
            Some([-1.0, -1.0, 1.0, 1.0]),
        );
        usgs_like.id = "usgs-3dep-ept".into();
        usgs_like.discovery.r#type = "ept_catalog".into();
        usgs_like.discovery.url =
            "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson"
                .into();
        usgs_like.integration.adapter = Some("usgs_ept".into());
        usgs_like.integration.status = "native".into();

        let _catalog = install(vec![usgs_like, broken_second]);
        let req = request();
        let ept_url = "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/Poly_2024/ept.json";
        let polygon_ring = vec![
            (-0.5, 0.0),
            (0.0, -0.5),
            (0.5, -0.5),
            (0.8, 0.0),
            (0.5, 0.5),
            (-0.5, 0.5),
            (-0.5, 0.0),
        ];
        let cat_key = cache::catalog_key_for_discovery_url(
            &PairRequest {
                catalog_source_id: None,
                catalog_revision: None,
                ..req.clone()
            },
            "https://raw.githubusercontent.com/hobuinc/usgs-lidar/master/boundaries/resources.geojson",
        );
        cache::store_catalog(
            &cat_key,
            &cache::CatalogEntry {
                acquisitions: vec![catalog::Acquisition {
                    id: "Poly_2024".into(),
                    year: 2024,
                    ept_url: ept_url.into(),
                    source: DsmSource::Usgs3dep,
                    rings: vec![polygon_ring.clone()],
                    polygons: vec![catalog::AcquisitionPolygon {
                        exterior: polygon_ring,
                        interiors: Vec::new(),
                    }],
                    point_count: Some(2),
                }],
                complete: true,
            },
        );
        let ept_doc = cache::dataset_document_path(
            "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/Poly_2024/",
            "ept",
        )
        .unwrap();
        std::fs::create_dir_all(ept_doc.parent().unwrap()).unwrap();
        std::fs::write(
            &ept_doc,
            serde_json::to_vec(&serde_json::json!({
                "bounds": [-0.5, -0.5, 0.0, 0.8, 0.5, 100.0],
                "span": 128,
                "points": 2,
                "srs": {"horizontal": "4326"}
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::write(
            cache::dataset_document_path(
                "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/Poly_2024/",
                "0-0-0-0",
            )
            .unwrap(),
            br#"{"0-0-0-0": 2}"#,
        )
        .unwrap();

        let plan = RequestPlan::resolve(&req, &Arc::new(AtomicBool::new(false))).expect(
            "complete polygonal coverage must stop before querying unreachable later sources",
        );
        assert_eq!(plan.coverage.ids(), vec!["usgs-3dep-ept::Poly_2024"]);
        assert!(plan.coverage.catalog_complete);
    }
}
