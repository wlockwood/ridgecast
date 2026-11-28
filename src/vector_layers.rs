//! Vector Overlays module supporting GeoJSON, KML, KMZ, and GPX spatial layer decoders.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Storage mode for custom vector reference layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VectorStorageMode {
    /// Vector geometry is stored directly inside the `.rcast` project file for portability.
    #[default]
    Embedded,
    /// Vector geometry is referenced on disk via file path to keep project files small.
    ReferencedPath(PathBuf),
}

/// Geometry types supported for map canvas vector rendering.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum VectorGeometry {
    Point {
        lat: f64,
        lon: f64,
    },
    LineString {
        points: Vec<(f64, f64)>,
    },
    Polygon {
        exterior: Vec<(f64, f64)>,
        interiors: Vec<Vec<(f64, f64)>>,
    },
}

/// A spatial feature containing optional metadata name and vector geometry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorFeature {
    pub name: Option<String>,
    pub geometry: VectorGeometry,
}

/// A spatial reference overlay containing a collection of features and styling properties.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct VectorOverlay {
    pub id: String,
    pub name: String,
    pub enabled: bool,
    pub storage_mode: VectorStorageMode,
    /// Original source, retained when switching to embedded storage.
    pub source_path: Option<PathBuf>,
    pub stroke_color: [u8; 4],
    pub stroke_width: f32,
    pub fill_color: [u8; 4],
    #[serde(deserialize_with = "deserialize_features")]
    pub features: std::sync::Arc<Vec<VectorFeature>>,
    #[serde(skip)]
    pub load_error: Option<String>,
}

fn deserialize_features<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<std::sync::Arc<Vec<VectorFeature>>, D::Error> {
    Vec::<VectorFeature>::deserialize(deserializer).map(std::sync::Arc::new)
}

impl PartialEq for VectorOverlay {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
            && self.name == other.name
            && self.enabled == other.enabled
            && self.storage_mode == other.storage_mode
            && self.source_path == other.source_path
            && self.stroke_color == other.stroke_color
            && self.stroke_width == other.stroke_width
            && self.fill_color == other.fill_color
            && (std::sync::Arc::ptr_eq(&self.features, &other.features)
                || self.features == other.features)
    }
}

impl Serialize for VectorOverlay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Hand-written so referenced layers omit their geometry (it is reloaded from disk) and
        // `load_error` is never written. The count below is the number of fields written.
        let mut out = serializer.serialize_struct("VectorOverlay", 9)?;
        out.serialize_field("id", &self.id)?;
        out.serialize_field("name", &self.name)?;
        out.serialize_field("enabled", &self.enabled)?;
        out.serialize_field("storage_mode", &self.storage_mode)?;
        out.serialize_field("source_path", &self.source_path)?;
        out.serialize_field("stroke_color", &self.stroke_color)?;
        out.serialize_field("stroke_width", &self.stroke_width)?;
        out.serialize_field("fill_color", &self.fill_color)?;
        let geometry = if self.storage_mode == VectorStorageMode::Embedded {
            self.features.as_slice()
        } else {
            &[]
        };
        out.serialize_field("features", geometry)?;
        out.end()
    }
}

impl VectorOverlay {
    /// Switches between embedding geometry in the project and referencing the source file.
    /// Referencing needs a known source path (remembered from a prior reference or import);
    /// without one this returns `Err` and leaves the mode unchanged.
    pub fn set_embedded(&mut self, embedded: bool) -> Result<(), String> {
        if let VectorStorageMode::ReferencedPath(path) = &self.storage_mode {
            self.source_path = Some(path.clone());
        }
        self.storage_mode =
            if embedded {
                VectorStorageMode::Embedded
            } else {
                VectorStorageMode::ReferencedPath(self.source_path.clone().ok_or_else(|| {
                    "Choose a source file before referencing this layer.".to_string()
                })?)
            };
        Ok(())
    }

    /// Resolve references on a worker. Missing layers remain authored and relinkable.
    ///
    /// A relative reference is resolved against the project file's folder and the absolute path
    /// is stored back. A failed load is not an `Err`: it empties the features and records
    /// `load_error`. `Err` means only that `cancel` was set. Embedded layers are a no-op.
    /// References to network shares and devices are refused; see
    /// [`crate::path_safety`].
    pub fn resolve_reference(
        &mut self,
        project: &Path,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<(), String> {
        self.resolve_reference_with(
            project,
            cancel,
            &crate::path_safety::refuse_remote_reference,
        )
    }

    /// Resolve references, reading only paths `allow` accepts.
    ///
    /// The reference comes from the network file, which may have been written by
    /// someone else, so `allow` runs before the path is touched at all. A refused
    /// reference is kept, with the reason as its load error, exactly as a missing
    /// file would be: the layer stays authored and relinkable.
    pub fn resolve_reference_with(
        &mut self,
        project: &Path,
        cancel: &std::sync::atomic::AtomicBool,
        allow: &dyn Fn(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        let VectorStorageMode::ReferencedPath(reference) = &self.storage_mode else {
            return Ok(());
        };
        let path = if reference.is_absolute() {
            reference.clone()
        } else {
            project
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(reference)
        };
        self.source_path = Some(path.clone());
        self.storage_mode = VectorStorageMode::ReferencedPath(path.clone());
        match allow(&path).and_then(|()| load_vector_file_cancellable(&path, cancel)) {
            Ok(loaded) => {
                self.features = loaded.features;
                self.load_error = None;
            }
            Err(error) => {
                self.features = Default::default();
                self.load_error = Some(error);
            }
        }
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Vector load canceled.".into());
        }
        Ok(())
    }
}

impl Default for VectorOverlay {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: "Vector Overlay".to_string(),
            enabled: true,
            storage_mode: VectorStorageMode::Embedded,
            source_path: None,
            stroke_color: [0, 120, 215, 220], // Crisp blue outline
            stroke_width: 2.0,
            fill_color: [0, 120, 215, 60], // Semi-transparent fill
            features: Default::default(),
            load_error: None,
        }
    }
}

