//! Build a self-contained geojson.io link from a captured network and RF result.

mod coverage;

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use serde_json::{Value, json};

use crate::coverage_bands::CoverageColorScale;
use crate::export_job::ExportControl;
use crate::graph::models::NodeId;
use crate::graph::routing::MeshNetwork;
use crate::jobs::{CoverageNodeSummary, HexCell};

const GEOJSON_IO: &str = "https://geojson.io/#data=data:application/json;base64,";
// Bound the finished URL before returning it to the UI or clipboard.
const MAX_URL_BYTES: usize = 64 * 1024;
const MAX_JSON_BYTES: usize = (MAX_URL_BYTES - GEOJSON_IO.len()) / 4 * 3;
const TOO_LARGE: &str = "This map exceeds the 64 KiB link limit. Try fewer nodes or layers, or export a GeoJSON file from File → Export → GIS Data.";
const COVERAGE_RADIUS_STEP: f64 = 1.25;
const MAX_COVERAGE_SCALE: f64 = 128.0;

/// A computed coverage result to draw under the nodes.
pub struct Coverage<'a> {
    pub cells: &'a [HexCell],
    pub contributors: &'a [CoverageNodeSummary],
    /// Grid cell radius of the run that produced `cells`.
    pub resolution_m: f64,
    /// Fade-margin color scale, or `None` when the fills encode categories.
    pub color_scale: Option<CoverageColorScale>,
}

