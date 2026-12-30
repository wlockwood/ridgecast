//! Vector Overlays module supporting GeoJSON, KML, KMZ, and GPX spatial layer decoders.

use crate::analysis::route_input::{
    Decoded, RouteOrigin, RouteSample, RouteSegment, RouteSource, StudyRoute, check,
};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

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

/// Position and source identity of the chosen study, independent of map visibility.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RouteSelection {
    pub index: usize,
    pub feature_id: String,
    pub segment: Option<usize>,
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
    /// None for historical embedded layers without provenance.
    pub routes_v1: Option<std::sync::Arc<Vec<StudyRoute>>>,
    pub route_selection: Option<RouteSelection>,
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
            && self.route_selection == other.route_selection
            && (match (&self.routes_v1, &other.routes_v1) {
                (Some(a), Some(b)) => std::sync::Arc::ptr_eq(a, b) || a == b,
                (a, b) => a == b,
            })
            && (std::sync::Arc::ptr_eq(&self.features, &other.features)
                || self.features == other.features)
    }
}

impl Serialize for VectorOverlay {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        // Hand-written so referenced layers omit their geometry (it is reloaded from disk) and
        // `load_error` is never written. The count below is the number of fields written.
        let mut out = serializer.serialize_struct("VectorOverlay", 11)?;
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
        out.serialize_field(
            "routes_v1",
            &self
                .routes_v1
                .as_ref()
                .filter(|_| self.storage_mode == VectorStorageMode::Embedded),
        )?;
        out.serialize_field("route_selection", &self.route_selection)?;
        out.end()
    }
}

impl VectorOverlay {
    /// Build an in-memory layer for a resolved route, using the same date-line
    /// handling as imported lines while retaining the original traveled geometry.
    pub fn from_route(
        route: StudyRoute,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Result<Self, String> {
        let id = route.feature_id.clone();
        let name = route.name.clone().unwrap_or_else(|| id.clone());
        let mut decoded = Decoded::default();
        decoded.add(route, cancel.flag())?;
        Ok(Self {
            id,
            name,
            features: decoded.features.into(),
            routes_v1: Some(decoded.routes.into()),
            ..Default::default()
        })
    }

    /// Apply a source selection once to a freshly decoded file, on the import worker.
    /// Keep non-line overlays, and retain only the selected samples for embedding.
    pub fn into_selected(mut self, cancel: &AtomicBool) -> Result<Self, String> {
        let Some(choice) = &self.route_selection else {
            return Ok(self);
        };
        check(cancel)?;
        let mut routes = self
            .routes_v1
            .take()
            .map(std::sync::Arc::unwrap_or_clone)
            .unwrap_or_default();
        let missing = "Selected route or segment is missing. Relink this layer to choose again.";
        if routes
            .get(choice.index)
            .is_none_or(|r| r.feature_id != choice.feature_id || !r.has_samples())
        {
            return Err(missing.into());
        }
        let mut route = routes.swap_remove(choice.index);
        if let Some(i) = choice.segment {
            if route.segments.get(i).is_none_or(|s| s.samples.is_empty()) {
                return Err(missing.into());
            }
            route.segments = vec![route.segments.swap_remove(i)];
        }
        let mut decoded = Decoded::default();
        for f in std::sync::Arc::unwrap_or_clone(self.features) {
            check(cancel)?;
            if !matches!(f.geometry, VectorGeometry::LineString { .. }) {
                decoded.features.push(f)
            }
        }
        decoded.add(route, cancel)?;
        self.features = decoded.features.into();
        self.routes_v1 = Some(decoded.routes.into());
        Ok(self)
    }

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
        match allow(&path)
            .and_then(|()| load_vector_file_cancellable(&path, cancel))
            .and_then(|mut file| {
                file.route_selection = self.route_selection.clone();
                file.into_selected(cancel)
            }) {
            Ok(loaded) => {
                self.features = loaded.features;
                self.routes_v1 = loaded.routes_v1;

                self.load_error = None;
            }
            Err(error) => {
                self.features = Default::default();
                self.routes_v1 = None;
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
            routes_v1: None,
            route_selection: None,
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

    let (decoded, format_name) = match ext.as_str() {
        "geojson" | "json" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read GeoJSON file: {e}"))?;
            (
                decode_vectors(&RouteSource::GeoJson(&content), cancel)?,
                "GeoJSON",
            )
        }
        "kml" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read KML file: {e}"))?;
            (decode_vectors(&RouteSource::Kml(&content), cancel)?, "KML")
        }
        "kmz" => {
            let content = extract_kmz(path, cancel)?;
            (decode_vectors(&RouteSource::Kml(&content), cancel)?, "KMZ")
        }
        "gpx" => {
            let content = read_vector_text(path, cancel)
                .map_err(|e| format!("Failed to read GPX file: {e}"))?;
            (decode_vectors(&RouteSource::Gpx(&content), cancel)?, "GPX")
        }
        _ => return Err(format!("Unsupported vector format extension: .{ext}")),
    };

    if cancel.load(Ordering::Relaxed) {
        return Err("Vector load canceled.".into());
    }
    let features = decoded.features;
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
        routes_v1: Some(decoded.routes.into()),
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
    let mut archive = crate::archive::open(file, 50 * 1024 * 1024, 4096)
        .map_err(|e| format!("Failed to parse KMZ zip archive: {e}"))?;

    for i in 0..archive.len() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err("Vector load canceled.".into());
        }
        let zip_file = archive
            .by_index(i)
            .map_err(|e| format!("Zip entry read error: {e}"))?;

