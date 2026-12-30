//! Union and clip in a local cylindrical equal-area frame. In each strip between
//! consecutive vertex/crossing heights, edge order is constant. Sweeping the
//! sorted edges with one parity bit per polygon gives disjoint trapezoids,
//! including for overlapping polygons with coincident edges and interior rings.

use super::{
    evidence::ServiceDomain,
    facilities::{Facility, validate_inventory},
    jobs::{AnalysisError, CancellationToken},
};
use crate::vector_layers::{VectorFeature, VectorGeometry};

const R: f64 = 6371.0088;
const MAX_POINTS: usize = 1024;
const MAX_EVENTS: usize = 4096;
const MAX_PIECES: usize = 16_384;
const MAX_CANDIDATES: usize = 2_000_000;
const EPS: f64 = 1e-9; // km

pub struct StudyArea<'a> {
    pub features: &'a [VectorFeature],
    pub facilities: Option<&'a [Facility]>,
}

#[derive(Debug, serde::Serialize)]
pub struct AreaStudy {
    pub layer_id: String,
    pub layer_name: String,
    pub polygons_sha256: String,
    pub population_sha256: Option<[u8; 32]>,
    pub facility_points_sha256: Option<String>,
    pub mode: &'static str,
    pub receiver_height_agl_m: f64,
    pub service_study: super::readiness::ServiceStudy,
    pub totals: AreaReport,
}

/// Both clients use the pinned service masks, including cells with missing
/// paths. Display flags and line/point features do not affect the boundary.
pub fn summarize_layer(
    layer: &crate::vector_layers::VectorOverlay,
    facilities: Option<&[Facility]>,
    prepared: &super::readiness::PreparedService<'_>,
    height_m: f64,
    policy: &super::snapshot::LinkPolicy,
    cancel: &CancellationToken,
) -> Result<AreaStudy, AnalysisError> {
    use sha2::{Digest, Sha256};
    cancel.check()?;
    if layer.load_error.is_some() || layer.features.is_empty() {
        return Err(invalid(
            "Polygon layer is unavailable. Reload or embed it before running this study.",
        ));
    }
    let evidence = prepared.evidence.as_ref().ok_or_else(|| {
        AnalysisError::MissingData(
            "Recalculate two-way coverage for all enabled radios together before analyzing a polygon."
                .into(),
        )
    })?;
    let totals = analyze_area(
        &StudyArea {
            features: &layer.features,
            facilities,
        },
        &evidence.domain,
        cancel,
    )?;
    let mut hash = Sha256::new();
    for feature in layer.features.iter() {
        cancel.check()?;
        if matches!(feature.geometry, VectorGeometry::Polygon { .. }) {
            serde_json::to_writer(&mut hash, &feature.geometry)
                .map_err(|e| invalid(e.to_string()))?;
        }
    }
    let facility_points_sha256 = if let Some(inventory) = facilities {
        let mut points = Sha256::new();
        for facility in inventory {
            cancel.check()?;
            serde_json::to_writer(&mut points, &(&facility.id, facility.lat, facility.lon))
                .map_err(|e| invalid(e.to_string()))?;
        }
        Some(format!("{:x}", points.finalize()))
    } else {
        None
    };
    Ok(AreaStudy {
        layer_id: layer.id.clone(),
        layer_name: layer.name.clone(),
        polygons_sha256: format!("{:x}", hash.finalize()),
        population_sha256: evidence
            .domain
            .grid
            .population
            .as_ref()
            .map(|p| p.digest(cancel))
            .transpose()?,
        facility_points_sha256,
        mode: "Local two-way RF service from any contributing radio",
        receiver_height_agl_m: height_m,
        service_study: prepared.study(super::sweep::ServiceDirection::TwoWay, policy),
        totals,
    })
}

#[derive(Debug, serde::Serialize)]
pub struct AreaReport {
    pub schema: u8,
    pub polygons: usize,
    pub union_km2: f64,
    pub served_km2: f64,
    pub unserved_km2: f64,
    pub missing_km2: f64,
    pub outside_domain_km2: f64,
    pub known_population: Option<f64>,
    pub population_missing_km2: f64,
    pub population_method: &'static str,
    pub facilities: Option<usize>,
    pub facility_boundary: &'static str,
}

