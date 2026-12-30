//! Source samples stay in travel order. Geometry drops consecutive repeats only.
//! A date-line crossing splits the display, never the source segment.

use super::jobs::CancellationToken;
use crate::vector_layers::{VectorFeature, VectorGeometry};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};

pub enum RouteSource<'a> {
    Gpx(&'a str),
    GeoJson(&'a str),
    Kml(&'a str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RouteOrigin {
    Track,
    PlannedRoute,
    GeoJson,
    Kml,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteSample {
    pub lat: f64,
    pub lon: f64,
    pub elevation_m: Option<f64>,
    /// Original RFC 3339 time, including its offset and fractional seconds.
    pub time: Option<String>,
}

impl RouteSample {
    pub(crate) fn new(lat: f64, lon: f64, elevation_m: Option<f64>) -> Result<Self, String> {
        if !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
            || elevation_m.is_some_and(|v| !v.is_finite())
        {
            return Err(
                "Invalid route point. Use WGS 84 degrees and finite elevation in metres.".into(),
            );
        }
        Ok(Self {
            lat,
            lon,
            elevation_m,
            time: None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteSegment {
    /// Includes timed stops, even when no distance was traveled.
    pub samples: Vec<RouteSample>,
}

impl RouteSegment {
    pub fn geometry(&self) -> impl Iterator<Item = (f64, f64)> + '_ {
        let mut last = None;
        self.samples
            .iter()
            .map(|s| (s.lat, s.lon))
            .filter(move |&pt| {
                let same = last.is_some_and(|(lat, lon): (f64, f64)| {
                    lat == pt.0 && (lon == pt.1 || (lon - pt.1).abs() == 360.)
                });
                last = Some(pt);
                !same
            })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StudyRoute {
    pub feature_id: String,
    pub name: Option<String>,
    pub origin: RouteOrigin,
    pub segments: Vec<RouteSegment>,
}

impl StudyRoute {
    pub fn has_samples(&self) -> bool {
        self.segments.iter().any(|s| !s.samples.is_empty())
    }
}

#[derive(Debug, PartialEq)]
pub enum RouteError {
    Canceled,
    Invalid(String),
}

impl std::fmt::Display for RouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Canceled => f.write_str("Route import canceled."),
            Self::Invalid(s) => f.write_str(s),
        }
    }
}
impl std::error::Error for RouteError {}

pub fn read_routes(
    input: &RouteSource<'_>,
    cancel: &CancellationToken,
) -> Result<Vec<StudyRoute>, RouteError> {
    let result = crate::vector_layers::decode_vectors(input, cancel.flag());
    if cancel.is_canceled() {
        return Err(RouteError::Canceled);
    }
    result.map(|v| v.routes).map_err(RouteError::Invalid)
}

#[derive(Default)]
pub(crate) struct Decoded {
    pub features: Vec<VectorFeature>,
    pub routes: Vec<StudyRoute>,
    point_count: usize,
}

pub(crate) fn check(cancel: &AtomicBool) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        Err("Vector load canceled.".into())
    } else {
        Ok(())
    }
}

impl Decoded {
    /// The per-feature name and total feature limits bound expanded names to
    /// 25.6 MB even when a single source feature contains many geometries.
    pub(crate) fn push_feature(
        &mut self,
        name: Option<&str>,
        geometry: VectorGeometry,
    ) -> Result<(), String> {
        if name.is_some_and(|s| s.len() > 256) {
            return Err("Vector name exceeds 256 bytes.".into());
        }
        if self.features.len() >= 100_000 {
            return Err("Vector layer exceeds 100,000 features.".into());
        }
        self.features.push(VectorFeature {
            name: name.map(str::to_owned),
            geometry,
        });
        Ok(())
    }

    pub(crate) fn count_point(&mut self, cancel: &AtomicBool) -> Result<(), String> {
        check(cancel)?;
        self.point_count += 1;
        if self.point_count > 100_000 {
            return Err("Vector input exceeds 100,000 points.".into());
        }
        Ok(())
    }

    pub(crate) fn add(&mut self, route: StudyRoute, cancel: &AtomicBool) -> Result<(), String> {
        if route.segments.is_empty() && route.origin != RouteOrigin::Track {
            return Ok(());
        }
        if route.name.as_ref().is_some_and(|n| n.len() > 256) || route.feature_id.len() > 256 {
            return Err("Route name or ID exceeds 256 bytes.".into());
        }
        for seg in &route.segments {
            let mut points = Vec::<(f64, f64)>::new();
            let mut emit = |points: Vec<_>| -> Result<(), String> {
                if points.len() >= 2 {
                    self.push_feature(
                        route.name.as_deref(),
                        VectorGeometry::LineString { points },
                    )?;
                }
                Ok(())
            };
            for sample in &seg.samples {
                check(cancel)?;
                let (lat, lon) = (sample.lat, sample.lon);
                if let Some(&(y, x)) = points.last() {
                    let delta: f64 = lon - x;
                    if delta.abs() > 180. {
                        let edge = 180. * x.signum();
                        let span = delta + 2. * edge;
                        let crossing = if span == 0. {
                            y
                        } else {
                            y + (lat - y) * ((edge - x) / span)
                        };
                        if x != edge {
                            points.push((crossing, edge));
                        }
                        emit(std::mem::take(&mut points))?;
                        points.push((crossing, -edge));
                    }
                }
                if points.last() != Some(&(lat, lon)) {
                    points.push((lat, lon));
                }
            }
            emit(points)?;
        }
        self.routes.push(route);
        Ok(())
    }
}
pub(crate) fn gpx(raw: &str, cancel: &AtomicBool) -> Result<Decoded, String> {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_str(raw);
    reader.config_mut().expand_empty_elements = true;
    let mut decoded = Decoded::default();
    let mut stack = Vec::<String>::new();
    let mut root = false;
    let mut route = None::<StudyRoute>;
    let mut point = None;
    let mut waypoint_name = None;
    let mut text = String::new();
    let mut ordinal = 0;
    let mut segment_count = 0;
    loop {
        check(cancel)?;
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(el) => {
                if stack.len() >= 32 || el.name().as_ref().len() > 128 {
                    return Err("GPX nesting or tag length exceeded.".into());
                }
                let local = el.local_name();
                let tag = std::str::from_utf8(local.as_ref()).map_err(|e| e.to_string())?;
                let parent = stack.last().map(String::as_str);
                match (parent, tag) {
                    (None, "gpx") if !root => root = true,
                    (None, _) => return Err("Expected one GPX document.".into()),
                    (Some("gpx"), "trk" | "rte") => {
                        ordinal += 1;
                        if ordinal > 100_000 {
                            return Err("Too many GPX features.".into());
                        }
                        route = Some(StudyRoute {
                            feature_id: format!("{tag}-{ordinal}"),
                            name: None,
                            origin: if tag == "trk" {
                                RouteOrigin::Track
                            } else {
                                RouteOrigin::PlannedRoute
                            },
                            segments: Vec::new(),
                        });
                    }
                    (Some("trk"), "trkseg") => {
                        let Some(r) = route.as_mut() else {
                            return Err("Invalid track segment.".into());
                        };
                        segment_count += 1;
                        if segment_count > 100_000 {
                            return Err("Too many GPX segments.".into());
                        }
                        r.segments.push(RouteSegment {
                            samples: Vec::new(),
                        });
                    }
                    (Some("gpx"), "wpt") | (Some("trkseg"), "trkpt") | (Some("rte"), "rtept") => {
                        decoded.count_point(cancel)?;
                        let mut lat = None;
                        let mut lon = None;
                        for attr in el.attributes() {
                            let a = attr.map_err(|e| e.to_string())?;
                            let value = || std::str::from_utf8(&a.value).ok()?.parse().ok();
                            match a.key.as_ref() {
                                b"lat" => lat = value(),
                                b"lon" => lon = value(),
                                _ => {}
                            }
                        }
                        point = RouteSample::new(
                            lat.unwrap_or(f64::NAN),
                            lon.unwrap_or(f64::NAN),
                            None,
                        )
                        .ok();
                        if point.is_none() && tag != "wpt" {
                            return Err(format!(
                                "Invalid GPX {tag} at point {}. Check latitude and longitude in degrees.",
                                decoded.point_count
                            ));
                        }
                    }
                    (_, "trk" | "rte" | "trkseg" | "trkpt" | "rtept" | "wpt" | "gpx") => {
                        return Err(format!("Misplaced GPX {tag}."));
                    }
                    _ => {}
                }
                stack.push(tag.into());
                text.clear();
            }
            Event::Text(t) => {
                text.push_str(std::str::from_utf8(t.as_ref()).map_err(|e| e.to_string())?)
            }
            Event::CData(t) => {
                text.push_str(std::str::from_utf8(t.as_ref()).map_err(|e| e.to_string())?)
            }
            Event::GeneralRef(r) => {
                let key = std::str::from_utf8(r.as_ref()).map_err(|e| e.to_string())?;
                text.push_str(
                    &quick_xml::escape::unescape(&format!("&{key};")).map_err(|e| e.to_string())?,
                );
            }
            Event::End(_) => {
                let tag = stack.pop().ok_or("Unexpected GPX end tag.")?;
                let parent = stack.last().map(String::as_str);
                let val = text.trim();
                match (parent, tag.as_str()) {
                    (Some("trk" | "rte" | "wpt"), "name") if !val.is_empty() => {
                        if val.len() > 256 {
                            return Err("GPX name exceeds 256 bytes.".into());
                        }
                        if let Some(r) = route.as_mut() {
                            r.name = Some(val.into())
                        } else {
                            waypoint_name = Some(val.into())
                        }
                    }
                    (Some("trkpt" | "rtept"), "time") => {
                        chrono::DateTime::parse_from_rfc3339(val)
                            .map_err(|_| "Invalid GPX timestamp. Include a UTC offset.")?;
                        if let Some(p) = point.as_mut() {
                            p.time = Some(val.into())
                        }
                    }
                    (Some("trkpt" | "rtept"), "ele") => {
                        let ele = val
                            .parse::<f64>()
                            .ok()
                            .filter(|e| e.is_finite())
                            .ok_or("Invalid GPX elevation in metres.")?;
                        if let Some(p) = point.as_mut() {
                            p.elevation_m = Some(ele)
                        }
                    }
                    (_, "wpt") => {
                        let name = waypoint_name.take();
                        if let Some(p) = point.take() {
                            decoded.features.push(VectorFeature {
                                name,
                                geometry: VectorGeometry::Point {
                                    lat: p.lat,
                                    lon: p.lon,
                                },
                            })
                        }
                    }
                    (_, "trkpt" | "rtept") => {
                        let r = route.as_mut().ok_or("Missing GPX route.")?;
                        if tag == "rtept" && r.segments.is_empty() {
                            r.segments.push(RouteSegment {
                                samples: Vec::new(),
                            })
                        }
                        r.segments
                            .last_mut()
                            .ok_or("Missing GPX segment.")?
                            .samples
                            .push(point.take().ok_or("Missing GPX point.")?);
                    }
                    (_, "trk" | "rte") => {
                        // Keep empty slots so a referenced segment retains its source ordinal.
                        let r = route.take().ok_or("Missing GPX track.")?;
                        decoded.add(r, cancel)?;
                    }
                    _ => {}
                }
                text.clear();
            }
            Event::DocType(_) => return Err("GPX document types are unsupported.".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    if !root || !stack.is_empty() {
        return Err("Incomplete GPX document.".into());
    }
    Ok(decoded)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vector_layers::{VectorGeometry, parse_gpx};

    const MIXED: &str = r#"<gpx>
        <wpt lat="50" lon="2"><name>Stop</name></wpt>
        <trk><name>Track</name>
        <trkseg><trkpt lat="80" lon="1"><ele>7</ele><time>2020-01-01T00:00:00Z</time></trkpt>
        <trkpt lat="80" lon="1"><time>2020-01-01T00:01:00Z</time></trkpt>
        <trkpt lat="80" lon="2"/></trkseg>
        <trkseg><trkpt lat="70" lon="3"/><trkpt lat="70" lon="4"/></trkseg>
        </trk>
        <rte><name>Plan</name><rtept lat="20" lon="3"/><rtept lat="40" lon="4"/></rte></gpx>"#;

    #[test]
    fn route_gpx_segments() {
        let features = parse_gpx(MIXED).unwrap();
        let lines = |name| {
            features
                .iter()
                .filter_map(|f| match &f.geometry {
                    VectorGeometry::LineString { points } if f.name.as_deref() == Some(name) => {
                        Some(points)
                    }
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let track_segments = lines("Track");
        let routes = lines("Plan");
        assert_eq!((track_segments.len(), routes.len()), (2, 1));
        assert_eq!(track_segments[0], &[(80., 1.), (80., 2.)]);
        assert_eq!(track_segments[1], &[(70., 3.), (70., 4.)]);
        assert_eq!(features.len(), 4);
    }

    #[test]
    fn route_samples_keep_stops_and_provenance() {
        let routes = read_routes(&RouteSource::Gpx(MIXED), &CancellationToken::new()).unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].origin, RouteOrigin::Track);
        assert_eq!(routes[1].origin, RouteOrigin::PlannedRoute);
        let first = &routes[0].segments[0];
        assert_eq!(first.samples.len(), 3);
        assert_eq!(first.samples[0].elevation_m, Some(7.));
        assert_eq!(
            first.samples[1].time.as_deref(),
            Some("2020-01-01T00:01:00Z")
        );
        assert_eq!(first.geometry().count(), 2);
    }

    #[test]
    fn route_lines_keep_ids_and_split_display_at_date_line() {
        let json = r#"{"type":"Feature","id":7,"geometry":{"type":"MultiLineString","coordinates":[[[179,80,12],[-179,82]],[[2,3],[2,4],[2,3]]]}}"#;
        let routes = read_routes(&RouteSource::GeoJson(json), &CancellationToken::new()).unwrap();
        assert_eq!(routes[0].feature_id, "7");
        assert_eq!(routes[0].segments.len(), 2);
        assert_eq!(routes[0].segments[1].geometry().count(), 3);
        assert_eq!(routes[0].segments[0].samples[0].elevation_m, Some(12.));
        let lines = crate::vector_layers::parse_geojson(json).unwrap();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0].geometry,
            VectorGeometry::LineString {
                points: vec![(80., 179.), (81., 180.)]
            }
        );
        assert_eq!(
            lines[1].geometry,
            VectorGeometry::LineString {
                points: vec![(81., -180.), (82., -179.)]
            }
        );
        let kml = r#"<Placemark id="road"><LineString><coordinates>2,4,12 3,5</coordinates></LineString></Placemark>"#;
        let lines = read_routes(&RouteSource::Kml(kml), &CancellationToken::new()).unwrap();
        assert_eq!(lines[0].feature_id, "road");
        assert_eq!(lines[0].segments[0].samples[0].elevation_m, Some(12.));
    }

    #[test]
    fn route_rejects_bad_legs_and_canceled_input() {
        for source in [
            RouteSource::Gpx(
                r#"<gpx><rte><rtept lat="1" lon="1"/><rtept lat="NaN" lon="2"/><rtept lat="1" lon="3"/></rte></gpx>"#,
            ),
            RouteSource::GeoJson(r#"{"type":"LineString","coordinates":[[0,0],[1,91],[2,2]]}"#),
            RouteSource::Kml("<LineString><coordinates>0,0 bad 1,2</coordinates></LineString>"),
        ] {
            assert!(matches!(
                read_routes(&source, &CancellationToken::new()),
                Err(RouteError::Invalid(_))
            ));
        }
        let token = CancellationToken::new();
        token.cancel();
        assert_eq!(
            read_routes(&RouteSource::Gpx(MIXED), &token),
            Err(RouteError::Canceled)
        );
    }

    #[test]
    fn route_selection_survives_reference_and_embedding() {
        use crate::vector_layers::{RouteSelection, VectorOverlay, load_vector_file};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("example.gpx");
        std::fs::write(&path, MIXED).unwrap();
        let mut layer = load_vector_file(&path).unwrap();
        layer.route_selection = Some(RouteSelection {
            index: 0,
            feature_id: "trk-1".into(),
            segment: Some(1),
        });
        let cancel = AtomicBool::new(false);
        let mut layer = layer.into_selected(&cancel).unwrap();
        assert_eq!(layer.features.len(), 2);
        assert_eq!(
            layer.features[1].geometry,
            VectorGeometry::LineString {
                points: vec![(70., 3.), (70., 4.)]
            }
        );
        let json = serde_json::to_string(&layer).unwrap();
        assert!(!json.contains("samples"));
        let mut loaded: VectorOverlay = serde_json::from_str(&json).unwrap();
        loaded
            .resolve_reference_with(&path, &cancel, &|_| Ok(()))
            .unwrap();
        assert_eq!(layer, loaded);
        layer.set_embedded(true).unwrap();
        let embedded = serde_json::to_string(&layer).unwrap();
        assert_eq!(layer, serde_json::from_str(&embedded).unwrap());
        assert!(!embedded.contains("2020-01-01"));
        let legacy: VectorOverlay = serde_json::from_str(
            r#"{"features":[{"name":null,"geometry":{"LineString":{"points":[[1,2],[3,4]]}}}]}"#,
        )
        .unwrap();
        assert!(legacy.routes_v1.is_none());
        assert_eq!(legacy.features.len(), 1);
    }

    #[test]
    fn review_expansion_name_budget() {
        let large = "x".repeat(257);
        let geo = format!(
            r#"{{"type":"Feature","properties":{{"name":"{large}"}},"geometry":{{"type":"MultiPoint","coordinates":[[1,2],[3,4]]}}}}"#
        );
        assert!(crate::vector_layers::parse_geojson(&geo).is_err());
        let kml = format!(
            "<Placemark><name>{large}</name><Point><coordinates>1,2</coordinates></Point></Placemark>"
        );
        assert!(crate::vector_layers::parse_kml(&kml).is_err());
    }

    #[test]
    fn review_geojson_budget_before_expansion() {
        let pts = "[1,2],".repeat(100_000);
        let geo = format!(r#"{{"type":"Polygon","coordinates":[[{pts}[3,4]]]}}"#);
        assert!(crate::vector_layers::parse_geojson(&geo).is_err());
    }

    #[test]
    fn review_kml_requires_exact_end_names_and_bounded_attributes() {
        use crate::vector_layers::parse_kml;
        for end in ["other:LineString", "linestring"] {
            let xml = format!("<LineString><coordinates>1,2 3,4</coordinates></{end}>");
            assert!(parse_kml(&xml).is_err());
        }
        let attrs = (0..65).map(|i| format!(" a{i}='x'")).collect::<String>();
        let xml =
            format!("<Placemark{attrs}><Point><coordinates>1,2</coordinates></Point></Placemark>");
        assert!(parse_kml(&xml).unwrap_err().contains("64 attributes"));
    }

    #[test]
    fn review_kml_rejects_truncated_tail() {
        let data = "<Placemark><LineString><coordinates>1,2 3,4</coordinates></LineString><LineString><coordinates>3,4 5,6</coordinates></Placemark>";
        assert!(crate::vector_layers::parse_kml(data).is_err());
    }

    #[test]
    fn review_kml_excludes_comments() {
        let data = "<Placemark><!--<LineString><coordinates>1,2 3,4</coordinates></LineString>--><LineString><coordinates>3,4 5,6</coordinates></LineString></Placemark>";
        let lines = crate::vector_layers::parse_kml(data).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(
            lines[0].geometry,
            VectorGeometry::LineString {
                points: vec![(4., 3.), (6., 5.)]
            }
        );
    }

    #[test]
    fn review_gpx_ordinal_survives_empty_segment_becoming_populated() {
        use crate::vector_layers::{RouteSelection, VectorOverlay, load_vector_file};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ordinal.gpx");
        let raw = MIXED.replacen("<trkseg>", "<trkseg/><trkseg>", 1);
        std::fs::write(&path, &raw).unwrap();
        let mut file = load_vector_file(&path).unwrap();
        let route = &file.routes_v1.as_ref().unwrap()[0];
        let index = route
            .segments
            .iter()
            .position(|s| s.samples.first().is_some_and(|p| p.lat == 70.))
            .unwrap();
        file.route_selection = Some(RouteSelection {
            index: 0,
            feature_id: route.feature_id.clone(),
            segment: Some(index),
        });
        let cancel = AtomicBool::new(false);
        let file = file.into_selected(&cancel).unwrap();
        let mut restored: VectorOverlay =
            serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        std::fs::write(
            &path,
            raw.replace(
                "<trkseg/>",
                r#"<trkseg><trkpt lat="1" lon="1"/><trkpt lat="1" lon="2"/></trkseg>"#,
            ),
        )
        .unwrap();
        restored
            .resolve_reference_with(&path, &cancel, &|_| Ok(()))
            .unwrap();
        assert_eq!(file.features, restored.features);
    }
}