/// Load and parse a vector file (GeoJSON, KML, KMZ, GPX) from disk into a [`VectorOverlay`].
pub fn load_vector_file(path: &Path) -> Result<VectorOverlay, String> {
    load_vector_file_cancellable(path, &std::sync::atomic::AtomicBool::new(false))
}

/// Cancellable form of `load_vector_file`; `cancel` is polled during reads and parsing. The new
/// overlay references its source file and has a generated id. Errors include unsupported
/// extensions, files over 50 MiB, more than 100,000 features, and files with no usable geometry.
/// Blocking file I/O; call from a worker.
pub fn load_vector_file_cancellable(
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<VectorOverlay, String> {
    use std::sync::atomic::Ordering;
    if cancel.load(Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    let size = std::fs::metadata(path)
        .map_err(|error| format!("Cannot read {}: {error}", path.display()))?
        .len();
    if size > 50 * 1024 * 1024 {
        return Err("Vector input exceeds the 50 MiB limit.".into());
    }
    let ext = path
        .extension()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();

    let name = path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "Imported Overlay".to_string());

    let (features, format_name) = match ext.as_str() {
        "geojson" | "json" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read GeoJSON file: {e}"))?;
            (parse_geojson_cancellable(&content, cancel)?, "GeoJSON")
        }
        "kml" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read KML file: {e}"))?;
            (parse_kml_cancellable(&content, cancel)?, "KML")
        }
        "kmz" => {
            let content = extract_kmz(path, cancel)?;
            (parse_kml_cancellable(&content, cancel)?, "KMZ")
        }
        "gpx" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read GPX file: {e}"))?;
            (parse_gpx_cancellable(&content, cancel)?, "GPX")
        }
        _ => return Err(format!("Unsupported vector format extension: .{ext}")),
    };

    if cancel.load(Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    if features.len() > 100_000 {
        return Err("Vector layer exceeds the 100,000 feature limit.".into());
    }
    if features.is_empty() {
        return Err(format!(
            "No valid spatial geometries found in {format_name} file."
        ));
    }

    // The suffix is unique within this process, so same-named files get distinct ids.
    let id = format!("vec_{}_{}", name, rand_suffix());
    Ok(VectorOverlay {
        id,
        name,
        enabled: true,
        storage_mode: VectorStorageMode::ReferencedPath(path.to_path_buf()),
        source_path: Some(path.to_path_buf()),
        features: features.into(),
        ..Default::default()
    })
}

/// Reads a UTF-8 text file in 64 KiB chunks, failing at the 50 MiB cap or on cancel. Invalid
/// UTF-8 is an error rather than lossy-decoded.
fn read_vector_text(
    path: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> std::io::Result<String> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(std::io::Error::other("Vector load canceled."));
        }
        let count = file.read(&mut chunk)?;
        if count == 0 {
            break;
        }
        if bytes.len() + count > 50 * 1024 * 1024 {
            return Err(std::io::Error::other(
                "Vector input exceeds the 50 MiB limit.",
            ));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    String::from_utf8(bytes).map_err(std::io::Error::other)
}

/// Equatorial radius used by the EPSG:3857 spherical Mercator projection.
const WEB_MERCATOR_RADIUS_M: f64 = 6_378_137.0;

/// Convert EPSG:3857 Web Mercator meters into EPSG:4326 WGS84 degrees,
/// returned as `(lat, lon)`.
pub fn web_mercator_to_wgs84(x: f64, y: f64) -> (f64, f64) {
    let lon = (x / WEB_MERCATOR_RADIUS_M).to_degrees();
    let lat =
        (2.0 * (y / WEB_MERCATOR_RADIUS_M).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
    (lat, lon)
}

/// Interpret a raw `(x, y)` coordinate pair as WGS84 `(lat, lon)` degrees.
///
/// Files exported by web mapping stacks (Mapbox, Leaflet, ArcGIS Web) carry
/// EPSG:3857 meters rather than degrees. Anything outside geographic bounds is
/// unprojected from Web Mercator before validation, so those files import
/// instead of being rejected as out-of-range. Returns `None` when the pair is
/// still not a usable geographic position.
fn to_wgs84(x: f64, y: f64) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }

    // Heuristic: values that cannot be degrees must be meters. Mercator coordinates within
    // 180 x 90 m of the origin are indistinguishable from degrees and are read as degrees.
    let (lat, lon) = if x.abs() > 180.0 || y.abs() > 90.0 {
        web_mercator_to_wgs84(x, y)
    } else {
        (y, x)
    };

    if lat.is_finite()
        && lon.is_finite()
        && (-90.0..=90.0).contains(&lat)
        && (-180.0..=180.0).contains(&lon)
    {
        Some((lat, lon))
    } else {
        None
    }
}