/// The finished link and what it contains.
pub struct ShareLink {
    pub url: String,
    pub nodes: usize,
    pub links: usize,
    pub coverage_areas: usize,
    pub overview_radius_m: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoverageProgress {
    pub radius_m: f64,
    /// Zero for the original coverage grid, then one per larger grid tried.
    pub coarsening_step: usize,
}

struct FittedCoverage {
    url: String,
    area_count: usize,
    overview_radius_m: Option<f64>,
}

/// Builds the link. CPU-bound: call on a worker thread.
pub fn build(
    mesh: &MeshNetwork,
    selected: Option<&HashSet<NodeId>>,
    include_links: bool,
    coverage: Option<Coverage<'_>>,
    control: &ExportControl,
    mut report: impl FnMut(CoverageProgress),
) -> Result<ShareLink, String> {
    let mut collection = UrlCollection::new();
    let mut points = HashMap::new();
    for node in mesh
        .nodes()
        .filter(|node| !node.hidden && selected.is_none_or(|ids| ids.contains(&node.id)))
    {
        control.check()?;
        let point = coordinates(node.lat, node.lon)
            .ok_or_else(|| format!("{} has invalid coordinates.", node.active_name()))?;
        collection.push(
            "Point",
            json!(point),
            json!({ "id": node.id, "name": node.active_name() }),
        )?;
        points.insert(node.id, point);
    }
    if points.is_empty() {
        return Err("There are no visible nodes in this export scope.".into());
    }

    let mut links = 0;
    if include_links {
        for link in mesh.links() {
            control.check()?;
            if let (Some(source), Some(target)) =
                (points.get(&link.source_id), points.get(&link.target_id))
            {
                collection.push(
                    "LineString",
                    json!([source, target]),
                    json!({
                        "source_id": link.source_id,
                        "target_id": link.target_id,
                        "snr_db": link.snr_db,
                        "rsl_dbm": link.rsl_dbm,
                    }),
                )?;
                links += 1;
            }
        }
    }

    let mut share = ShareLink {
        url: collection.url()?,
        nodes: points.len(),
        links,
        coverage_areas: 0,
        overview_radius_m: None,
    };
    if let Some(coverage) = coverage {
        if coverage
            .contributors
            .iter()
            .any(|site| !points.contains_key(&site.id))
        {
            return Err("Coverage includes sites outside this export scope. Recalculate coverage for the sites you want to share, change the node scope, or deselect coverage.".into());
        }
        let samples = coverage::samples(coverage.cells, coverage.color_scale, control)?;
        if !samples.is_empty() {
            let fitted = fit_coverage(
                &collection,
                &samples,
                coverage.resolution_m,
                control,
                &mut report,
            )?;
            share.url = fitted.url;
            share.coverage_areas = fitted.area_count;
            share.overview_radius_m = fitted.overview_radius_m;
        }
    }
    Ok(share)
}

fn fit_coverage(
    topology: &UrlCollection,
    samples: &[coverage::Sample],
    native_radius_m: f64,
    control: &ExportControl,
    report: &mut impl FnMut(CoverageProgress),
) -> Result<FittedCoverage, String> {
    let mut scale = 1.0;
    let mut coarsening_step = 0;
    loop {
        control.check()?;
        let radius_m = native_radius_m * scale;
        report(CoverageProgress {
            radius_m,
            coarsening_step,
        });
        // Rebin the original samples on each trial to avoid compounding losses.
        let grid = coverage::Grid::new(samples, native_radius_m, scale, control)?;
        let overview_radius_m = (coarsening_step > 0).then_some(radius_m);
        if let Some(fitted) = encode_coverage(topology, &grid, overview_radius_m, control)? {
            control.check()?;
            return Ok(fitted);
        }
        if scale == MAX_COVERAGE_SCALE {
            break;
        }
        scale = (scale * COVERAGE_RADIUS_STEP).min(MAX_COVERAGE_SCALE);
        coarsening_step += 1;
    }
    Err("Coverage could not fit in a 64 KiB link. Export it from File → Export → GIS Data as a GeoJSON file.".into())
}

fn encode_coverage(
    topology: &UrlCollection,
    grid: &coverage::Grid,
    overview_radius_m: Option<f64>,
    control: &ExportControl,
) -> Result<Option<FittedCoverage>, String> {
    let Some(areas) = grid.areas(control)?.filter(|areas| !areas.is_empty()) else {
        return Ok(None);
    };
    let mut collection = topology.clone();
    let area_count = areas.iter().map(|area| area.polygons.len()).sum();
    for area in areas {
        control.check()?;
        let (r, g, b, alpha) = area.class.rgba;
        let mut properties = json!({
            "coverage": area.class.label,
            "fill": format!("rgb({r}, {g}, {b})"),
            "fill-opacity": (f64::from(alpha) / 5.1).round() / 100.0,
            "stroke-width": 0,
        });
        if let Some(radius) = overview_radius_m {
            properties["overview_cell_radius_m"] = json!(radius);
        }
        let (kind, rings) = match area.polygons.as_slice() {
            [polygon] => ("Polygon", json!(polygon)),
            polygons => ("MultiPolygon", json!(polygons)),
        };
        if collection.push(kind, rings, properties).is_err() {
            return Ok(None);
        }
    }
    Ok(collection.url().ok().map(|url| FittedCoverage {
        url,
        area_count,
        overview_radius_m,
    }))
}

fn coordinates(lat: f64, lon: f64) -> Option<[f64; 2]> {
    let round = |coordinate: f64| (coordinate * 1_000_000.0).round() / 1_000_000.0;
    ((-90.0..=90.0).contains(&lat) && (-180.0..=180.0).contains(&lon))
        .then(|| [round(lon), round(lat)])
}

#[derive(Clone)]
struct UrlCollection {
    geojson: String,
    has_features: bool,
}

impl UrlCollection {
    fn new() -> Self {
        Self {
            geojson: String::from(r#"{"type":"FeatureCollection","features":["#),
            has_features: false,
        }
    }

    fn push(
        &mut self,
        geometry_type: &str,
        coordinates: Value,
        properties: Value,
    ) -> Result<(), String> {
        if self.has_features {
            self.geojson.push(',');
        }
        let feature = json!({
            "type": "Feature",
            "geometry": { "type": geometry_type, "coordinates": coordinates },
            "properties": properties,
        });
        // geojson.io currently treats decoded Base64 bytes as a string. Keep the
        // payload ASCII so JSON.parse can restore Unicode, including surrogate pairs.
        for ch in feature.to_string().chars() {
            if ch.is_ascii() {
                self.geojson.push(ch);
            } else {
                for unit in ch.encode_utf16(&mut [0; 2]) {
                    let _ = write!(self.geojson, "\\u{unit:04x}");
                }
            }
            if self.geojson.len() + 2 > MAX_JSON_BYTES {
                return Err(TOO_LARGE.into());
            }
        }
        self.has_features = true;
        Ok(())
    }

    fn url(&self) -> Result<String, String> {
        let mut data = self.geojson.clone();
        data.push_str("]}");
        let encoded = STANDARD.encode(data);
        let mut url = GEOJSON_IO.to_owned();
        for byte in encoded.bytes() {
            match byte {
                b'+' => url.push_str("%2B"),
                b'/' => url.push_str("%2F"),
                b'=' => url.push_str("%3D"),
                _ => url.push(char::from(byte)),
            }
        }
        if url.len() > MAX_URL_BYTES {
            return Err(TOO_LARGE.into());
        }
        Ok(url)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::site_finder::{hex_cell_polygon, latlon_to_hex_global};
    use crate::graph::models::{DirectedLink, NodeProfile};
    use serde_json::{Value, json};

    const RADIUS_M: f64 = 100.0;

    fn node(id: NodeId, name: &str, hidden: bool) -> NodeProfile {
        NodeProfile {
            id,
            name: name.into(),
            hidden,
            lat: 47.0 + f64::from(id) / 100.0,
            lon: -122.0,
            ..Default::default()
        }
    }

    fn link(source_id: NodeId, target_id: NodeId) -> DirectedLink {
        DirectedLink {
            source_id,
            target_id,
            path_loss_db: 100.0,
            snr_db: 12.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        }
    }

    fn coverage_cell(dq: i32, dr: i32) -> HexCell {
        let (q, r) = latlon_to_hex_global(47.01, -122.0, RADIUS_M);
        HexCell {
            polygon: hex_cell_polygon(q + dq, r + dr, RADIUS_M).to_vec(),
            color_rgba: (32, 96, 16, 255),
            snr_db: 12.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    fn read_url(url: &str) -> Value {
        let payload = url
            .strip_prefix("https://geojson.io/#data=data:application/json;base64,")
            .unwrap();
        assert!(!payload.contains(['#', '&', '+', '?']));
        let encoded = payload
            .replace("%2B", "+")
            .replace("%2F", "/")
            .replace("%3D", "=");
        let bytes = STANDARD.decode(encoded).unwrap();
        assert!(bytes.is_ascii());
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn share_url_round_trips_mixed_geometry_and_omits_hidden_endpoints() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "Café #1 & 100% + ? 三 😀", false));
        mesh.add_node(node(2, "Ridge", false));
        mesh.add_node(node(3, "Hidden", true));
        mesh.add_link(link(1, 2));
        mesh.add_link(link(2, 3));
        let cells = [coverage_cell(0, 0)];
        let coverage = Coverage {
            cells: &cells,
            contributors: &[CoverageNodeSummary {
                id: 1,
                name: "Café".into(),
            }],
            resolution_m: RADIUS_M,
            color_scale: None,
        };

        let export = build(
            &mesh,
            None,
            true,
            Some(coverage),
            &ExportControl::default(),
            |_| {},
        )
        .unwrap();
        let data = read_url(&export.url);
        assert_eq!(data["type"], "FeatureCollection");
        let features = data["features"].as_array().unwrap();
        assert_eq!(features.len(), 4);
        let first = features
            .iter()
            .find(|f| f["properties"]["id"] == 1)
            .unwrap();
        assert_eq!(first["properties"]["name"], "Café #1 & 100% + ? 三 😀");
        assert_eq!(
            first["geometry"],
            json!({"type":"Point", "coordinates":[-122.0,47.01]})
        );
        let line = features
            .iter()
            .find(|f| f["geometry"]["type"] == "LineString")
            .unwrap();
        assert_eq!(line["properties"]["source_id"], 1);
        assert_eq!(line["properties"]["target_id"], 2);
        assert_eq!(
            line["geometry"]["coordinates"],
            json!([[-122.0, 47.01], [-122.0, 47.02]])
        );
        let polygon = features
            .iter()
            .find(|f| f["geometry"]["type"] == "Polygon")
            .unwrap();
        let ring = polygon["geometry"]["coordinates"][0].as_array().unwrap();
        assert_eq!(ring.len(), 7);
        assert_eq!(ring.first(), ring.last());
        for &(lat, lon) in &cells[0].polygon {
            assert!(ring.contains(&json!(coordinates(lat, lon).unwrap())));
        }
        assert_eq!(polygon["properties"]["coverage"], "RF coverage");
    }

    #[test]
    fn share_url_rejects_coverage_from_outside_selected_nodes() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "One", false));
        mesh.add_node(node(2, "Two", false));
        mesh.add_link(link(1, 2));
        let selected = HashSet::from([1]);
        let cells = [coverage_cell(0, 0)];
        let coverage = Coverage {
            cells: &cells,
            contributors: &[CoverageNodeSummary {
                id: 2,
                name: "Two".into(),
            }],
            resolution_m: RADIUS_M,
            color_scale: None,
        };
        let control = ExportControl::default();
        assert!(
            build(
                &mesh,
                Some(&selected),
                true,
                Some(coverage),
                &control,
                |_| {}
            )
            .is_err()
        );
        let export = build(&mesh, Some(&selected), true, None, &control, |_| {}).unwrap();
        assert_eq!(
            read_url(&export.url)["features"].as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn share_url_fits_large_contiguous_coverage() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "One", false));
        let cells: Vec<_> = (-50..50)
            .flat_map(|dq| (-50..50).map(move |dr| coverage_cell(dq, dr)))
            .collect();
        let coverage = Coverage {
            cells: &cells,
            contributors: &[CoverageNodeSummary {
                id: 1,
                name: "One".into(),
            }],
            resolution_m: RADIUS_M,
            color_scale: None,
        };
        let mut attempts = Vec::new();
        let export = build(
            &mesh,
            None,
            false,
            Some(coverage),
            &ExportControl::default(),
            |progress| attempts.push(progress),
        )
        .unwrap();
        let data = read_url(&export.url);
        assert_eq!(data["features"].as_array().unwrap().len(), 2);
        assert_eq!(data["features"][1]["geometry"]["type"], "Polygon");
        assert!(export.overview_radius_m.is_none());
        assert_eq!(
            attempts,
            [CoverageProgress {
                radius_m: RADIUS_M,
                coarsening_step: 0
            }]
        );
        assert!(export.url.len() < 30_000);
    }

    #[test]
    fn share_url_preserves_an_uncovered_hole_and_a_disconnected_island() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "One", false));
        let cells = [(1, 0), (0, 1), (-1, 1), (-1, 0), (0, -1), (1, -1), (5, 0)]
            .map(|(q, r)| coverage_cell(q, r));
        let coverage = Coverage {
            cells: &cells,
            contributors: &[CoverageNodeSummary {
                id: 1,
                name: "One".into(),
            }],
            resolution_m: RADIUS_M,
            color_scale: None,
        };
        let export = build(
            &mesh,
            None,
            false,
            Some(coverage),
            &ExportControl::default(),
            |_| {},
        )
        .unwrap();
        let data = read_url(&export.url);
        let geometry = &data["features"][1]["geometry"];
        assert_eq!(geometry["type"], "MultiPolygon");
        let polygons = geometry["coordinates"].as_array().unwrap();
        assert_eq!(polygons.len(), 2);
        let donut = polygons
            .iter()
            .find(|polygon| polygon.as_array().unwrap().len() == 2)
            .unwrap();
        let hole = donut[1].as_array().unwrap();
        for (lat, lon) in coverage_cell(0, 0).polygon {
            assert!(hole.contains(&json!(coordinates(lat, lon).unwrap())));
        }
    }

    fn fragmented_cells() -> Vec<HexCell> {
        (-50..50)
            .flat_map(|q| {
                (-50..50).map(move |r| {
                    let mut cell = coverage_cell(q, r);
                    if (q + r) % 2 == 0 {
                        cell.color_rgba = (200, 170, 0, 255);
                    }
                    cell
                })
            })
            .collect()
    }

    #[test]
    fn share_url_reports_each_larger_grid_until_coverage_fits() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "One", false));
        let cells = fragmented_cells();
        let coverage = Coverage {
            cells: &cells,
            contributors: &[CoverageNodeSummary {
                id: 1,
                name: "One".into(),
            }],
            resolution_m: RADIUS_M,
            color_scale: None,
        };
        let mut attempts = Vec::new();
        let export = build(
            &mesh,
            None,
            false,
            Some(coverage),
            &ExportControl::default(),
            |progress| attempts.push(progress),
        )
        .unwrap();
        let radius = export.overview_radius_m.unwrap();
        assert_eq!(
            attempts[0],
            CoverageProgress {
                radius_m: RADIUS_M,
                coarsening_step: 0
            }
        );
        assert_eq!(
            attempts[1],
            CoverageProgress {
                radius_m: 125.0,
                coarsening_step: 1
            }
        );
        for pair in attempts.windows(2) {
            assert_eq!(pair[1].coarsening_step, pair[0].coarsening_step + 1);
            assert!((pair[1].radius_m - pair[0].radius_m * 1.25).abs() < 1e-9);
        }
        assert_eq!(attempts.last().unwrap().radius_m, radius);
        assert!(export.coverage_areas > 0);
        assert!(export.url.len() <= MAX_URL_BYTES);
        let data = read_url(&export.url);
        assert_eq!(
            data["features"][1]["properties"]["overview_cell_radius_m"],
            radius
        );
    }

    #[test]
    fn share_url_can_cancel_during_coarsening() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, "One", false));
        let cells = fragmented_cells();
        let control = ExportControl::default();
        let result = build(
            &mesh,
            None,
            false,
            Some(Coverage {
                cells: &cells,
                contributors: &[],
                resolution_m: RADIUS_M,
                color_scale: None,
            }),
            &control,
            |progress| {
                if progress.coarsening_step == 1 {
                    control.cancel();
                }
            },
        );
        assert_eq!(result.err().as_deref(), Some("Export canceled."));
    }

    #[test]
    fn share_url_rejects_topology_that_exceeds_the_budget() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(node(1, &"x".repeat(MAX_URL_BYTES), false));
        assert!(build(&mesh, None, false, None, &ExportControl::default(), |_| {}).is_err());
    }
}