        if zip_file.name().to_ascii_lowercase().ends_with(".kml") {
            if zip_file.size() > 50 * 1024 * 1024 {
                return Err("KMZ KML exceeds the 50 MiB limit.".into());
            }
            let expected = zip_file.size();
            let mut reader = zip_file.take(expected + 1);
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
            if bytes.len() as u64 != expected {
                return Err("KMZ member size mismatch.".into());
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
/// polygon keeps its exterior ring and any interior rings (holes), and invalid line or polygon points
/// reject the file to avoid connecting across a gap. Names come from `name`, `title` or `label`.
pub fn parse_geojson(raw: &str) -> Result<Vec<VectorFeature>, String> {
    Ok(decode_vectors(&RouteSource::GeoJson(raw), &AtomicBool::new(false))?.features)
}

/// Bound the intermediate JSON tree *before* each block reaches serde. Count
/// structural separators outside quoted strings and numeric arrays (positions,
/// including numeric metadata arrays). Serde remains responsible for syntax.
struct BudgetedJson<'a> {
    remaining: &'a [u8],
    cancel: &'a AtomicBool,
    in_string: bool,
    escaped: bool,
    array_start: bool,
    structural: usize,
    positions: usize,
}

impl<'a> BudgetedJson<'a> {
    fn new(raw: &'a str, cancel: &'a AtomicBool) -> Self {
        Self {
            remaining: raw.as_bytes(),
            cancel,
            in_string: false,
            escaped: false,
            array_start: false,
            structural: 0,
            positions: 0,
        }
    }
}

impl std::io::Read for BudgetedJson<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        check(self.cancel).map_err(std::io::Error::other)?;
        let n = buffer.len().min(8192).min(self.remaining.len());
        let (block, rest) = self.remaining.split_at(n);
        for &b in block {
            if self.in_string {
                if self.escaped {
                    self.escaped = false
                } else if b == b'\\' {
                    self.escaped = true
                } else if b == b'"' {
                    self.in_string = false
                }
                continue;
            }
            if b.is_ascii_whitespace() {
                continue;
            }
            if self.array_start && (b.is_ascii_digit() || b == b'-') {
                self.positions += 1;
                if self.positions > 100_000 {
                    return Err(std::io::Error::other(
                        "GeoJSON exceeds 100,000 numeric arrays.",
                    ));
                }
            }
            self.in_string = b == b'"';
            self.array_start = b == b'[';
            if matches!(b, b'[' | b'{' | b',' | b':') {
                self.structural += 1;
                if self.structural > 1_500_000 {
                    return Err(std::io::Error::other(
                        "GeoJSON exceeds the structure limit.",
                    ));
                }
            }
        }
        buffer[..n].copy_from_slice(block);
        self.remaining = rest;
        Ok(n)
    }
}