/// Unique-per-process id suffix: the clock's seconds and sub-second nanoseconds plus a process-wide
/// counter, so two imports in the same instant (or after a clock step) still differ. Not random.
fn rand_suffix() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{:x}{:08x}{:04x}",
        now.as_secs(),
        now.subsec_nanos(),
        sequence
    )
}

/// Returns the text of the first `.kml` entry in a KMZ archive, bounded to 50 MiB both by the
/// declared size and while reading (a zip can lie about its size).
fn extract_kmz(path: &Path, cancel: &std::sync::atomic::AtomicBool) -> Result<String, String> {
    use std::io::Read;
    let file = std::fs::File::open(path).map_err(|e| format!("Failed to open KMZ archive: {e}"))?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(|e| format!("Failed to parse KMZ zip archive: {e}"))?;

    for i in 0..archive.len() {
        let zip_file = archive
            .by_index(i)
            .map_err(|e| format!("Zip entry read error: {e}"))?;

        if zip_file.name().to_ascii_lowercase().ends_with(".kml") {
            if zip_file.size() > 50 * 1024 * 1024 {
                return Err("KMZ KML exceeds the 50 MiB limit.".into());
            }
            let mut reader = zip_file.take(50 * 1024 * 1024 + 1);
            let mut bytes = Vec::new();
            let mut buffer = [0u8; 64 * 1024];
            loop {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err("Vector load canceled.".into());
                }
                let count = reader
                    .read(&mut buffer)
                    .map_err(|error| error.to_string())?;
                if count == 0 {
                    break;
                }
                if bytes.len() + count > 50 * 1024 * 1024 {
                    return Err("KMZ KML exceeds the 50 MiB limit.".into());
                }
                bytes.extend_from_slice(&buffer[..count]);
            }
            return String::from_utf8(bytes).map_err(|error| error.to_string());
        }
    }
    Err("KMZ archive does not contain a .kml document.".to_string())
}

// ---------------------------------------------------------------------------
// GeoJSON Parser
// ---------------------------------------------------------------------------

/// Parses GeoJSON text into features. Supports Point, LineString and Polygon (including inside
/// Feature, FeatureCollection and GeometryCollection). Other geometry types are skipped, a
/// polygon keeps its exterior ring and any interior rings (holes), and invalid coordinates are
/// discarded individually. Names come from the `name`, `title` or `label` property.
pub fn parse_geojson(geojson_str: &str) -> Result<Vec<VectorFeature>, String> {
    parse_geojson_cancellable(geojson_str, &std::sync::atomic::AtomicBool::new(false))
}
fn parse_geojson_cancellable(
    geojson_str: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<VectorFeature>, String> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    let root: serde_json::Value =
        serde_json::from_str(geojson_str).map_err(|e| format!("Invalid GeoJSON syntax: {e}"))?;

    let mut features = Vec::new();
    parse_geojson_value(&root, &mut features, cancel);
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    Ok(features)
}

fn parse_geojson_value(
    value: &serde_json::Value,
    out: &mut Vec<VectorFeature>,
    cancel: &std::sync::atomic::AtomicBool,
) {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) || out.len() > 100_000 {
        return;
    }
    let type_str = value
        .get("type")
        .and_then(|t| t.as_str())
        .unwrap_or_default();

    match type_str {
        "FeatureCollection" => {
            if let Some(feats) = value.get("features").and_then(|f| f.as_array()) {
                for f in feats {
                    parse_geojson_value(f, out, cancel);
                }
            }
        }
        "Feature" => {
            let name = value
                .get("properties")
                .and_then(|p| {
                    p.get("name")
                        .or_else(|| p.get("title"))
                        .or_else(|| p.get("label"))
                })
                .and_then(|n| n.as_str())
                .map(|s| s.to_string());
            if let Some(geom) = value.get("geometry") {
                for geometry in parse_geojson_geometry(geom) {
                    out.push(VectorFeature {
                        name: name.clone(),
                        geometry,
                    });
                }
            }
        }
        "GeometryCollection" => {
            if let Some(geoms) = value.get("geometries").and_then(|g| g.as_array()) {
                for g in geoms {
                    for geometry in parse_geojson_geometry(g) {
                        out.push(VectorFeature {
                            name: None,
                            geometry,
                        });
                    }
                }
            }
        }
        _ => {
            for geometry in parse_geojson_geometry(value) {
                out.push(VectorFeature {
                    name: None,
                    geometry,
                });
            }
        }
    }
}

/// The geometries in one GeoJSON geometry object. `Multi*` types expand into one geometry per
/// part (each becomes its own feature); unknown types and unusable parts yield nothing.
fn parse_geojson_geometry(val: &serde_json::Value) -> Vec<VectorGeometry> {
    let (Some(geom_type), Some(coords)) = (
        val.get("type").and_then(|t| t.as_str()),
        val.get("coordinates"),
    ) else {
        return Vec::new();
    };
    match geom_type {
        "Point" => geojson_point(coords).into_iter().collect(),
        "LineString" => geojson_line(coords).into_iter().collect(),
        "Polygon" => geojson_polygon(coords).into_iter().collect(),
        "MultiPoint" => parts(coords).filter_map(geojson_point).collect(),
        "MultiLineString" => parts(coords).filter_map(geojson_line).collect(),
        "MultiPolygon" => parts(coords).filter_map(geojson_polygon).collect(),
        _ => Vec::new(),
    }
}

/// The parts of a `Multi*` geometry's `coordinates`; nothing if it is not an array.
fn parts(coords: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    coords.as_array().into_iter().flatten()
}