fn invalid(msg: impl Into<String>) -> AnalysisError {
    AnalysisError::InvalidInput(msg.into())
}
fn limit() -> AnalysisError {
    invalid("Area exceeds clipping limits. Simplify the boundary or use a coarser grid.")
}

#[derive(Clone, Copy, Debug)]
struct Point {
    x: f64,
    y: f64,
}
impl Point {
    fn project(lat: f64, delta_lon: f64) -> Self {
        Self {
            x: R * delta_lon.to_radians(),
            y: R * lat.to_radians().sin(),
        }
    }
    fn near(self, b: Self) -> bool {
        (self.x - b.x).abs() < EPS && (self.y - b.y).abs() < EPS
    }
}
fn wrap(delta: f64) -> f64 {
    (delta + 180.).rem_euclid(360.) - 180.
}

#[derive(Clone, Copy)]
struct Edge(Point, Point);
impl Edge {
    fn side(self, p: Point) -> f64 {
        (self.1.x - self.0.x) * (p.y - self.0.y) - (self.1.y - self.0.y) * (p.x - self.0.x)
    }
    fn contains(self, p: Point) -> bool {
        self.side(p).abs() <= EPS * (self.1.x - self.0.x).hypot(self.1.y - self.0.y)
            && (self.0.x.min(self.1.x) - EPS..=self.0.x.max(self.1.x) + EPS).contains(&p.x)
            && (self.0.y.min(self.1.y) - EPS..=self.0.y.max(self.1.y) + EPS).contains(&p.y)
    }
    fn crosses(self, y: f64) -> bool {
        (self.0.y > y) != (self.1.y > y)
    }
    fn at(self, y: f64) -> Point {
        Point {
            x: self.0.x + (self.1.x - self.0.x) * ((y - self.0.y) / (self.1.y - self.0.y)),
            y,
        }
    }
    fn crossing(self, other: Edge) -> Option<f64> {
        let a = self.side(other.0);
        let b = self.side(other.1);
        if a * b < 0. && other.side(self.0) * other.side(self.1) < 0. {
            Some(other.0.y + (other.1.y - other.0.y) * (a / (a - b)))
        } else {
            None
        }
    }
}

fn edges(ring: &[Point]) -> impl Iterator<Item = Edge> {
    ring.iter()
        .zip(ring.iter().cycle().skip(1))
        .map(|(&a, &b)| Edge(a, b))
}
fn inside(ring: &[Point], point: Point, boundary: bool) -> bool {
    let mut odd = false;
    for edge in edges(ring) {
        if edge.contains(point) {
            return boundary;
        }
        if edge.crosses(point.y) && edge.at(point.y).x > point.x {
            odd = !odd
        }
    }
    odd
}

type Polygon = Vec<Vec<Point>>;