#[test]
fn review_cancels_between_json_blocks() {
    use std::io::Read;
    let flag = AtomicBool::new(false);
    let data = " ".repeat(20000);
    let mut reader = BudgetedJson::new(&data, &flag);
    let mut buf = [0; 16384];
    assert_eq!(reader.read(&mut buf).unwrap(), 8192);
    flag.store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(
        reader
            .read(&mut buf)
            .unwrap_err()
            .to_string()
            .contains("canceled")
    );
}

pub(crate) fn decode_vectors(
    input: &RouteSource<'_>,
    cancel: &AtomicBool,
) -> Result<Decoded, String> {
    check(cancel)?;
    let raw = match input {
        RouteSource::Gpx(s) | RouteSource::Kml(s) | RouteSource::GeoJson(s) => s,
    };
    if raw.len() > 50 * 1024 * 1024 {
        return Err("Vector input exceeds the 50 MiB limit.".into());
    }
    match input {
        RouteSource::Gpx(s) => crate::analysis::route_input::gpx(s, cancel),
        RouteSource::Kml(s) => parse_kml_cancellable(s, cancel),
        RouteSource::GeoJson(s) => {
            let root =
                serde_json::from_reader(std::io::BufReader::new(BudgetedJson::new(s, cancel)))
                    .map_err(|e| format!("Invalid GeoJSON: {e}"))?;
            let mut out = Decoded::default();
            parse_geojson_value(&root, &mut out, cancel, None, None)?;
            Ok(out)
        }
    }
}