fn geojson_point(coords: &serde_json::Value) -> Option<VectorGeometry> {
    let (lat, lon) = parse_coord(coords)?;
    Some(VectorGeometry::Point { lat, lon })
}

fn geojson_line(coords: &serde_json::Value) -> Option<VectorGeometry> {
    Some(VectorGeometry::LineString {
        points: parse_coord_list(coords)?,
    })
}

fn geojson_polygon(coords: &serde_json::Value) -> Option<VectorGeometry> {
    let rings = coords.as_array()?;
    let exterior = parse_coord_list(rings.first()?)?;
    // Holes that lose all their points to invalid coordinates are dropped, not fatal.
    let interiors = rings[1..].iter().filter_map(parse_coord_list).collect();
    Some(VectorGeometry::Polygon {
        exterior,
        interiors,
    })
}

fn parse_coord(val: &serde_json::Value) -> Option<(f64, f64)> {
    let arr = val.as_array()?;
    if arr.len() >= 2 {
        to_wgs84(arr[0].as_f64()?, arr[1].as_f64()?)
    } else {
        None
    }
}

fn parse_coord_list(val: &serde_json::Value) -> Option<Vec<(f64, f64)>> {
    let arr = val.as_array()?;
    let mut res = Vec::with_capacity(arr.len());
    for item in arr {
        if let Some(pt) = parse_coord(item) {
            res.push(pt);
        }
    }
    if res.is_empty() { None } else { Some(res) }
}

// ---------------------------------------------------------------------------
// KML Parser
// ---------------------------------------------------------------------------

/// Parses KML text into features with a lightweight tag scan, not a full XML parser: each
/// `<Placemark>` yields a polygon (with its `<innerBoundaryIs>` holes), line or point. Tag matching is
/// ASCII-case-insensitive so byte offsets in the lowercased copy equal those in the original,
/// which Unicode lowercasing would not guarantee.
pub fn parse_kml(kml_str: &str) -> Result<Vec<VectorFeature>, String> {
    parse_kml_cancellable(kml_str, &std::sync::atomic::AtomicBool::new(false))
}
fn parse_kml_cancellable(
    kml_str: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<VectorFeature>, String> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    let mut features = Vec::new();
    let lower = kml_str.to_ascii_lowercase();

    // Fast XML tag extraction for KML placemarks
    let mut search_idx = 0;
    while let Some(pm_start) = lower[search_idx..].find("<placemark") {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Vector load canceled.".into());
        }
        if features.len() > 100_000 {
            return Err("Vector layer exceeds the 100,000 feature limit.".into());
        }
        let abs_start = search_idx + pm_start;
        let (chunk, next_search_idx) = if let Some(pm_end) = lower[abs_start..].find("</placemark>")
        {
            let abs_end = abs_start + pm_end + 12;
            (&kml_str[abs_start..abs_end], abs_end)
        } else if let Some(gt_end) = lower[abs_start..].find('>') {
            let abs_end = abs_start + gt_end + 1;
            (&kml_str[abs_start..abs_end], abs_end)
        } else {
            break;
        };
        search_idx = next_search_idx;

        let name = extract_xml_tag(chunk, "name");
        for geometry in parse_kml_geometries(chunk) {
            features.push(VectorFeature {
                name: name.clone(),
                geometry,
            });
        }
    }
    if features.len() > 100_000 {
        return Err("Vector layer exceeds the 100,000 feature limit.".into());
    }

    // Fallback if no Placemark tags found: look for isolated coordinates
    if features.is_empty()
        && let Some(coords_str) = extract_xml_tag(kml_str, "coordinates")
    {
        let pts = parse_kml_coordinates(&coords_str);
        if pts.len() >= 3 {
            features.push(VectorFeature {
                name: Some("KML Polygon".to_string()),
                geometry: VectorGeometry::Polygon {
                    exterior: pts,
                    interiors: Vec::new(),
                },
            });
        } else if pts.len() >= 2 {
            features.push(VectorFeature {
                name: Some("KML Line".to_string()),
                geometry: VectorGeometry::LineString { points: pts },
            });
        } else if let Some(pt) = pts.first() {
            features.push(VectorFeature {
                name: Some("KML Point".to_string()),
                geometry: VectorGeometry::Point {
                    lat: pt.0,
                    lon: pt.1,
                },
            });
        }
    }

    Ok(features)
}

/// Every geometry in a Placemark, so each part of a `MultiGeometry` becomes its own feature:
/// polygons (with holes), then lines, then points. Parts without enough valid points are
/// dropped. A Placemark whose geometry tags are never closed falls back to
/// `parse_kml_geometry`, which reads just one geometry without needing closing tags.
fn parse_kml_geometries(chunk: &str) -> Vec<VectorGeometry> {
    let mut geometries = Vec::new();
    for polygon in extract_xml_blocks(chunk, "Polygon") {
        let exterior_source = extract_xml_blocks(polygon, "outerBoundaryIs")
            .into_iter()
            .next()
            .unwrap_or(polygon);
        let Some(coords) = extract_xml_tag(exterior_source, "coordinates") else {
            continue;
        };
        let exterior = parse_kml_coordinates(&coords);
        if exterior.len() < 3 {
            continue;
        }
        let interiors = extract_xml_blocks(polygon, "innerBoundaryIs")
            .into_iter()
            .filter_map(|block| extract_xml_tag(block, "coordinates"))
            .map(|coords| parse_kml_coordinates(&coords))
            .filter(|ring| ring.len() >= 3)
            .collect();
        geometries.push(VectorGeometry::Polygon {
            exterior,
            interiors,
        });
    }
    for line in extract_xml_blocks(chunk, "LineString") {
        if let Some(coords) = extract_xml_tag(line, "coordinates") {
            let points = parse_kml_coordinates(&coords);
            if points.len() >= 2 {
                geometries.push(VectorGeometry::LineString { points });
            }
        }
    }
    for point in extract_xml_blocks(chunk, "Point") {
        if let Some(coords) = extract_xml_tag(point, "coordinates")
            && let Some(&(lat, lon)) = parse_kml_coordinates(&coords).first()
        {
            geometries.push(VectorGeometry::Point { lat, lon });
        }
    }
    if geometries.is_empty() {
        geometries.extend(parse_kml_geometry(chunk));
    }
    geometries
}

