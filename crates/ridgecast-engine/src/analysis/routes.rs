//! Intersect imported straight lines in the affine global grid. Measure the
//! resulting pieces on the ground, never in the fixed 45-degree grid scale.
use super::{
    evidence::ServiceDomain,
    jobs::{AnalysisError, CancellationToken},
    route_input::StudyRoute,
};
use crate::engine::{
    site_finder::{GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG, hex_cell_polygon, latlon_to_hex_global},
    terrain::haversine_distance_m,
};
use serde::Serialize;
use std::collections::HashMap;

const MAX_POINTS: usize = 100_000;
const MAX_CANDIDATES: usize = 2_000_000;
const MAX_SPANS: usize = 32_768;
const TOLERANCE_M: f64 = 1e-7;
type Point = (f64, f64);
type Cell = (i32, i32);

#[derive(Debug, PartialEq, Eq, Copy, Clone, Serialize)]
pub enum RouteStatus {
    Served,
    Failed,
    Missing,
    Outside,
}

#[derive(Debug, Copy, Clone, Serialize)]
pub struct Position {
    pub route_m: f64,
    pub segment_m: f64,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Debug, Serialize)]
pub struct CellSpan {
    pub cell: Option<Cell>,
    pub start: Position,
    pub end: Position,
}

#[derive(Debug, Serialize)]
pub struct RouteInterval {
    /// One-based source segment number, including empty segments.
    pub segment: usize,
    pub start: Position,
    pub end: Position,
    pub status: RouteStatus,
    /// Split at cell boundaries, original turns and the date line.
    pub spans: Vec<CellSpan>,
}

#[derive(Debug, Default, Serialize)]
pub struct RouteReport {
    pub schema: u8,
    pub total_m: f64,
    pub served_m: f64,
    pub failed_m: f64,
    pub missing_m: f64,
    pub outside_m: f64,
    pub longest_gap_m: Option<f64>,
    pub gap_start_m: Option<f64>,
    pub longest_gap_index: Option<usize>,
    pub intervals: Vec<RouteInterval>,
}

fn invalid(text: &str) -> AnalysisError {
    AnalysisError::InvalidInput(text.into())
}
fn limit() -> AnalysisError {
    invalid("Route study exceeds its limit. Choose a shorter segment or use a coarser grid.")
}