fn parse_geojson_value(
    value: &serde_json::Value,
    out: &mut Decoded,
    cancel: &AtomicBool,
    name: Option<&str>,
    id: Option<&str>,
) -> Result<(), String> {
    check(cancel)?;
    match value["type"].as_str().unwrap_or_default() {
        "FeatureCollection" | "GeometryCollection" => {
            let key = if value["type"] == "FeatureCollection" {
                "features"
            } else {
                "geometries"
            };
            for v in parts(&value[key]) {
                parse_geojson_value(v, out, cancel, name, id)?;
            }
        }
        "Feature" => {
            let props = &value["properties"];
            let name = ["name", "title", "label"]
                .iter()
                .find_map(|k| props[*k].as_str());
            if name.is_some_and(|s| s.len() > 256)
                || value["id"].as_str().is_some_and(|s| s.len() > 256)
            {
                return Err("Vector name or ID exceeds 256 bytes.".into());
            }
            let id = match &value["id"] {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Number(n) => Some(n.to_string()),
                _ => None,
            };
            parse_geojson_value(&value["geometry"], out, cancel, name, id.as_deref())?;
        }
        "LineString" | "MultiLineString" => {
            let mut segments = Vec::new();
            let coords = &value["coordinates"];
            let lines = if value["type"] == "LineString" {
                std::slice::from_ref(coords)
            } else {
                coords
                    .as_array()
                    .ok_or("Invalid GeoJSON lines.")?
                    .as_slice()
            };
            for line in lines {
                let mut samples = Vec::new();
                for pt in line.as_array().ok_or("Invalid GeoJSON line.")? {
                    out.count_point(cancel)?;
                    let lon = pt[0].as_f64().ok_or("Missing GeoJSON longitude.")?;
                    let lat = pt[1].as_f64().ok_or("Missing GeoJSON latitude.")?;
                    let elevation = pt
                        .get(2)
                        .map(|z| z.as_f64().ok_or("Invalid GeoJSON elevation."))
                        .transpose()?;
                    samples.push(RouteSample::new(lat, lon, elevation)?);
                }
                if samples.len() < 2 {
                    return Err("A GeoJSON line needs at least two points.".into());
                }
                segments.push(RouteSegment { samples });
            }
            out.add(
                StudyRoute {
                    feature_id: id
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("geojson-{}", out.routes.len() + 1)),
                    name: name.map(str::to_owned),
                    segments,
                    origin: RouteOrigin::GeoJson,
                },
                cancel,
            )?;
        }
        kind @ ("Point" | "MultiPoint" | "Polygon" | "MultiPolygon") => {
            let coords = &value["coordinates"];
            let pieces = if kind.starts_with("Multi") {
                coords.as_array().map_or(&[][..], Vec::as_slice)
            } else {
                std::slice::from_ref(coords)
            };
            if kind == "MultiPolygon" && pieces.is_empty() {
                return Err(polygon_error(out, name.or(id), "Missing polygon parts."));
            }
            for piece in pieces {
                check(cancel)?;
                let geometry = if kind.ends_with("Point") {
                    out.count_point(cancel)?;
                    parse_coord(piece).map(|(lat, lon)| VectorGeometry::Point { lat, lon })
                } else {
                    Some(
                        geojson_polygon(piece, out, cancel)
                            .map_err(|e| polygon_error(out, name.or(id), &e))?,
                    )
                };
                if let Some(g) = geometry {
                    out.push_feature(name, g)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// The parts of a collection, empty for non-arrays.
fn parts(coords: &serde_json::Value) -> impl Iterator<Item = &serde_json::Value> {
    coords.as_array().into_iter().flatten()
}

fn polygon_error(out: &Decoded, name: Option<&str>, reason: &str) -> String {
    format!(
        "Polygon feature {} ({}). {reason}",
        out.features.len() + 1,
        name.unwrap_or("unnamed")
    )
}

fn geojson_polygon(
    coords: &serde_json::Value,
    out: &mut Decoded,
    cancel: &AtomicBool,
) -> Result<VectorGeometry, String> {
    let mut exterior = Vec::new();
    let mut interiors = Vec::new();
    for (index, ring) in parts(coords).enumerate() {
        check(cancel)?;
        let mut points = Vec::new();
        for item in parts(ring) {
            out.count_point(cancel)?;
            let pt = parse_coord(item)
                .ok_or_else(|| format!("Invalid coordinate in ring {}.", index + 1))?;
            points.push(pt);
        }
        if points.len() < 3 {
            return Err(format!("Ring {} needs at least three points.", index + 1));
        }
        if index == 0 {
            exterior = points;
        } else {
            interiors.push(points);
        }
    }
    if exterior.is_empty() {
        return Err("Missing exterior ring.".into());
    }
    Ok(VectorGeometry::Polygon {
        exterior,
        interiors,
    })
}

fn parse_coord(val: &serde_json::Value) -> Option<(f64, f64)> {
    to_wgs84(val[0].as_f64()?, val[1].as_f64()?)
}

/// Read actual XML elements. A placemark can contain multiple distinct line segments.
pub fn parse_kml(kml_str: &str) -> Result<Vec<VectorFeature>, String> {
    Ok(decode_vectors(&RouteSource::Kml(kml_str), &AtomicBool::new(false))?.features)
}

fn kml_line(raw: &str, out: &mut Decoded, cancel: &AtomicBool) -> Result<RouteSegment, String> {
    let mut samples = Vec::new();
    for triple in raw.split_whitespace() {
        out.count_point(cancel)?;
        let mut fields = triple.split(',');
        let mut number = || {
            fields
                .next()
                .and_then(|s| s.parse::<f64>().ok())
                .ok_or("Invalid KML line coordinate. Use longitude,latitude in degrees.")
        };
        let lon = number()?;
        let lat = number()?;
        let ele = fields
            .next()
            .map(|s| s.parse::<f64>().map_err(|_| "Invalid KML altitude."))
            .transpose()?;
        if fields.next().is_some() {
            return Err("Too many KML coordinate values.".into());
        }
        samples.push(RouteSample::new(lat, lon, ele)?);
    }
    if samples.len() < 2 {
        return Err("A KML line needs at least two points.".into());
    }
    Ok(RouteSegment { samples })
}

#[derive(Default)]
struct Placemark {
    name: Option<String>,
    id: Option<String>,
    segments: Vec<RouteSegment>,
    start: usize,
}
impl Placemark {
    fn finish(self, out: &mut Decoded, cancel: &AtomicBool) -> Result<(), String> {
        for feature in &mut out.features[self.start..] {
            check(cancel)?;
            feature.name = self.name.clone();
        }
        if !self.segments.is_empty() {
            out.add(
                StudyRoute {
                    feature_id: self
                        .id
                        .unwrap_or_else(|| format!("kml-{}", out.routes.len() + 1)),
                    name: self.name,
                    segments: self.segments,
                    origin: RouteOrigin::Kml,
                },
                cancel,
            )?;
        }
        Ok(())
    }
}

fn parse_kml_cancellable(raw: &str, cancel: &AtomicBool) -> Result<Decoded, String> {
    use quick_xml::{Reader, events::Event};
    let mut reader = Reader::from_str(raw);
    reader.config_mut().expand_empty_elements = true;
    // Check the stack below so we can still accept a historical unclosed Point.
    reader.config_mut().check_end_names = false;
    let mut qualified = Vec::new();
    let mut stack = Vec::<String>::new();
    let mut out = Decoded::default();
    let mut mark = Placemark::default();
    let mut text = String::new();
    let mut line = None;
    let mut exterior = Vec::new();
    let mut interiors = Vec::new();
    let mut hole_start = None;
    let mut fallback = None;
    loop {
        check(cancel)?;
        let collecting = matches!(
            stack.last().map(String::as_str),
            Some("name" | "coordinates")
        );
        match reader.read_event().map_err(|e| e.to_string())? {
            Event::Start(el) => {
                if stack.len() >= 32 || el.name().as_ref().len() > 128 {
                    return Err("KML nesting or tag length exceeded.".into());
                }
                let tag = std::str::from_utf8(el.local_name().as_ref())
                    .map_err(|e| e.to_string())?
                    .to_ascii_lowercase();
                if collecting && stack.last().is_some_and(|s| s == "coordinates") {
                    return Err("Nested KML coordinates.".into());
                }
                if matches!(
                    tag.as_str(),
                    "placemark" | "linestring" | "polygon" | "point"
                ) && stack.iter().any(|s| {
                    s == &tag
                        || s == "linestring"
                        || (tag == "placemark" && matches!(s.as_str(), "point" | "polygon"))
                }) {
                    return Err("Nested KML geometry.".into());
                }
                match tag.as_str() {
                    "placemark" => {
                        std::mem::take(&mut mark).finish(&mut out, cancel)?;
                        mark.start = out.features.len();
                        for (index, attr) in el.attributes().enumerate() {
                            check(cancel)?;
                            if index >= 64 {
                                return Err("KML Placemark exceeds 64 attributes.".into());
                            }
                            let a = attr.map_err(|e| e.to_string())?;
                            if a.key.as_ref() == b"id" {
                                if a.value.len() > 256 {
                                    return Err("KML ID exceeds 256 bytes.".into());
                                }
                                mark.id = Some(
                                    String::from_utf8(a.value.into_owned())
                                        .map_err(|e| e.to_string())?,
                                );
                            }
                        }
                    }
                    "innerboundaryis" if stack.iter().any(|s| s == "polygon") => {
                        if hole_start.replace(interiors.len()).is_some() {
                            return Err(polygon_error(
                                &out,
                                mark.name.as_deref().or(mark.id.as_deref()),
                                "Nested holes.",
                            ));
                        }
                    }
                    "name" | "coordinates" => text.clear(),
                    _ => {}
                }
                qualified.push(el.name().as_ref().to_vec());
                stack.push(tag);
            }
            Event::Text(t) if collecting => {
                text.push_str(std::str::from_utf8(t.as_ref()).map_err(|e| e.to_string())?)
            }
            Event::CData(t) if collecting => {
                text.push_str(std::str::from_utf8(t.as_ref()).map_err(|e| e.to_string())?)
            }
            Event::GeneralRef(r) if collecting => {
                let key = std::str::from_utf8(r.as_ref()).map_err(|e| e.to_string())?;
                text.push_str(
                    &quick_xml::escape::unescape(&format!("&{key};")).map_err(|e| e.to_string())?,
                );
            }
            Event::End(el) => {
                if el.local_name().as_ref().eq_ignore_ascii_case(b"placemark")
                    && stack.last().is_some_and(|s| s == "point")
                {
                    stack.pop();
                    qualified.pop();
                }
                if qualified.pop().as_deref() != Some(el.name().as_ref()) {
                    return Err("Incomplete or mismatched KML geometry.".into());
                }
                let tag = stack.pop().ok_or("Unexpected KML closing tag.")?;
                let parent = stack.last().map(String::as_str);
                let polygon_name = mark.name.as_deref().or(mark.id.as_deref());
                match tag.as_str() {
                    "name" if parent == Some("placemark") => {
                        let val = text.trim();
                        if val.len() > 256 {
                            return Err("KML name exceeds 256 bytes.".into());
                        }
                        if !val.is_empty() {
                            mark.name = Some(val.into())
                        }
                    }
                    "coordinates" if parent == Some("linestring") => {
                        if line.is_some() {
                            return Err("Multiple coordinates blocks for a KML line.".into());
                        }
                        line = Some(kml_line(&text, &mut out, cancel)?);
                    }
                    "linestring" => mark
                        .segments
                        .push(line.take().ok_or("Missing KML line coordinates.")?),
                    "coordinates" => {
                        let (pts, invalid) = kml_points(&text, &mut out, cancel)?;
                        if parent == Some("point") {
                            if let Some(&(lat, lon)) = pts.first() {
                                out.push_feature(None, VectorGeometry::Point { lat, lon })?;
                            }
                        } else if stack.iter().any(|s| s == "polygon") {
                            if invalid || pts.len() < 3 {
                                let ring = hole_start.map_or_else(
                                    || "exterior".to_owned(),
                                    |n| format!("hole {}", n + 1),
                                );
                                return Err(polygon_error(
                                    &out,
                                    polygon_name,
                                    &format!(
                                        "Invalid KML {ring} ring. Supply at least three longitude,latitude pairs, each with at most one finite altitude."
                                    ),
                                ));
                            }
                            if hole_start.is_some() {
                                interiors.push(pts);
                            } else if !exterior.is_empty() {
                                return Err(polygon_error(
                                    &out,
                                    polygon_name,
                                    "Multiple exterior rings.",
                                ));
                            } else {
                                exterior = pts;
                            }
                        } else if fallback.is_none() {
                            fallback = Some((pts, invalid));
                        }
                    }
                    "innerboundaryis" => {
                        if let Some(start) = hole_start.take()
                            && interiors.len() != start + 1
                        {
                            return Err(polygon_error(
                                &out,
                                polygon_name,
                                "Each hole needs one coordinates block.",
                            ));
                        }
                    }
                    "polygon" => {
                        let exterior = std::mem::take(&mut exterior);
                        let interiors = std::mem::take(&mut interiors);
                        if exterior.is_empty() {
                            return Err(polygon_error(
                                &out,
                                polygon_name,
                                "Missing exterior ring.",
                            ));
                        }
                        out.push_feature(
                            None,
                            VectorGeometry::Polygon {
                                exterior,
                                interiors,
                            },
                        )?;
                    }
                    "placemark" => {
                        std::mem::take(&mut mark).finish(&mut out, cancel)?;
                        mark.start = out.features.len();
                    }
                    _ => {}
                }
            }
            Event::DocType(_) => return Err("KML document types are unsupported.".into()),
            Event::Eof => break,
            _ => {}
        }
    }
    if !stack.is_empty() {
        return Err("Incomplete KML document.".into());
    }
    mark.finish(&mut out, cancel)?;
    if out.features.is_empty()
        && out.routes.is_empty()
        && let Some((points, invalid)) = fallback
    {
        match points.as_slice() {
            [] => {}
            [(lat, lon)] => out.push_feature(
                Some("KML Point"),
                VectorGeometry::Point {
                    lat: *lat,
                    lon: *lon,
                },
            )?,
            [_, _] => out.push_feature(Some("KML Line"), VectorGeometry::LineString { points })?,
            _ if invalid => {
                return Err(polygon_error(
                    &out,
                    None,
                    "Invalid KML exterior ring coordinate.",
                ));
            }
            _ => out.push_feature(
                Some("KML Polygon"),
                VectorGeometry::Polygon {
                    exterior: points,
                    interiors: vec![],
                },
            )?,
        }
    }
    Ok(out)
}

type KmlPoints = (Vec<(f64, f64)>, bool);

fn kml_points(raw: &str, out: &mut Decoded, cancel: &AtomicBool) -> Result<KmlPoints, String> {
    let mut result = Vec::new();
    let mut invalid = false;
    for tuple in raw.split_whitespace() {
        out.count_point(cancel)?;
        let mut parts = tuple.split(',');
        if let (Some(x), Some(y)) = (parts.next(), parts.next())
            && let (Ok(x), Ok(y)) = (x.parse::<f64>(), y.parse::<f64>())
            && let Some(pt) = to_wgs84(x, y)
        {
            // Keep the position for legacy Point imports. Polygon consumers
            // reject the whole ring if a tuple is malformed or joins vertices.
            if let Some(z) = parts.next()
                && (!z.parse::<f64>().is_ok_and(f64::is_finite) || parts.next().is_some())
            {
                invalid = true;
            }
            result.push(pt);
        } else {
            invalid = true;
        }
    }
    Ok((result, invalid))
}

#[cfg(test)]
fn parse_kml_coordinates(raw: &str) -> Vec<(f64, f64)> {
    kml_points(raw, &mut Decoded::default(), &AtomicBool::new(false))
        .unwrap()
        .0
}

/// GPX waypoints are points. Each traveled segment is displayed independently.
pub fn parse_gpx(raw: &str) -> Result<Vec<VectorFeature>, String> {
    Ok(decode_vectors(&RouteSource::Gpx(raw), &AtomicBool::new(false))?.features)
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
    fn truncated_and_nonfinite_vector_records_cannot_create_invalid_points() {
        for raw in [
            "",
            "<Placemark><Point><coordinates>NaN,Inf",
            "<Placemark>📡<Point><coordinates>∞,0</coordinates></Point></Placemark>",
        ] {
            assert!(parse_kml(raw).is_err() || parse_kml(raw).unwrap().is_empty());
        }
        for raw in [
            "<wpt lat=\"NaN\" lon=\"1\"/>",
            "<trk><trkpt lat=\"0\" lon=\"inf\"/>",
            "<wpt lat=\"",
        ] {
            assert!(parse_gpx(raw).is_err() || parse_gpx(raw).unwrap().is_empty());
        }
        for raw in [
            r#"{"type":"Point","coordinates":[1e400,2]}"#,
            r#"{"type":"Point","coordinates":[]}"#,
            "{",
        ] {
            assert!(parse_geojson(raw).is_err() || parse_geojson(raw).unwrap().is_empty());
        }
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
    fn service_area_clipping_kml_polygon_tuples() {
        let kml = "<Placemark><name>Park</name><Polygon>\
            <outerBoundaryIs><LinearRing><coordinates>0,0 1,0 1,1 0,1 0,0</coordinates></LinearRing></outerBoundaryIs>\
            <innerBoundaryIs><LinearRing><coordinates>0.2,0.2 0.8,0.2 0.8,0.8 0.2,0.8 0.2,0.2</coordinates></LinearRing></innerBoundaryIs>\
            </Polygon></Placemark>";
        let expected = parse_kml(kml).unwrap();
        for (ring, vertices) in [("exterior", "1,0 1,1"), ("hole 1", "0.8,0.2 0.8,0.8")] {
            let with_height = vertices.replace(' ', ",-12.5 ");
            assert_eq!(
                parse_kml(&kml.replace(vertices, &with_height)).unwrap(),
                expected
            );
            let merged = vertices.replace(' ', ",");
            for broken in [
                merged,
                vertices.replace(' ', ", "),
                vertices.replace(' ', ",bogus "),
                vertices.replace(' ', ",NaN "),
                vertices.replace(' ', ",inf "),
            ] {
                let error = parse_kml(&kml.replace(vertices, &broken)).unwrap_err();
                assert!(error.contains("Park") && error.contains(ring), "{error}");
            }
        }
    }

    #[test]
    fn kml_legacy_point_tolerates_extra_fields() {
        for tuple in ["1,2,unknown", "1,2,3,4"] {
            let raw = format!("<Placemark><Point><coordinates>{tuple}</coordinates></Placemark>");
            assert_eq!(
                parse_kml(&raw).unwrap()[0].geometry,
                VectorGeometry::Point { lat: 2., lon: 1. }
            );
        }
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