/// One geometry from a Placemark, preferring its polygon, then line, then point. Works on
/// geometry tags that are never closed; see `parse_kml_geometries`.
fn parse_kml_geometry(chunk: &str) -> Option<VectorGeometry> {
    let lower = chunk.to_ascii_lowercase();
    if lower.contains("<polygon") {
        // The outer ring is the first <coordinates> of <outerBoundaryIs>; fall back to the first
        // <coordinates> in the chunk for files that omit the wrapper. Each <innerBoundaryIs> is a
        // hole; rings with fewer than three valid points are dropped.
        let exterior_source = extract_xml_blocks(chunk, "outerBoundaryIs")
            .into_iter()
            .next()
            .unwrap_or(chunk);
        let coords = extract_xml_tag(exterior_source, "coordinates")?;
        let pts = parse_kml_coordinates(&coords);
        if pts.len() >= 3 {
            let interiors = extract_xml_blocks(chunk, "innerBoundaryIs")
                .into_iter()
                .filter_map(|block| extract_xml_tag(block, "coordinates"))
                .map(|coords| parse_kml_coordinates(&coords))
                .filter(|ring| ring.len() >= 3)
                .collect();
            return Some(VectorGeometry::Polygon {
                exterior: pts,
                interiors,
            });
        }
    } else if lower.contains("<linestring") {
        let coords = extract_xml_tag(chunk, "coordinates")?;
        let pts = parse_kml_coordinates(&coords);
        if pts.len() >= 2 {
            return Some(VectorGeometry::LineString { points: pts });
        }
    } else if lower.contains("<point") {
        let coords = extract_xml_tag(chunk, "coordinates")?;
        let pts = parse_kml_coordinates(&coords);
        if let Some(pt) = pts.first() {
            return Some(VectorGeometry::Point {
                lat: pt.0,
                lon: pt.1,
            });
        }
    }
    None
}

/// Parses whitespace-separated `lon,lat[,alt]` tuples into `(lat, lon)`; altitude is ignored and
/// unparsable or out-of-range tuples are skipped.
fn parse_kml_coordinates(raw: &str) -> Vec<(f64, f64)> {
    let mut result = Vec::new();
    for tuple in raw.split_whitespace() {
        let parts: Vec<&str> = tuple.split(',').collect();
        if parts.len() >= 2
            && let (Ok(x), Ok(y)) = (parts[0].parse::<f64>(), parts[1].parse::<f64>())
            && let Some(pt) = to_wgs84(x, y)
        {
            result.push(pt);
        }
    }
    result
}

/// The inner text of every non-nested `<tag_name ...>...</tag_name>` in `xml`, in order. Matching
/// is ASCII-case-insensitive, so offsets in the lowercased copy equal those in `xml`.
fn extract_xml_blocks<'a>(xml: &'a str, tag_name: &str) -> Vec<&'a str> {
    let lower_xml = xml.to_ascii_lowercase();
    let open_tag = format!("<{}", tag_name.to_ascii_lowercase());
    let close_tag = format!("</{}", tag_name.to_ascii_lowercase());
    let mut blocks = Vec::new();
    let mut from = 0;
    while let Some(open) = lower_xml[from..].find(&open_tag) {
        let open = from + open;
        let Some(gt) = lower_xml[open..].find('>') else {
            break;
        };
        let content_start = open + gt + 1;
        let Some(close) = lower_xml[content_start..].find(&close_tag) else {
            break;
        };
        let content_end = content_start + close;
        if let Some(content) = xml.get(content_start..content_end) {
            blocks.push(content);
        }
        from = content_end + close_tag.len();
    }
    blocks
}