fn read_polygons(
    area: &StudyArea<'_>,
    check: &dyn Fn() -> Result<(), AnalysisError>,
) -> Result<(f64, Vec<Polygon>), AnalysisError> {
    if area.features.len() > 100_000 {
        return Err(limit());
    }
    let mut origin = None;
    let mut polygons = Vec::new();
    let mut remaining = MAX_POINTS;
    let mut west = 180_f64;
    let mut east = -180_f64;
    for (index, feature) in area.features.iter().enumerate() {
        check()?;
        let VectorGeometry::Polygon {
            exterior,
            interiors,
        } = &feature.geometry
        else {
            continue;
        };
        let bad = |reason: &str| {
            invalid(format!(
                "Feature {} ({}) {reason}",
                index + 1,
                feature.name.as_deref().unwrap_or("unnamed")
            ))
        };
        if interiors.len() > remaining {
            return Err(limit());
        }
        let mut rings: Polygon = Vec::new();
        for raw in std::iter::once(exterior).chain(interiors) {
            remaining = remaining.checked_sub(raw.len()).ok_or_else(limit)?;
            let mut points = Vec::with_capacity(raw.len());
            for &(lat, lon) in raw {
                if !(-85.0..=85.).contains(&lat) || !(-180.0..=180.).contains(&lon) {
                    return Err(bad("needs valid longitude and latitude within ±85°."));
                }
                let x = wrap(lon - *origin.get_or_insert(lon));
                west = west.min(x);
                east = east.max(x);
                if east - west > 10. {
                    return Err(bad("exceeds the 10° longitude span."));
                }
                let p = Point::project(lat, x);
                if points.last().is_none_or(|prev: &Point| !prev.near(p)) {
                    points.push(p)
                }
            }
            if points.len() > 1 && points[0].near(points[points.len() - 1]) {
                points.pop();
            }
            if points.len() < 3 {
                return Err(bad("has a ring with fewer than three distinct vertices."));
            }
            for (i, e) in edges(&points).enumerate() {
                check()?;
                for (j, f) in edges(&points).enumerate().take(i) {
                    let adjacent = i == j + 1 || (j == 0 && i + 1 == points.len());
                    let invalid = if adjacent {
                        if i == j + 1 {
                            e.contains(f.0) || f.contains(e.1)
                        } else {
                            e.contains(f.1) || f.contains(e.0)
                        }
                    } else {
                        touches(e, f)
                    };
                    if invalid {
                        return Err(bad("has a self-intersecting or folded ring."));
                    }
                }
                if rings.iter().any(|r| edges(r).any(|f| touches(e, f))) {
                    return Err(bad("has crossing or touching rings."));
                }
            }
            if polygon_area(&points) < 1e-10 {
                return Err(bad("has a degenerate ring."));
            }
            if !rings.is_empty()
                && (!inside(&rings[0], points[0], false)
                    || rings[1..]
                        .iter()
                        .any(|r| inside(r, points[0], false) || inside(&points, r[0], false)))
            {
                return Err(bad("has an exterior or nested hole."));
            }
            rings.push(points);
        }
        polygons.push(rings);
    }
    Ok((
        origin.ok_or_else(|| invalid("Choose a vector layer containing polygons."))?,
        polygons,
    ))
}

/// Reuse the validated rings and projection for repeated placement queries.
/// Outer boundaries belong to the polygon. An exclusion also owns hole edges.
pub(crate) struct PlacementArea {
    origin: f64,
    indexed: Vec<(Point, Point, Polygon)>,
}