fn lerp(a: Point, b: Point, t: f64) -> Point {
    if t == 1. {
        return b;
    }
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

fn scaled_distance(a: Point, b: Point) -> f64 {
    ((b.0 - a.0) * GRID_LAT_M_PER_DEG).hypot((b.1 - a.1) * GRID_LON_M_PER_DEG)
}

/// Never look up an unwrapped longitude. Splitting here does not break a run.
fn legs(a: Point, b: Point) -> impl Iterator<Item = (Point, Point)> {
    let mut parts = [(a, b), (b, b)];
    let delta = b.1 - a.1;
    if a.1.abs() == 180. && b.1.abs() == 180. {
        // Both signs denote the same meridian. An edge along the seam must
        // use one side consistently, including when traversed in reverse.
        parts[0] = ((a.0, -180.), (b.0, -180.));
    } else if delta.abs() > 180. {
        let edge = 180. * a.1.signum();
        let dx = delta + 2. * edge;
        let lat = lerp(a, b, (edge - a.1) / dx).0;
        parts = [(a, (lat, edge)), ((lat, -edge), b)];
    }
    parts.into_iter().filter(|(x, y)| x != y)
}

// Clip a subleg against the six CCW half-planes. Snap near-zero signed
// distances so the same shared vertex cannot create a sliver on reversal.
fn clip(a: Point, b: Point, cell: Cell, radius: f64) -> Option<(f64, f64)> {
    let polygon = hex_cell_polygon(cell.0, cell.1, radius);
    let (mut low, mut high) = (0_f64, 1_f64);
    for i in 0..6 {
        let p = polygon[i];
        let q = polygon[(i + 1) % 6];
        let side = |v: Point| {
            let d = ((q.1 - p.1) * (v.0 - p.0) - (q.0 - p.0) * (v.1 - p.1))
                * GRID_LAT_M_PER_DEG
                * GRID_LON_M_PER_DEG
                / radius;
            if d.abs() < TOLERANCE_M { 0. } else { d }
        };
        let (s, t) = (side(a), side(b));
        if s < 0. && t < 0. {
            return None;
        }
        if s < 0. {
            low = low.max(s / (s - t));
        }
        if t < 0. {
            high = high.min(s / (s - t));
        }
    }
    (low < high).then_some((low, high))
}

struct Traversal {
    report: RouteReport,
    segment: usize,
    offset: f64,
    spans: usize,
}

impl Traversal {
    fn append(
        &mut self,
        a: Point,
        b: Point,
        status: RouteStatus,
        cell: Option<Cell>,
        same_leg: bool,
    ) -> Result<(), AnalysisError> {
        let length = haversine_distance_m(a.0, a.1, b.0, b.1);
        if length == 0. {
            return Ok(());
        }
        let position = |route_m, point: Point| Position {
            route_m,
            segment_m: route_m - self.offset,
            lat: point.0,
            lon: point.1,
        };
        let r = &mut self.report;
        let start = position(r.total_m, a);
        r.total_m += length;
        let end = position(r.total_m, b);
        match status {
            RouteStatus::Served => r.served_m += length,
            RouteStatus::Failed => r.failed_m += length,
            RouteStatus::Missing => r.missing_m += length,
            RouteStatus::Outside => r.outside_m += length,
        }
        if r.intervals
            .last()
            .is_none_or(|prev| prev.segment != self.segment || prev.status != status)
        {
            r.intervals.push(RouteInterval {
                segment: self.segment,
                start,
                end,
                status,
                spans: vec![],
            });
        }
        let index = r.intervals.len() - 1;
        let interval = &mut r.intervals[index];
        interval.end = end;
        if same_leg
            && let Some(prev) = interval.spans.last_mut()
            && prev.cell == cell
        {
            prev.end = end;
        } else {
            if self.spans >= MAX_SPANS {
                return Err(limit());
            }
            self.spans += 1;
            interval.spans.push(CellSpan { cell, start, end });
        }
        let distance = end.route_m - interval.start.route_m;
        if status == RouteStatus::Failed && r.longest_gap_m.is_none_or(|old| distance > old) {
            r.longest_gap_index = Some(index);
            r.longest_gap_m = Some(distance);
            r.gap_start_m = Some(interval.start.route_m);
        }
        Ok(())
    }
}

/// A subleg at most one radius long lies within 1.5 radii of the
/// midpoint's cell centre. Second-ring centres are at least 3 radii away.
/// Testing seven cells therefore finds even arbitrarily short corner cuts.
fn traverse(
    walk: &mut Traversal,
    leg: (Point, Point),
    radius: f64,
    index: &HashMap<Cell, RouteStatus>,
    cancel: &CancellationToken,
) -> Result<(), AnalysisError> {
    let (from, to) = leg;
    let steps = (scaled_distance(from, to) / radius).ceil() as usize;
    let mut same_leg = false;
    let mut cuts = Vec::with_capacity(16);
    let mut hits = Vec::with_capacity(7);
    for step in 0..steps {
        cancel.check()?;
        let a = lerp(from, to, step as f64 / steps as f64);
        let b = lerp(from, to, (step + 1) as f64 / steps as f64);
        let mid = lerp(a, b, 0.5);
        let (q, r) = latlon_to_hex_global(mid.0, mid.1, radius);
        cuts.clear();
        cuts.extend([0_f64, 1.]);
        hits.clear();
        // Lexicographic axial order breaks shared-edge ties independently
        // of travel direction and coverage completion order.
        for id in [
            (q - 1, r),
            (q - 1, r + 1),
            (q, r - 1),
            (q, r),
            (q, r + 1),
            (q + 1, r - 1),
            (q + 1, r),
        ] {
            if let Some(&status) = index.get(&id)
                && let Some((lo, hi)) = clip(a, b, id, radius)
            {
                cuts.extend([lo, hi]);
                hits.push((lo, hi, id, status));
            }
        }
        cuts.sort_unstable_by(f64::total_cmp);
        let scale = scaled_distance(a, b);
        let mut left = 0.;
        for &right in &cuts[1..] {
            if right == left
                || (right < 1.
                    && ((right - left) * scale < TOLERANCE_M || (1. - right) * scale < TOLERANCE_M))
            {
                continue;
            }
            let t = (left + right) / 2.;
            let (cell, status) = hits
                .iter()
                .find(|(lo, hi, ..)| *lo <= t && t <= *hi)
                .map_or((None, RouteStatus::Outside), |&(_, _, id, status)| {
                    (Some(id), status)
                });
            walk.append(lerp(a, b, left), lerp(a, b, right), status, cell, same_leg)?;
            same_leg = true;
            left = right;
        }
    }
    Ok(())
}

pub fn analyze_route(
    route: &StudyRoute,
    cells: &ServiceDomain<'_>,
    cancel: &CancellationToken,
) -> Result<RouteReport, AnalysisError> {
    cancel.check()?;
    let radius = cells
        .grid
        .index
        .evidence
        .as_ref()
        .ok_or_else(|| AnalysisError::MissingData("Recalculate two-way coverage.".into()))?
        .receipt
        .radius_m;
    let count = cells.cells.len();
    if !(0.1..=10_000_000.).contains(&radius)
        || count == 0
        || count != cells.ids.len()
        || count != cells.served.cell_count()
        || count != cells.unknown.cell_count()
    {
        return Err(invalid("Route study needs a valid service grid."));
    }
    super::evidence::check_storage(count, 1)?;
    if route.segments.len() > MAX_POINTS {
        return Err(limit());
    }
    let mut points = MAX_POINTS;
    let mut budget = MAX_CANDIDATES / 7;
    for segment in &route.segments {
        cancel.check()?;
        points = points
            .checked_sub(segment.samples.len())
            .ok_or_else(limit)?;
        let mut previous = None;
        for sample in &segment.samples {
            cancel.check()?;
            let p = (sample.lat, sample.lon);
            if !(-90.0..=90.).contains(&p.0) || !(-180.0..=180.).contains(&p.1) {
                return Err(invalid("Invalid route coordinate."));
            }
            if let Some(a) = previous {
                for (x, y) in legs(a, p) {
                    budget = budget
                        .checked_sub((scaled_distance(x, y) / radius).ceil() as usize)
                        .ok_or_else(limit)?;
                }
            }
            previous = Some(p);
        }
    }
    let mut index = HashMap::with_capacity(count);
    for (i, &id) in cells.ids.iter().enumerate() {
        cancel.check()?;
        let status = if cells.served.get_bit(i) {
            RouteStatus::Served
        } else if cells.unknown.get_bit(i) {
            RouteStatus::Missing
        } else {
            RouteStatus::Failed
        };
        if index.insert(id, status).is_some() {
            return Err(invalid("Duplicate service cell."));
        }
    }
    let mut walk = Traversal {
        report: RouteReport {
            schema: 1,
            ..Default::default()
        },
        segment: 0,
        offset: 0.,
        spans: 0,
    };
    for (n, segment) in route.segments.iter().enumerate() {
        cancel.check()?;
        walk.segment = n + 1;
        walk.offset = walk.report.total_m;
        for pair in segment.samples.windows(2) {
            cancel.check()?;
            let [a, b] = [&pair[0], &pair[1]];
            for leg in legs((a.lat, a.lon), (b.lat, b.lon)) {
                traverse(&mut walk, leg, radius, &index, cancel)?;
            }
        }
    }
    cancel.check()?;
    if walk.report.total_m == 0. {
        return Err(invalid(
            "Choose a route with at least two different positions in one segment.",
        ));
    }
    Ok(walk.report)
}

#[derive(Debug, Serialize)]
pub struct RouteStudy {
    pub layer_id: String,
    pub feature_id: String,
    pub route_index: usize,
    pub name: Option<String>,
    pub route_sha256: String,
    pub mode: &'static str,
    pub receiver_height_agl_m: f64,
    pub service_study: super::readiness::ServiceStudy,
    pub report: RouteReport,
}

/// Index addresses a retained line. A filtered import holds a single line
/// and separately records the original track and segment ordinals.
pub fn summarize_route(
    layer: &crate::vector_layers::VectorOverlay,
    index: usize,
    prepared: &super::readiness::PreparedService<'_>,
    height_m: f64,
    policy: &super::snapshot::LinkPolicy,
    cancel: &CancellationToken,
) -> Result<RouteStudy, AnalysisError> {
    use sha2::{Digest, Sha256};
    cancel.check()?;
    let routes = layer
        .routes_v1
        .as_ref()
        .filter(|_| layer.load_error.is_none())
        .ok_or_else(|| invalid("Reload or reimport the route layer."))?;
    let route = routes
        .get(index)
        .ok_or_else(|| invalid("Choose an imported route."))?;
    if route.feature_id.len() > 256
        || route.name.as_ref().is_some_and(|n| n.len() > 256)
        || layer.id.len() > 256
    {
        return Err(invalid("Route ID or name is too long."));
    }
    let mut route_index = index;
    let mut offset = 0;
    if let Some(selection) = &layer.route_selection {
        if selection.feature_id != route.feature_id
            || routes.len() != 1
            || selection.index >= MAX_POINTS
            || selection
                .segment
                .is_some_and(|n| n >= MAX_POINTS || route.segments.len() != 1)
        {
            return Err(invalid("Invalid route selection. Relink the source."));
        }
        route_index = selection.index;
        offset = selection.segment.unwrap_or(0);
    }
    let evidence = prepared.evidence.as_ref().ok_or_else(|| {
        AnalysisError::MissingData(
            "Recalculate two-way coverage for all enabled radios together.".into(),
        )
    })?;
    let mut report = analyze_route(route, &evidence.domain, cancel)?;
    for interval in &mut report.intervals {
        cancel.check()?;
        interval.segment += offset;
    }
    let mut hash = Sha256::new();
    for segment in &route.segments {
        hash.update((segment.samples.len() as u64).to_le_bytes());
        for point in &segment.samples {
            cancel.check()?;
            hash.update(point.lat.to_le_bytes());
            hash.update(point.lon.to_le_bytes());
        }
    }
    Ok(RouteStudy {
        layer_id: layer.id.clone(),
        feature_id: route.feature_id.clone(),
        route_index,
        name: route.name.clone(),
        route_sha256: format!("{:x}", hash.finalize()),
        mode: "Local two-way RF service from any contributing radio",
        receiver_height_agl_m: height_m,
        service_study: prepared.study(super::sweep::ServiceDirection::TwoWay, policy),
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::{
        evidence::CoverageEvidence,
        fixtures::{at_least, comparison_inputs, single_node},
        route_input::{RouteOrigin, RouteSample, RouteSegment},
    };
    use crate::engine::site_finder::{GRID_LON_M_PER_DEG, hex_cell_polygon};
    use crate::jobs::*;

    fn cell(q: i32, r: i32, radius: f64, margin: Option<f32>) -> HexCell {
        HexCell {
            polygon: hex_cell_polygon(q, r, radius).to_vec(),
            color_rgba: (0, 0, 0, 255),
            snr_db: 10.,
            unavailable_offline: margin.is_none(),
            best_unit: Some(BestUnitCoverage {
                nodes: vec![CoverageNodeSummary {
                    id: 0,
                    name: "Site".into(),
                }]
                .into(),
                winner_index: 0,
                margins: vec![],
                directional_margins: vec![CoverageNodeDirectionalMargins {
                    node_index: 0,
                    tx_margin_db: Some(10.),
                    rx_margin_db: margin,
                }],
            }),
        }
    }

    fn domain(cells: &[HexCell], radius: f64) -> ServiceDomain<'_> {
        let fixture = [cell(0, 0, 100., Some(10.))];
        let mut source = comparison_inputs(single_node(), &fixture, vec![])
            .coverage
            .source;
        source.radius_m = radius;
        source.outcome.unavailable_paths = cells.iter().filter(|c| c.unavailable_offline).count();
        let receipt = source.outcome.service.as_mut().unwrap();
        receipt.cells = cells.len();
        receipt.radius_m = radius;
        CoverageEvidence::build(
            source,
            cells,
            &single_node(),
            &at_least(0.),
            None,
            &CancellationToken::new(),
        )
        .unwrap()
        .domain
    }

    fn route(points: &[(f64, f64)]) -> StudyRoute {
        StudyRoute {
            feature_id: "course".into(),
            name: None,
            origin: RouteOrigin::Track,
            segments: vec![RouteSegment {
                samples: points
                    .iter()
                    .map(|&(y, x)| RouteSample::new(y, x, None).unwrap())
                    .collect(),
            }],
        }
    }

    #[test]
    fn route_distance_conservation() {
        // At the equator, choose the radius for exactly 1 km between centers.
        let kilometre = (1000_f64 / 6_371_000.).to_degrees();
        let radius = kilometre * GRID_LON_M_PER_DEG / 3_f64.sqrt();
        let cells = (0..10)
            .map(|q| {
                cell(
                    q,
                    0,
                    radius,
                    match q {
                        0..=3 => Some(10.),
                        6 => None,
                        _ => Some(-10.),
                    },
                )
            })
            .collect::<Vec<_>>();
        let mut course = route(&[(0., -0.5 * kilometre), (0., 9.5 * kilometre)]);
        for start in [7000., 0.] {
            let report =
                analyze_route(&course, &domain(&cells, radius), &CancellationToken::new()).unwrap();
            let total_m = report.total_m.round() as usize;
            let longest_gap_m = report.longest_gap_m.unwrap().round() as usize;
            assert_eq!((total_m, longest_gap_m), (10_000, 3_000));
            assert_eq!(report.served_m.round(), 4000.);
            assert_eq!(report.missing_m.round(), 1000.);
            assert_eq!(report.failed_m.round(), 5000.);
            assert_eq!(report.gap_start_m.unwrap().round(), start);
            course.segments[0].samples.reverse();
        }
    }

    #[test]
    fn route_shared_edge_vertex_and_tiny_crossing() {
        let cells = [cell(1, 0, 100., Some(10.)), cell(0, 0, 100., Some(-10.))];
        let grid = domain(&cells, 100.);
        let [a, b, c, ..] = hex_cell_polygon(0, 0, 100.);
        for points in [[a, b], [b, a]] {
            let r = analyze_route(&route(&points), &grid, &CancellationToken::new()).unwrap();
            assert!((r.total_m - 99.888).abs() < 0.01);
            assert_eq!(r.failed_m, r.total_m);
            assert_eq!(r.intervals.len(), 1);
        }
        let cross = |height| {
            analyze_route(
                &route(&[(height, -a.1), (height, a.1)]),
                &grid,
                &CancellationToken::new(),
            )
            .unwrap()
        };
        assert_eq!(cross(c.0).failed_m, 0.);
        let tiny = cross(c.0 - 1e-8);
        assert!(tiny.failed_m > 0.005 && tiny.failed_m < 0.006);
    }

    #[test]
    fn route_retraces_and_segment_breaks() {
        let cells = [cell(0, 0, 100., Some(-10.))];
        let mut course = route(&[(0., 0.), (0., 0.0003), (0., 0.0003), (0., 0.)]);
        course.segments.push(RouteSegment { samples: vec![] });
        course
            .segments
            .push(route(&[(0., -0.0005), (0., 0.)]).segments.remove(0));
        let r = analyze_route(&course, &domain(&cells, 100.), &CancellationToken::new()).unwrap();
        assert_eq!(r.total_m.round(), 122.);
        assert_eq!(r.longest_gap_m.unwrap().round(), 67.);
        assert_eq!(r.intervals.len(), 2);
        let second = &r.intervals[1];
        assert_eq!(second.segment, 3);
        assert_eq!(second.start.segment_m, 0.);
        assert_eq!(second.start.route_m.round(), 67.);
    }

    #[test]
    fn route_outside_high_latitude_and_dateline() {
        let cells = [cell(0, 0, 100., Some(-10.))];
        let course = route(&[(80., 179.99), (80., -179.99)]);
        let grid = domain(&cells, 100.);
        let cancel = CancellationToken::new();
        let r = analyze_route(&course, &grid, &cancel).unwrap();
        assert_eq!(r.total_m.round(), 386.);
        assert_eq!(r.total_m, r.outside_m);
        assert!(r.longest_gap_m.is_none());
        assert_eq!(r.intervals.len(), 1);
        assert_eq!(r.intervals[0].spans.len(), 2);
        cancel.cancel();
        assert!(matches!(
            analyze_route(&course, &grid, &cancel),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn route_dateline_cells_preserve_a_continuous_gap() {
        // A quarter cell from each centre to the seam. Neither polygon's
        // overhang may steal distance from the opposite side.
        let radius = 180. * GRID_LON_M_PER_DEG / (80_000.25 * 3_f64.sqrt());
        let cells = [
            cell(80_000, 0, radius, Some(-10.)),
            cell(-80_000, 0, radius, Some(-10.)),
        ];
        let x = 180. * 80_000. / 80_000.25;
        let grid = domain(&cells, radius);
        for start in [x, -x] {
            let report = analyze_route(
                &route(&[(0., start), (0., -start)]),
                &grid,
                &CancellationToken::new(),
            )
            .unwrap();
            assert_eq!(report.longest_gap_m.unwrap().round(), 125.);
            assert_eq!(report.intervals.len(), 1);
            let spans = &report.intervals[0].spans;
            assert_eq!(spans.len(), 2);
            assert_ne!(spans[0].cell, spans[1].cell);
            assert_eq!(spans[0].end.lon, 180. * start.signum());
            assert_eq!(spans[1].start.lon, -180. * start.signum());
        }
        for side in [180., -180.] {
            let along = route(&[(0., side), (0.0001, -side)]);
            let r = analyze_route(&along, &grid, &CancellationToken::new()).unwrap();
            assert_eq!(r.intervals[0].spans[0].cell, Some((-80_000, 0)));
        }
    }

    #[test]
    fn route_rejects_invalid_samples_and_excessive_work() {
        let cells = [cell(0, 0, 10., Some(10.))];
        let grid = domain(&cells, 10.);
        let mut course = route(&[(0., 0.), (0., 170.)]);
        let reject = |r: &StudyRoute| {
            assert!(matches!(
                analyze_route(r, &grid, &CancellationToken::new()),
                Err(AnalysisError::InvalidInput(_))
            ))
        };
        reject(&course);
        course.segments[0].samples[1].lon = f64::NAN;
        reject(&course);
        course.segments[0].samples[1].lon = 0.;
        reject(&course);
    }

    #[test]
    fn route_event_course_two_resolutions() {
        // Flat synthetic out-and-back. Only cell centres east of 300 m fail.
        let course = route(&[(0., 0.), (0., 0.008), (0., 0.)]);
        for (radius, expected, start) in [(100., 1045., 367.), (50., 1167., 306.)] {
            let cells = (0..24)
                .map(|q| {
                    cell(
                        q,
                        0,
                        radius,
                        Some(if q as f64 * radius * 6_f64.sqrt() > 300. {
                            -10.
                        } else {
                            10.
                        }),
                    )
                })
                .collect::<Vec<_>>();
            let r =
                analyze_route(&course, &domain(&cells, radius), &CancellationToken::new()).unwrap();
            assert_eq!(r.longest_gap_m.unwrap().round(), expected);
            assert_eq!(r.gap_start_m.unwrap().round(), start);
            assert_eq!(r.total_m.round(), 1779.);
        }
    }
}