/// Trimmed text of the first `<tag_name ...>...</tag_name>`, or `None` if absent or empty. Does
/// not handle nesting of the same tag, CDATA or entity decoding.
fn extract_xml_tag(xml: &str, tag_name: &str) -> Option<String> {
    let lower_xml = xml.to_ascii_lowercase();
    let open_tag = format!("<{}", tag_name.to_ascii_lowercase());
    let close_tag = format!("</{}", tag_name.to_ascii_lowercase());

    let start_pos = lower_xml.find(&open_tag)?;
    let gt_offset = lower_xml[start_pos..].find('>')?;
    let content_start = start_pos + gt_offset + 1;
    let end_offset = lower_xml[content_start..].find(&close_tag)?;
    let end_pos = content_start + end_offset;

    if content_start <= end_pos && end_pos <= xml.len() {
        let content = xml.get(content_start..end_pos)?.trim();
        if content.is_empty() {
            None
        } else {
            Some(content.to_string())
        }
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// GPX Parser
// ---------------------------------------------------------------------------

/// Parses GPX text with the same tag-scan approach as KML: each `<wpt>` becomes a point and each
/// `<trk>` with at least two valid track points becomes a line (all segments are joined into
/// one line). Waypoints come first, then tracks. GPX coordinates are always degrees, so no
/// Web Mercator detection is applied.
pub fn parse_gpx(gpx_str: &str) -> Result<Vec<VectorFeature>, String> {
    parse_gpx_cancellable(gpx_str, &std::sync::atomic::AtomicBool::new(false))
}
fn parse_gpx_cancellable(
    gpx_str: &str,
    cancel: &std::sync::atomic::AtomicBool,
) -> Result<Vec<VectorFeature>, String> {
    if cancel.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    let mut features = Vec::new();
    let lower = gpx_str.to_ascii_lowercase();

    // Parse Waypoints (<wpt>)
    let mut search_idx = 0;
    while let Some(wpt_start) = lower[search_idx..].find("<wpt") {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Vector load canceled.".into());
        }
        if features.len() > 100_000 {
            return Err("Vector layer exceeds the 100,000 feature limit.".into());
        }
        let abs_start = search_idx + wpt_start;
        let (chunk, next_search_idx) = if let Some(wpt_end) = lower[abs_start..].find("</wpt>") {
            let abs_end = abs_start + wpt_end + 6;
            (&gpx_str[abs_start..abs_end], abs_end)
        } else if let Some(gt_end) = lower[abs_start..].find('>') {
            let abs_end = abs_start + gt_end + 1;
            (&gpx_str[abs_start..abs_end], abs_end)
        } else {
            break;
        };
        search_idx = next_search_idx;

        let name = extract_xml_tag(chunk, "name");
        if let (Some(lat), Some(lon)) = (
            extract_xml_attr(chunk, "lat"),
            extract_xml_attr(chunk, "lon"),
        ) && let (Ok(lat), Ok(lon)) = (lat.parse::<f64>(), lon.parse::<f64>())
            && lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon)
        {
            features.push(VectorFeature {
                name,
                geometry: VectorGeometry::Point { lat, lon },
            });
        }
    }

    // Parse Tracks (<trk>)
    search_idx = 0;
    while let Some(trk_start) = lower[search_idx..].find("<trk>") {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Vector load canceled.".into());
        }
        if features.len() > 100_000 {
            return Err("Vector layer exceeds the 100,000 feature limit.".into());
        }
        let abs_start = search_idx + trk_start;
        let (chunk, next_search_idx) = if let Some(trk_end) = lower[abs_start..].find("</trk>") {
            let abs_end = abs_start + trk_end + 6;
            (&gpx_str[abs_start..abs_end], abs_end)
        } else if let Some(gt_end) = lower[abs_start..].find('>') {
            let abs_end = abs_start + gt_end + 1;
            (&gpx_str[abs_start..abs_end], abs_end)
        } else {
            break;
        };
        search_idx = next_search_idx;

        let name = extract_xml_tag(chunk, "name").or_else(|| Some("GPX Track".to_string()));
        let pts = parse_gpx_trackpoints(chunk);
        if pts.len() >= 2 {
            features.push(VectorFeature {
                name,
                geometry: VectorGeometry::LineString { points: pts },
            });
        }
    }

    Ok(features)
}

fn parse_gpx_trackpoints(xml: &str) -> Vec<(f64, f64)> {
    let mut pts = Vec::new();
    let lower = xml.to_ascii_lowercase();
    let mut search_idx = 0;
    while let Some(pt_start) = lower[search_idx..].find("<trkpt") {
        let abs_start = search_idx + pt_start;
        if let Some(gt_pos) = lower[abs_start..].find('>') {
            let chunk = &xml[abs_start..abs_start + gt_pos + 1];
            search_idx = abs_start + gt_pos + 1;

            if let (Some(lat), Some(lon)) = (
                extract_xml_attr(chunk, "lat"),
                extract_xml_attr(chunk, "lon"),
            ) && let (Ok(lat), Ok(lon)) = (lat.parse::<f64>(), lon.parse::<f64>())
                && lat.is_finite()
                && lon.is_finite()
                && (-90.0..=90.0).contains(&lat)
                && (-180.0..=180.0).contains(&lon)
            {
                pts.push((lat, lon));
            }
        } else {
            break;
        }
    }
    pts
}