impl PlacementArea {
    pub(crate) fn build(
        features: &[VectorFeature],
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Self, String> {
        let (origin, polygons) = read_polygons(
            &StudyArea {
                features,
                facilities: None,
            },
            &|| {
                if cancelled() {
                    Err(AnalysisError::Canceled)
                } else {
                    Ok(())
                }
            },
        )
        .map_err(|e| e.to_string())?;
        let indexed = polygons
            .into_iter()
            .map(|rings| {
                let mut min = rings[0][0];
                let mut max = min;
                for p in &rings[0] {
                    min.x = min.x.min(p.x);
                    min.y = min.y.min(p.y);
                    max.x = max.x.max(p.x);
                    max.y = max.y.max(p.y);
                }
                (min, max, rings)
            })
            .collect();
        Ok(Self { origin, indexed })
    }

    pub(crate) fn contains(&self, lat: f64, lon: f64, exclusion: bool) -> bool {
        let p = Point::project(lat, wrap(lon - self.origin));
        self.indexed.iter().any(|(min, max, rings)| {
            (min.x - EPS..=max.x + EPS).contains(&p.x)
                && (min.y - EPS..=max.y + EPS).contains(&p.y)
                && inside(&rings[0], p, true)
                && !rings[1..].iter().any(|r| inside(r, p, !exclusion))
        })
    }
}

fn touches(a: Edge, b: Edge) -> bool {
    a.crossing(b).is_some()
        || a.contains(b.0)
        || a.contains(b.1)
        || b.contains(a.0)
        || b.contains(a.1)
}

fn decompose(
    polygons: &[Polygon],
    cancel: &CancellationToken,
) -> Result<Vec<[Point; 4]>, AnalysisError> {
    let segments: Vec<_> = polygons
        .iter()
        .enumerate()
        .flat_map(|(id, p)| p.iter().flat_map(move |r| edges(r).map(move |e| (id, e))))
        .collect();
    let mut heights = Vec::new();
    for (i, &(id, e)) in segments.iter().enumerate() {
        cancel.check()?;
        heights.push(e.0.y);
        for &(other, f) in &segments[..i] {
            if other != id
                && let Some(y) = e.crossing(f)
            {
                heights.push(y);
            }
        }
        if heights.len() > MAX_EVENTS {
            return Err(limit());
        }
    }
    heights.sort_unstable_by(f64::total_cmp);
    let mut pieces = Vec::new();
    let mut crossings = Vec::new();
    let mut odd = vec![false; polygons.len()];
    for pair in heights.windows(2) {
        cancel.check()?;
        let (bottom, top) = (pair[0], pair[1]);
        if top - bottom < 1e-12 {
            continue;
        }
        let mid = (bottom + top) * 0.5;
        crossings.clear();
        for &(id, e) in &segments {
            if e.crosses(mid) {
                crossings.push((e.at(mid).x, id, e))
            }
        }
        crossings.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
        let mut depth = 0_usize;
        let mut left = None;
        for &(x, id, e) in &crossings {
            if depth == 0 {
                left = Some((x, e));
            }
            odd[id] = !odd[id];
            if odd[id] {
                depth += 1
            } else {
                depth -= 1
            }
            if depth == 0
                && let Some((start, l)) = left
                && x > start
            {
                if pieces.len() >= MAX_PIECES {
                    return Err(limit());
                }
                pieces.push([l.at(bottom), e.at(bottom), e.at(top), l.at(top)]);
            }
        }
    }
    Ok(pieces)
}

fn polygon_area(poly: &[Point]) -> f64 {
    if poly.len() < 3 {
        return 0.;
    }
    poly[1..]
        .windows(2)
        .map(|w| Edge(poly[0], w[0]).side(w[1]))
        .sum::<f64>()
        .abs()
        * 0.5
}

/// Sutherland–Hodgman, retaining the left half-plane of each oriented edge.
/// Each input here is convex with at most six vertices.
fn clip(poly: &mut Vec<Point>, scratch: &mut Vec<Point>, edge: Edge) {
    scratch.clear();
    for Edge(a, b) in edges(poly) {
        let (da, db) = (edge.side(a), edge.side(b));
        if (da >= 0.) != (db >= 0.) {
            let t = da / (da - db);
            scratch.push(Point {
                x: a.x + (b.x - a.x) * t,
                y: a.y + (b.y - a.y) * t,
            });
        }
        if db >= 0. {
            scratch.push(b)
        }
    }
    std::mem::swap(poly, scratch);
}

pub fn analyze_area(
    region: &StudyArea<'_>,
    cells: &ServiceDomain<'_>,
    cancel: &CancellationToken,
) -> Result<AreaReport, AnalysisError> {
    cancel.check()?;
    let (origin, polygons) = read_polygons(region, &|| cancel.check())?;
    if cells.served.cell_count() != cells.cells.len()
        || cells.unknown.cell_count() != cells.cells.len()
    {
        return Err(invalid("The service masks do not match the grid."));
    }
    let pieces = decompose(&polygons, cancel)?;
    let union_km2: f64 = pieces.iter().map(|p| polygon_area(p)).sum();
    if union_km2 <= 0. {
        return Err(invalid("The area has no measurable surface."));
    }
    let mut facilities = None;
    if let Some(inventory) = region.facilities {
        validate_inventory(inventory).map_err(invalid)?;
        let mut count = 0;
        for f in inventory {
            cancel.check()?;
            let p = Point::project(f.lat, wrap(f.lon - origin));
            if polygons.iter().any(|rings| {
                inside(&rings[0], p, true) && !rings[1..].iter().any(|r| inside(r, p, true))
            }) {
                count += 1;
            }
        }
        facilities = Some(count);
    }
    let mut report = AreaReport {
        schema: 1,
        polygons: polygons.len(),
        union_km2,
        served_km2: 0.,
        unserved_km2: 0.,
        missing_km2: 0.,
        outside_domain_km2: 0.,
        known_population: None,
        population_missing_km2: 0.,
        population_method: "Uniform-density approximation within each clipped cell. Only known samples are included.",
        facilities,
        facility_boundary: "Include exterior boundaries and exclude hole boundaries. Count each facility once.",
    };
    // Pieces are in bottom-to-top strip order. Limit all possible pairs before
    // clipping, even those that will be skipped by the longitude filter.
    let candidates = |polygon: &[(f64, f64)]| {
        let min = polygon.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let max = polygon
            .iter()
            .map(|p| p.0)
            .fold(f64::NEG_INFINITY, f64::max);
        let low = Point::project(min, 0.).y;
        let high = Point::project(max, 0.).y;
        pieces.partition_point(|p| p[2].y <= low)..pieces.partition_point(|p| p[0].y < high)
    };
    let mut remaining = MAX_CANDIDATES;
    for cell in cells.cells {
        cancel.check()?;
        if cell.polygon.len() != 6
            || cell
                .polygon
                .iter()
                .any(|p| !(-90.0..=90.).contains(&p.0) || !p.1.is_finite())
        {
            return Err(invalid("Invalid service grid."));
        }
        remaining = remaining
            .checked_sub(candidates(&cell.polygon).len())
            .ok_or_else(limit)?;
    }
    let mut cell_points = Vec::with_capacity(12);
    let mut work = Vec::with_capacity(12);
    let mut scratch = Vec::with_capacity(12);
    for (i, cell) in cells.cells.iter().enumerate() {
        cancel.check()?;
        let range = candidates(&cell.polygon);
        if range.is_empty() {
            continue;
        }
        // The global hex grid is anchored in unwrapped longitude. Stop each
        // side at ±180° so opposite grid edges cannot count the same ground.
        let center = cell.center().1;
        let shift = wrap(center - origin) - center;
        cell_points.clear();
        cell_points.extend(
            cell.polygon
                .iter()
                .map(|&(lat, lon)| Point::project(lat, lon + shift)),
        );
        let full = polygon_area(&cell_points);
        if !full.is_finite() || full <= 0. {
            return Err(invalid("Degenerate service cell."));
        }
        for (lon, sign) in [(180., 1.), (-180., -1.)] {
            let x = R * (lon + shift).to_radians();
            clip(
                &mut cell_points,
                &mut scratch,
                Edge(Point { x, y: 0. }, Point { x, y: sign }),
            );
        }
        let mut area = 0.;
        for piece in &pieces[range] {
            cancel.check()?;
            work.clone_from(&cell_points);
            for side in edges(piece) {
                clip(&mut work, &mut scratch, side);
                if work.is_empty() {
                    break;
                }
            }
            area += polygon_area(&work);
        }
        if area <= 1e-14 {
            continue;
        }
        if cells.served.get_bit(i) {
            report.served_km2 += area
        } else if cells.unknown.get_bit(i) {
            report.missing_km2 += area
        } else {
            report.unserved_km2 += area
        }
        if let Some(pop) = cells
            .grid
            .population
            .as_ref()
            .and_then(|p| p.summarize(&[i]).complete_sum())
        {
            *report.known_population.get_or_insert(0.) += pop * (area / full).min(1.);
        } else {
            report.population_missing_km2 += area;
        }
    }
    let remainder = union_km2 - report.served_km2 - report.unserved_km2 - report.missing_km2;
    if remainder < -1e-6_f64.max(union_km2 * 1e-9) {
        return Err(AnalysisError::ComputationFailed(
            "Clipped areas do not balance.".into(),
        ));
    }
    report.outside_domain_km2 = remainder.max(0.);
    report.population_missing_km2 += report.outside_domain_km2;
    cancel.check()?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::{CancellationToken, StudyArea, VectorFeature, VectorGeometry, analyze_area};
    use crate::analysis::fixtures::{comparison_inputs, single_node};
    use crate::jobs::*;

    fn cell(q: i32, margin: Option<f32>) -> HexCell {
        HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(q, 0, 100.).to_vec(),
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

    // Independent inverse cylindrical equal-area construction in kilometres.
    fn square(left: f64, width: f64) -> Vec<(f64, f64)> {
        let r = 6371.0088;
        let x = (left / r).to_degrees();
        let y = (width / 2. / r).asin().to_degrees();
        let end = ((left + width) / r).to_degrees();
        vec![(-y, x), (-y, end), (y, end), (y, x), (-y, x)]
    }

    #[test]
    fn service_area_clipping() {
        let cells = [cell(0, Some(10.))];
        let input = comparison_inputs(single_node(), &cells, vec![]);
        let feature = VectorFeature {
            name: Some("Park".into()),
            geometry: VectorGeometry::Polygon {
                exterior: square(0., 1.),
                interiors: vec![square(0.25, 0.5)],
            },
        };
        let features = [feature.clone(), feature];
        for count in [1, 2] {
            let area = StudyArea {
                features: &features[..count],
                facilities: None,
            };
            let report =
                analyze_area(&area, &input.coverage.domain, &CancellationToken::new()).unwrap();
            let union_km2 = report.union_km2;
            assert!((union_km2 - 0.75).abs() < 1e-6);
            assert!((report.known_population.unwrap() - 0.5).abs() < 1e-8);
            assert!((report.served_km2 - 0.01833).abs() < 0.00001);
            assert!((report.outside_domain_km2 + report.served_km2 - 0.75).abs() < 1e-6);
        }
    }

    fn feature(exterior: Vec<(f64, f64)>) -> VectorFeature {
        VectorFeature {
            name: Some("District".into()),
            geometry: VectorGeometry::Polygon {
                exterior,
                interiors: vec![],
            },
        }
    }

    #[test]
    fn service_area_clipping_raw_polygon_imports() {
        use crate::vector_layers::load_vector_file;
        let dir = tempfile::tempdir().unwrap();
        let cells = [cell(0, Some(10.))];
        let input = comparison_inputs(single_node(), &cells, vec![]);
        let check = |ext: &str, raw: &str| -> Result<f64, String> {
            let path = dir.path().join(format!("district.{ext}"));
            std::fs::write(&path, raw).unwrap();
            let layer = load_vector_file(&path)?;
            analyze_area(
                &StudyArea {
                    features: &layer.features,
                    facilities: None,
                },
                &input.coverage.domain,
                &CancellationToken::new(),
            )
            .map(|r| r.union_km2)
            .map_err(|e| e.to_string())
        };
        let json = r#"{"type":"Feature","properties":{"name":"Park"},"geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]],[[0.2,0.2],[0.8,0.2],[0.8,0.8],[0.2,0.8],[0.2,0.2]]]}}"#;
        let kml = "<Placemark><name>Park</name><Polygon><outerBoundaryIs><LinearRing><coordinates>0,0 1,0 1,1 0,1 0,0</coordinates></LinearRing></outerBoundaryIs><innerBoundaryIs><LinearRing><coordinates>0.2,0.2 0.8,0.2 0.8,0.8 0.2,0.8 0.2,0.2</coordinates></LinearRing></innerBoundaryIs></Polygon></Placemark>";
        assert!((check("geojson", json).unwrap() - check("kml", kml).unwrap()).abs() < 1e-6);
        for (ext, raw) in [
            ("geojson", json.replace("[1,1]", "[null,1]")),
            ("geojson", json.replace("[0.8,0.8]", "[0.8,null]")),
            (
                "geojson",
                json.replace("[[0.2,0.2],[0.8,0.2],[0.8,0.8],[0.2,0.8],[0.2,0.2]]", "[]"),
            ),
            ("kml", kml.replace("1,1", "invalid,1")),
            ("kml", kml.replace("0.8,0.8", "0.8,invalid")),
            (
                "kml",
                kml.replace("0.2,0.2 0.8,0.2 0.8,0.8 0.2,0.8 0.2,0.2", "0.2,0.2 0.8,0.2"),
            ),
            (
                "kml",
                kml.replace(
                    "<coordinates>0.2,0.2 0.8,0.2 0.8,0.8 0.2,0.8 0.2,0.2</coordinates>",
                    "",
                ),
            ),
        ] {
            let error = check(ext, &raw).unwrap_err();
            assert!(error.contains("Park"), "{error}");
        }
    }

    #[test]
    fn service_area_clipping_overlap_missing_and_limits() {
        let cells = [cell(0, Some(10.)), cell(1, Some(-2.)), cell(2, None)];
        let input = comparison_inputs(single_node(), &cells, vec![]);
        let cancel = CancellationToken::new();
        let run = |features: &[VectorFeature]| {
            analyze_area(
                &StudyArea {
                    features,
                    facilities: None,
                },
                &input.coverage.domain,
                &cancel,
            )
        };
        // Two right triangles with crossing diagonals overlap by 1/4 km².
        let s = square(0., 1.);
        let triangles = [
            feature(vec![s[0], s[1], s[2]]),
            feature(vec![s[0], s[1], s[3]]),
        ];
        assert!((run(&triangles).unwrap().union_km2 - 0.75).abs() < 1e-6);
        let mut second = square(0., 1.);
        second.reverse();
        let r = run(&[feature(square(-0.5, 1.)), feature(second)]).unwrap();
        assert!((r.union_km2 - 1.5).abs() < 1e-6);
        assert!(r.served_km2 > 0. && r.unserved_km2 > 0. && r.missing_km2 > 0.);
        assert!(
            (r.served_km2 + r.unserved_km2 + r.missing_km2 + r.outside_domain_km2 - 1.5).abs()
                < 1e-6
        );
        let mut bow = square(0., 1.);
        bow.swap(1, 2);
        let err = run(&[feature(bow)]).unwrap_err().to_string();
        assert!(err.contains("District") && err.contains("self-intersecting"));
        assert!(run(&[feature(vec![(0., 0.); 1025])]).is_err());
        assert!(run(&[feature(vec![(86., 0.), (86., 1.), (84., 1.)])]).is_err());
        cancel.cancel();
        assert!(matches!(run(&[]), Err(super::AnalysisError::Canceled)));
    }

    #[test]
    fn service_area_clipping_dateline_grid_cells() {
        use crate::engine::site_finder::GRID_LON_M_PER_DEG;
        let q = (180. * GRID_LON_M_PER_DEG / (3_f64.sqrt() * 100.)).floor() as i32;
        let cells = [cell(q, Some(2.)), cell(-q, Some(-2.))];
        let input = comparison_inputs(single_node(), &cells, vec![]);
        let mut ring = square(-0.5, 1.);
        for (_, lon) in &mut ring {
            *lon += if *lon < 0. { 180. } else { -180. };
        }
        let area = [feature(ring)];
        let result = analyze_area(
            &StudyArea {
                features: &area,
                facilities: None,
            },
            &input.coverage.domain,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!((result.union_km2 - 1.).abs() < 1e-6);
        assert!(result.served_km2 > 0. && (result.served_km2 - result.unserved_km2).abs() < 1e-6);
    }

    #[test]
    fn service_area_clipping_latitude_dateline_and_facilities() {
        use crate::analysis::facilities::{Facility, FacilityServiceMode};
        let cells = [cell(0, Some(10.))];
        let input = comparison_inputs(single_node(), &cells, vec![]);
        let coord = |x| if x > 180. { x - 360. } else { x };
        let rect = |y: f64, x: f64| {
            vec![
                (80. - y, 180. - x),
                (80. + y, 180. - x),
                (80. + y, coord(180. + x)),
                (80. - y, coord(180. + x)),
            ]
        };
        let features = [VectorFeature {
            name: None,
            geometry: VectorGeometry::Polygon {
                exterior: rect(0.5, 1.),
                interiors: vec![rect(0.25, 0.5)],
            },
        }];
        let inventory: Vec<_> = [179., 179.5, 180., -179.1]
            .into_iter()
            .map(|lon| Facility {
                name: "Clinic".into(),
                id: format!("{lon}"),
                lat: 80.,
                lon,
                service: FacilityServiceMode::GraphNode { node_id: 0 },
            })
            .collect();
        let expected = |lat: f64, lon: f64| {
            6371.0088_f64.powi(2)
                * (2. * lon).to_radians()
                * ((80. + lat).to_radians().sin() - (80. - lat).to_radians().sin())
        };
        let r = analyze_area(
            &StudyArea {
                features: &features,
                facilities: Some(&inventory),
            },
            &input.coverage.domain,
            &CancellationToken::new(),
        )
        .unwrap();
        assert!((r.union_km2 - expected(0.5, 1.) + expected(0.25, 0.5)).abs() < 1e-6);
        assert_eq!(r.union_km2, r.outside_domain_km2);
        assert_eq!(r.facilities, Some(2));
        assert_eq!(r.known_population, None);
    }
}