/// First `name="value"` or `name='value'` in `xml`, matched ASCII-case-insensitively.
fn extract_xml_attr(xml: &str, attr_name: &str) -> Option<String> {
    let lower_xml = xml.to_ascii_lowercase();
    let key_dq = format!("{}=\"", attr_name.to_ascii_lowercase());
    let key_sq = format!("{}='", attr_name.to_ascii_lowercase());

    if let Some(start) = lower_xml.find(&key_dq) {
        let val_start = start + key_dq.len();
        let val_end = lower_xml.get(val_start..)?.find('"')? + val_start;
        xml.get(val_start..val_end).map(|s| s.to_string())
    } else if let Some(start) = lower_xml.find(&key_sq) {
        let val_start = start + key_sq.len();
        let val_end = lower_xml.get(val_start..)?.find('\'')? + val_start;
        xml.get(val_start..val_end).map(|s| s.to_string())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_toggle_keeps_source_path_and_embedded_geometry_style() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("actual.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let mut overlay = load_vector_file(&source).unwrap();
        overlay.name = "A display name unrelated to a filename".into();
        overlay.stroke_color = [9, 8, 7, 6];
        overlay.enabled = false;
        overlay.set_embedded(true).unwrap();
        let embedded: VectorOverlay =
            serde_json::from_str(&serde_json::to_string(&overlay).unwrap()).unwrap();
        assert_eq!(overlay, embedded);
        overlay.set_embedded(false).unwrap();
        assert_eq!(
            overlay.storage_mode,
            VectorStorageMode::ReferencedPath(source)
        );
        let referenced: VectorOverlay =
            serde_json::from_str(&serde_json::to_string(&overlay).unwrap()).unwrap();
        assert!(referenced.features.is_empty());
        assert_eq!(referenced.source_path, overlay.source_path);
    }

    #[test]
    fn relative_references_relocate_and_missing_sources_remain_relinkable() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("survey.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let mut overlay = VectorOverlay {
            storage_mode: VectorStorageMode::ReferencedPath("survey.geojson".into()),
            ..Default::default()
        };
        overlay
            .resolve_reference(
                &directory.path().join("network.json"),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert_eq!(overlay.features.len(), 1);
        std::fs::remove_file(&source).unwrap();
        overlay
            .resolve_reference(
                &directory.path().join("network.json"),
                &std::sync::atomic::AtomicBool::new(false),
            )
            .unwrap();
        assert!(overlay.features.is_empty());
        assert!(overlay.load_error.is_some());
        assert_eq!(overlay.source_path, Some(source));
    }

    #[test]
    fn canceled_layer_read_and_unicode_xml_are_safe() {
        let cancel = std::sync::atomic::AtomicBool::new(true);
        assert!(
            load_vector_file_cancellable(Path::new("missing.geojson"), &cancel)
                .unwrap_err()
                .contains("canceled")
        );
        let kml = "<kml><Placemark><name>İstanbul</name><Point><coordinates>28.98,41.01,0</coordinates></Point></Placemark></kml>";
        assert_eq!(parse_kml(kml).unwrap()[0].name.as_deref(), Some("İstanbul"));

        let kml_kelvin = "<kml><Document><Placemark><name>K</name><Point><coordinates>0,0</coordinates></Point></Placemark></Document></kml>";
        assert_eq!(parse_kml(kml_kelvin).unwrap()[0].name.as_deref(), Some("K"));
    }

    #[test]
    fn parse_geojson_feature_collection() {
        let geojson = r#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [-122.33, 47.60] },
                    "properties": { "name": "Seattle" }
                },
                {
                    "type": "Feature",
                    "geometry": {
                        "type": "LineString",
                        "coordinates": [[-122.33, 47.60], [-122.12, 47.67]]
                    },
                    "properties": { "name": "Link Path" }
                }
            ]
        }"#;

        let features = parse_geojson(geojson).expect("GeoJSON should parse");
        assert_eq!(features.len(), 2);
        assert_eq!(features[0].name.as_deref(), Some("Seattle"));
        assert!(
            matches!(features[0].geometry, VectorGeometry::Point { lat, lon } if (lat - 47.60).abs() < 1e-4 && (lon - (-122.33)).abs() < 1e-4)
        );
    }

    #[test]
    fn parse_kml_placemarks() {
        let kml = r#"<?xml version="1.0" encoding="UTF-8"?>
        <kml xmlns="http://www.opengis.net/kml/2.2">
        <Document>
            <Placemark>
                <name>Tower Site A</name>
                <Point>
                    <coordinates>-121.5,45.5,0</coordinates>
                </Point>
            </Placemark>
        </Document>
        </kml>"#;

        let features = parse_kml(kml).expect("KML should parse");
        assert_eq!(features.len(), 1);
        assert_eq!(features[0].name.as_deref(), Some("Tower Site A"));
    }

    #[test]
    fn parse_gpx_waypoints_and_tracks() {
        let gpx = r#"<?xml version="1.0"?>
        <gpx version="1.1">
            <wpt lat="46.0" lon="-120.0">
                <name>Waypoint 1</name>
            </wpt>
            <trk>
                <name>Track 1</name>
                <trkseg>
                    <trkpt lat="46.0" lon="-120.0"/>
                    <trkpt lat="46.1" lon="-120.1"/>
                </trkseg>
            </trk>
        </gpx>"#;

        let features = parse_gpx(gpx).expect("GPX should parse");
        assert_eq!(features.len(), 2);
        assert_eq!(features[0].name.as_deref(), Some("Waypoint 1"));
        assert_eq!(features[1].name.as_deref(), Some("Track 1"));
    }

    #[test]
    fn multi_part_geometries_become_one_feature_per_part() {
        let geojson = r#"{"type":"Feature","properties":{"name":"Islands"},
            "geometry":{"type":"MultiPolygon","coordinates":[
                [[[-122.0,47.0],[-121.9,47.0],[-121.9,47.1],[-122.0,47.0]]],
                [[[-121.0,47.0],[-120.9,47.0],[-120.9,47.1],[-121.0,47.0]]]]}}"#;
        let features = parse_geojson(geojson).unwrap();
        assert_eq!(features.len(), 2);
        assert!(
            features
                .iter()
                .all(|f| f.name.as_deref() == Some("Islands"))
        );

        let points =
            parse_geojson(r#"{"type":"MultiPoint","coordinates":[[-122,47],[-121,46]]}"#).unwrap();
        assert_eq!(points.len(), 2);

        let kml = r#"<kml><Placemark><name>Trails</name><MultiGeometry>
            <LineString><coordinates>-122,47 -121.9,47.1</coordinates></LineString>
            <LineString><coordinates>-121,46 -120.9,46.1</coordinates></LineString>
            </MultiGeometry></Placemark></kml>"#;
        let lines = parse_kml(kml).unwrap();
        assert_eq!(lines.len(), 2);
        assert!(
            lines
                .iter()
                .all(|f| matches!(f.geometry, VectorGeometry::LineString { .. }))
        );
    }

    #[test]
    fn an_unclosed_kml_geometry_still_imports() {
        let kml =
            "<Placemark><name>Spot</name><Point><coordinates>-122,47</coordinates></Placemark>";
        assert_eq!(parse_kml(kml).unwrap().len(), 1);
    }

    #[test]
    fn polygon_holes_are_kept_by_geojson_and_kml() {
        let geojson = r#"{"type":"Polygon","coordinates":[
            [[0,0],[10,0],[10,10],[0,10],[0,0]],
            [[2,2],[4,2],[4,4],[2,2]]]}"#;
        let features = parse_geojson(geojson).unwrap();
        let VectorGeometry::Polygon {
            exterior,
            interiors,
        } = &features[0].geometry
        else {
            panic!("expected polygon");
        };
        assert_eq!(exterior.len(), 5);
        assert_eq!(interiors.len(), 1);
        assert_eq!(interiors[0].len(), 4);

        let kml = "<kml><Placemark><Polygon>\
            <outerBoundaryIs><LinearRing><coordinates>0,0 10,0 10,10 0,10 0,0</coordinates></LinearRing></outerBoundaryIs>\
            <innerBoundaryIs><LinearRing><coordinates>2,2 4,2 4,4 2,2</coordinates></LinearRing></innerBoundaryIs>\
            <innerBoundaryIs><LinearRing><coordinates>6,6 8,6 8,8 6,6</coordinates></LinearRing></innerBoundaryIs>\
            </Polygon></Placemark></kml>";
        let features = parse_kml(kml).unwrap();
        let VectorGeometry::Polygon {
            exterior,
            interiors,
        } = &features[0].geometry
        else {
            panic!("expected polygon");
        };
        assert_eq!(exterior.len(), 5);
        assert_eq!(interiors.len(), 2);
        assert_eq!(interiors[1][0], (6.0, 6.0));
    }

    #[test]
    fn imported_overlay_ids_are_unique_for_same_named_files() {
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("same.geojson");
        std::fs::write(&source, r#"{"type":"Point","coordinates":[-105,40]}"#).unwrap();
        let ids: std::collections::HashSet<String> = (0..200)
            .map(|_| load_vector_file(&source).unwrap().id)
            .collect();
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn web_mercator_meters_round_trip_to_degrees() {
        // Seattle in EPSG:3857 meters.
        let (lat, lon) = web_mercator_to_wgs84(-13_617_300.0, 6_042_100.0);
        assert!((lat - 47.60).abs() < 0.01, "lat was {lat}");
        assert!((lon - (-122.33)).abs() < 0.01, "lon was {lon}");
    }

    #[test]
    fn geojson_in_web_mercator_is_unprojected() {
        let geojson = r#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [-13617300.0, 6042100.0] },
                    "properties": { "name": "Seattle (3857)" }
                }
            ]
        }"#;

        let features = parse_geojson(geojson).expect("GeoJSON should parse");
        assert_eq!(features.len(), 1);
        let VectorGeometry::Point { lat, lon } = features[0].geometry else {
            panic!("expected a point geometry");
        };
        assert!((lat - 47.60).abs() < 0.01, "lat was {lat}");
        assert!((lon - (-122.33)).abs() < 0.01, "lon was {lon}");
    }

    #[test]
    fn kml_coordinates_in_web_mercator_are_unprojected() {
        let pts = parse_kml_coordinates("-13617300.0,6042100.0,0 -13593000.0,6053000.0,0");
        assert_eq!(pts.len(), 2);
        assert!((pts[0].0 - 47.60).abs() < 0.01, "lat was {}", pts[0].0);
        assert!((pts[0].1 - (-122.33)).abs() < 0.01, "lon was {}", pts[0].1);
    }

    #[test]
    fn degree_coordinates_are_left_alone() {
        let pts = parse_kml_coordinates("-122.33,47.60,0");
        assert_eq!(pts, vec![(47.60, -122.33)]);
    }

    #[test]
    fn out_of_range_coordinates_are_rejected() {
        let invalid_geojson = r#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature",
                    "geometry": { "type": "Point", "coordinates": [999999999.0, 999999999.0] },
                    "properties": { "name": "Invalid Point" }
                }
            ]
        }"#;
        let features = parse_geojson(invalid_geojson).expect("GeoJSON should parse");
        assert!(features.is_empty(), "out of range point must be discarded");

        let invalid_gpx = r#"<?xml version="1.0" encoding="UTF-8"?>
        <gpx version="1.1" creator="test">
            <wpt lat="999.0" lon="999.0"><name>Invalid Waypoint</name></wpt>
        </gpx>"#;
        let gpx_features = parse_gpx(invalid_gpx).expect("GPX should parse");
        assert!(
            gpx_features.is_empty(),
            "out of range GPX waypoint must be discarded"
        );
    }
}
