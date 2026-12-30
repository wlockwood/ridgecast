//! Provider inventories with bounded work and explicit completeness.
use super::{AssetKind, AssetSpec, Discovery, ReadContext, RemoteAsset, io};
use crate::engine::lidar::{SurfaceError, SurfaceErrorCode, SurfaceResult, sources::LidarSource};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
mod aist;
mod indexes;
mod indiana;
mod metadata;
mod mexico;
mod pdok;
mod providers;
mod stac;
#[cfg(test)]
mod tests;
mod wisconsin;
const MAX_PAGES: usize = 256;
const MAX_ASSETS: usize = 16_384;
const MAX_METADATA_BYTES: usize = 64 * 1024 * 1024;
const MAX_DOCUMENT_BYTES: usize = 8 * 1024 * 1024;
const MAX_HEADER_PROBES: usize = 2048;
const MAX_NOTES: usize = 16;

fn failure(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::CatalogUnavailable, detail)
}
fn bounded(detail: &str) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}
fn join(base: &str, href: &str) -> Option<String> {
    if href.len() > 16 * 1024 {
        return None;
    }
    let parent = reqwest::Url::parse(base).ok()?;
    let mut url = parent.join(href).ok()?;
    if url.scheme() == "http" && parent.scheme() == "https" && url.host_str() == parent.host_str() {
        url.set_scheme("https").ok()?;
    }
    let fixture_http = cfg!(test)
        && url.scheme() == "http"
        && url
            .host_str()
            .is_some_and(|host| matches!(host, "127.0.0.1" | "localhost" | "[::1]"));
    ((url.scheme() == "https" || fixture_http)
        && url.username().is_empty()
        && url.password().is_none())
    .then(|| url.to_string())
}
fn intersects(a: Option<[f64; 4]>, b: [f64; 4]) -> bool {
    a.is_none_or(|a| a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1])
}
fn valid_bounds(a: [f64; 4]) -> Option<[f64; 4]> {
    (a.iter().all(|v| v.is_finite())
        && a[0] >= -180.0
        && a[2] <= 180.0
        && a[1] >= -90.0
        && a[3] <= 90.0
        && a[0] <= a[2]
        && a[1] <= a[3])
        .then_some(a)
}
fn bbox(value: &Value) -> Option<[f64; 4]> {
    let a = value.get("bbox")?.as_array()?;
    valid_bounds(match a.len() {
        4 => [
            a[0].as_f64()?,
            a[1].as_f64()?,
            a[2].as_f64()?,
            a[3].as_f64()?,
        ],
        6 => [
            a[0].as_f64()?,
            a[1].as_f64()?,
            a[3].as_f64()?,
            a[4].as_f64()?,
        ],
        _ => return None,
    })
}
fn geometry_bbox(value: &Value) -> Option<[f64; 4]> {
    if let Some(b) = bbox(value) {
        return Some(b);
    }
    for keys in [
        ["XMin", "YMin", "XMax", "YMax"],
        ["xmin", "ymin", "xmax", "ymax"],
        ["minX", "minY", "maxX", "maxY"],
    ] {
        if let (Some(w), Some(s), Some(e), Some(n)) = (
            value.get(keys[0]).and_then(Value::as_f64),
            value.get(keys[1]).and_then(Value::as_f64),
            value.get(keys[2]).and_then(Value::as_f64),
            value.get(keys[3]).and_then(Value::as_f64),
        ) {
            return valid_bounds([w, s, e, n]);
        }
    }
    let geometry = value.get("geometry").unwrap_or(value);
    fn visit(value: &Value, b: &mut [f64; 4], depth: usize) {
        if depth > 32 {
            return;
        }
        if let Some(a) = value.as_array() {
            if a.len() >= 2 && a[0].is_number() && a[1].is_number() {
                if let (Some(x), Some(y)) = (a[0].as_f64(), a[1].as_f64()) {
                    b[0] = b[0].min(x);
                    b[1] = b[1].min(y);
                    b[2] = b[2].max(x);
                    b[3] = b[3].max(y)
                }
            } else {
                for v in a {
                    visit(v, b, depth + 1)
                }
            }
        }
    }
    let mut b = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    if let Some(c) = geometry
        .get("coordinates")
        .or_else(|| geometry.get("rings"))
    {
        visit(c, &mut b, 0);
        return valid_bounds(b);
    }
    let g = value
        .pointer("/geography/geography")
        .or_else(|| value.get("geography"))?;
    if g.get("coordinateSystemId").and_then(Value::as_u64) != Some(4326) {
        return None;
    }
    let text = g.get("wellKnownText")?.as_str()?;
    static NUMBERS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"[-+]?(?:\d+(?:\.\d*)?|\.\d+)(?:[eE][-+]?\d+)?")
            .expect("constant WKT number pattern")
    });
    let mut n = NUMBERS
        .find_iter(text)
        .filter_map(|m| m.as_str().parse::<f64>().ok());
    while let (Some(x), Some(y)) = (n.next(), n.next()) {
        b[0] = b[0].min(x);
        b[1] = b[1].min(y);
        b[2] = b[2].max(x);
        b[3] = b[3].max(y);
    }
    valid_bounds(b)
}
fn property<'a>(item: &'a Value, key: &str) -> Option<&'a Value> {
    item.get("properties")
        .or_else(|| item.get("attributes"))
        .and_then(|p| p.get(key))
        .or_else(|| item.get(key))
}
fn text_id(v: &Value) -> Option<String> {
    v.as_str()
        .map(str::to_owned)
        .or_else(|| v.as_u64().map(|v| v.to_string()))
}
fn epsg(item: &Value) -> Option<u32> {
    property(item, "proj:epsg")
        .and_then(Value::as_u64)
        .and_then(|v| u32::try_from(v).ok())
        .or_else(|| {
            property(item, "proj:code")
                .and_then(Value::as_str)
                .and_then(|s| s.strip_prefix("EPSG:"))
                .and_then(|s| s.parse().ok())
        })
        .or_else(|| {
            let p = property(item, "proj:projjson")?;
            let h = p
                .get("components")
                .and_then(Value::as_array)
                .and_then(|a| {
                    a.iter()
                        .find(|v| v.get("type").and_then(Value::as_str) != Some("VerticalCRS"))
                })
                .unwrap_or(p);
            if h.pointer("/id/authority").and_then(Value::as_str) != Some("EPSG") {
                return None;
            }
            h.pointer("/id/code")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
        })
}
fn units(value: &str) -> Option<f64> {
    match value
        .split('(')
        .next()
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "m" | "meter" | "meters" | "metre" | "metres" => Some(1.0),
        "us survey foot" | "us survey feet" | "us-ft" | "ftus" | "foot_us" => Some(1200.0 / 3937.0),
        "foot" | "feet" | "ft" | "international foot" => Some(0.3048),
        _ => None,
    }
}
fn vertical_datum(item: &Value) -> Option<String> {
    property(item, "vertical:datum")
        .or_else(|| property(item, "proj:vertical_datum"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            let v = property(item, "proj:projjson")?
                .get("components")?
                .as_array()?
                .iter()
                .find(|v| v.get("type").and_then(Value::as_str) == Some("VerticalCRS"))?;
            match (
                v.pointer("/id/authority").and_then(Value::as_str),
                v.pointer("/id/code").and_then(Value::as_u64),
            ) {
                (Some(a), Some(c)) => Some(format!("{a}:{c}")),
                _ => v.get("name").and_then(Value::as_str).map(str::to_owned),
            }
        })
}
fn raster_units(item: &Value) -> Option<f64> {
    let b = property(item, "raster:bands")?;
    b.pointer("/0/unit")
        .or_else(|| b.get("unit"))
        .and_then(Value::as_str)
        .and_then(units)
}
fn reference(source: &LidarSource) -> AssetSpec {
    let mut a = AssetSpec::new(&source.discovery.url);
    a.vertical_scale_m = units(&source.quality.vertical_units);
    a.token_url = source.access.token_url.clone();
    a.bbox_is_envelope = source
        .discovery
        .parameters
        .get("bbox_is_envelope")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    a.public_azure = source.discovery.r#type == "direct_raster"
        && source.access.authentication == "none"
        && source.access.token_url.is_none();
    let d = source.quality.vertical_datum.trim();
    if !d.is_empty()
        && !["unknown", "inspect", "varies", "verify", "source metadata"]
            .iter()
            .any(|w| d.to_ascii_lowercase().contains(w))
    {
        a.vertical_datum = Some(d.into());
    }
    static CRS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(?i)EPSG:\s*(\d+)").expect("constant EPSG pattern")
    });
    a.epsg = CRS
        .captures(&source.quality.horizontal_crs)
        .and_then(|c| c[1].parse().ok());
    a
}
fn asset_spec(source: &LidarSource, item: &Value, asset: &Value, base: &str) -> Option<AssetSpec> {
    let mut a = reference(source);
    a.url = join(base, asset.get("href").and_then(Value::as_str)?)?;
    a.epsg = epsg(asset).or_else(|| epsg(item)).or(a.epsg);
    a.bbox = geometry_bbox(asset).or_else(|| geometry_bbox(item));
    a.vertical_scale_m = raster_units(asset)
        .or_else(|| raster_units(item))
        .or(a.vertical_scale_m);
    a.vertical_datum = vertical_datum(asset)
        .or_else(|| vertical_datum(item))
        .or(a.vertical_datum);
    Some(a)
}
fn kind(url: &str, media: &str) -> Option<AssetKind> {
    let path = reqwest::Url::parse(url).ok()?.path().to_ascii_lowercase();
    let media = media.to_ascii_lowercase();
    if path.ends_with("ept.json") {
        Some(AssetKind::Ept)
    } else if path.ends_with(".copc.laz") || media.contains("copc") {
        Some(AssetKind::Copc)
    } else if path.ends_with(".las")
        || path.ends_with(".laz")
        || path.ends_with(".zip")
        || matches!(
            media.as_str(),
            "las" | "laz" | "application/vnd.las" | "application/vnd.laszip"
        )
    {
        Some(AssetKind::Las)
    } else if path.ends_with(".tif")
        || path.ends_with(".tiff")
        || media.contains("geotiff")
        || media.contains("cloud-optimized")
    {
        Some(AssetKind::RasterPair)
    } else {
        None
    }
}
fn wanted(source: &LidarSource, kind: AssetKind) -> bool {
    match source.product.as_str() {
        "point_cloud" => matches!(
            kind,
            AssetKind::Ept | AssetKind::Copc | AssetKind::Las | AssetKind::CsvPair
        ),
        "dsm" | "height_above_ground" => matches!(
            kind,
            AssetKind::RasterPair | AssetKind::HeightRaster | AssetKind::ArcGisPair
        ),
        "mixed" => true,
        _ => false,
    }
}
fn remote(
    id: String,
    acquisition: String,
    kind: AssetKind,
    surface: AssetSpec,
    ground: Option<AssetSpec>,
    year: u16,
) -> RemoteAsset {
    RemoteAsset {
        id,
        acquisition_id: acquisition,
        year,
        kind,
        bbox: surface.bbox,
        surface,
        ground,
    }
}
fn note(found: &mut Discovery, message: impl AsRef<str>) {
    found.complete = false;
    if found.notes.len() < MAX_NOTES {
        found.notes.push(failure(message).detail);
    }
}
fn check_assets(assets: &[RemoteAsset]) -> SurfaceResult<()> {
    if assets.len() > MAX_ASSETS {
        Err(bounded("LiDAR inventory exceeds bounded asset count"))
    } else {
        Ok(())
    }
}

/// One allowance shared by every nested catalog, layer and pagination branch.
struct Session<'a> {
    context: &'a ReadContext,
    pages: usize,
    bytes: usize,
    probes: usize,
    ground: Option<LidarSource>,
}
impl<'a> Session<'a> {
    fn new(context: &'a ReadContext) -> Self {
        Self {
            context,
            pages: 0,
            bytes: 0,
            probes: 0,
            ground: None,
        }
    }
    fn request(&mut self) -> SurfaceResult<()> {
        self.context.check()?;
        if self.pages >= MAX_PAGES {
            return Err(bounded("LiDAR discovery page budget exceeded"));
        }
        self.pages += 1;
        Ok(())
    }
    fn count(&mut self, bytes: usize) -> SurfaceResult<()> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > MAX_METADATA_BYTES {
            return Err(bounded("LiDAR discovery metadata budget exceeded"));
        }
        Ok(())
    }
    fn json(&mut self, url: &str) -> SurfaceResult<Value> {
        self.request()?;
        let key = metadata::key("GET", url, &())?;
        if let Some(bytes) = metadata::get(&key, self.context)? {
            self.count(bytes.len())?;
            return serde_json::from_slice(&bytes)
                .map_err(|_| failure("Cached provider inventory returned invalid JSON"));
        }
        let b = io::get(&AssetSpec::new(url), MAX_DOCUMENT_BYTES, self.context)?;
        self.count(b.len())?;
        let result: SurfaceResult<Value> = serde_json::from_slice(&b)
            .map_err(|_| failure("Provider inventory returned invalid JSON"));
        self.context.check()?;
        if result
            .as_ref()
            .is_ok_and(|value| value.get("error").is_none())
        {
            metadata::store(key, b, self.context)?;
        }
        result
    }
    fn text(&mut self, url: &str) -> SurfaceResult<String> {
        self.request()?;
        let key = metadata::key("GET", url, &())?;
        if let Some(bytes) = metadata::get(&key, self.context)? {
            self.count(bytes.len())?;
            return String::from_utf8(bytes.as_ref().clone())
                .map_err(|_| failure("Cached provider inventory is not UTF-8"));
        }
        let b = io::get(&AssetSpec::new(url), MAX_DOCUMENT_BYTES, self.context)?;
        self.count(b.len())?;
        let bytes = metadata::store(key, b, self.context)?;
        String::from_utf8(bytes.as_ref().clone())
            .map_err(|_| failure("Provider inventory is not UTF-8"))
    }
    fn post_json(&mut self, url: &str, body: &Value) -> SurfaceResult<Value> {
        self.request()?;
        let key = metadata::key("POST_JSON", url, body)?;
        if let Some(bytes) = metadata::get(&key, self.context)? {
            self.count(bytes.len())?;
            return serde_json::from_slice(&bytes)
                .map_err(|_| failure("Cached provider inventory returned invalid JSON"));
        }
        let v = io::post_json(url, body, self.context)?;
        self.count(value_size(&v))?;
        if v.get("error").is_none() {
            metadata::store(key, metadata::encoded(&v)?, self.context)?;
        }
        Ok(v)
    }
    fn post_form(&mut self, url: &str, fields: &[(String, String)]) -> SurfaceResult<Value> {
        self.request()?;
        let key = metadata::key("POST_FORM", url, &fields)?;
        if let Some(bytes) = metadata::get(&key, self.context)? {
            self.count(bytes.len())?;
            return serde_json::from_slice(&bytes)
                .map_err(|_| failure("Cached provider inventory returned invalid JSON"));
        }
        let v = io::post_form(url, fields, self.context)?;
        self.count(value_size(&v))?;
        if v.get("error").is_none() {
            metadata::store(key, metadata::encoded(&v)?, self.context)?;
        }
        Ok(v)
    }
}
fn value_size(value: &Value) -> usize {
    match value {
        Value::String(t) => t.len().saturating_add(2),
        Value::Array(v) => v.iter().fold(2usize, |n, v| {
            n.saturating_add(value_size(v)).saturating_add(1)
        }),
        Value::Object(v) => v.iter().fold(2usize, |n, (k, v)| {
            n.saturating_add(k.len())
                .saturating_add(value_size(v))
                .saturating_add(4)
        }),
        _ => 24,
    }
}
pub(crate) fn adapter(source: &LidarSource) -> Option<&'static str> {
    if unsupported_reason(source).is_some() {
        return None;
    }
    if !source.provides_surface_clutter()
        || source.integration.status == "excluded"
        || source.id == "usa-lidar-frontend"
    {
        return None;
    }
    if source.native_provider().is_some() {
        return Some("legacy_ept");
    }
    if matches!(
        source.id.as_str(),
        "japan-tokyo-aist-copc" | "japan-nagasaki-lidar" | "japan-hyogo-aist-copc"
    ) && source.discovery.url.contains("/3ddb_demo/api/")
    {
        return Some("aist_3ddb");
    }
    if source.id == "netherlands-ahn-lidar" && source.discovery.url.contains("service.pdok.nl/") {
        return Some("pdok_ahn");
    }
    if source.id == "mexico-usumacinta-ncalm"
        && source.discovery.url
            == "https://opentopography.s3.sdsc.edu/raster/MX19_Inomata/MX19_Inomata_hh.vrt"
    {
        return Some("mexico_usumacinta");
    }
    if source.id == "uk-england-ea-lidar"
        && source.discovery.url
            == "https://environment.data.gov.uk/geoservices/datasets/9ba4d5ac-d596-445a-9056-dae3ddec0178/wcs"
    {
        return Some("england_wcs");
    }
    let u = &source.discovery.url;
    if kind(u, "").is_some_and(|kind| wanted(source, kind)) {
        return Some("direct_asset");
    }
    if matches!(
        source.id.as_str(),
        "wi-wisconsinview" | "wi-wisconsinview-archive"
    ) {
        return Some("wisconsin");
    }
    if source.id == "mn-mntopo-original-pointcloud" {
        return Some("minnesota");
    }
    if source.id == "oh-ogrip-geodata" {
        return Some("ohio");
    }
    if source.id == "nd-dwr-lidar" {
        return Some("north_dakota");
    }
    if source.id == "la-lsu-atlas-raw-points" {
        return Some("louisiana");
    }
    if source.id == "mt-msl-dsm" {
        return Some("montana");
    }
    if source.id == "vt-vcgi-open-elevation" {
        return Some("vermont");
    }
    if source.id == "sd-geological-survey-lidar" {
        return Some("south_dakota");
    }
    if source.id == "in-igio-aws" {
        return Some("indiana");
    }
    if u.contains("lidarportal.dnr.wa.gov/") {
        return Some("washington");
    }
    if u.contains("elevation.alaska.gov/") {
        return Some("alaska");
    }
    if u.contains("data.neonscience.org/") {
        return Some("neon");
    }
    if u.contains("coloradohazardmapping.com/") {
        return Some("colorado");
    }
    if u.contains("api.tnris.org/") {
        return Some("texas");
    }
    if u.contains("noaa-nos-coastal-lidar-pds") && u.contains("/laz/") && !u.ends_with(".json") {
        return Some("noaa_mission");
    }
    if u.contains("portal.opentopography.org/") {
        return Some("opentopography");
    }
    if u.contains("/sharing/rest/content/items/") {
        return Some("portal_item");
    }
    if matches!(
        source.id.as_str(),
        "usgs-3dep-staged-laz" | "usgs-3dep-rockyweb"
    ) {
        return Some("usgs_staged");
    }
    match source.discovery.r#type.as_str() {
        "stac_api" | "stac_catalog" | "static_stac" => Some("stac"),
        "direct_raster" | "arcgis_image_server" => Some("raster"),
        "arcgis_map_server" => Some("arcgis_index"),
        "s3_prefix" | "s3_compatible" => Some("s3"),
        "http_directory" | "portal" | "web_catalog" | "custom_json" | "rest_api" => {
            Some("inventory")
        }
        _ => None,
    }
}

/// Source-specific registration blockers. Protocol availability alone cannot
/// make an unbound web application or incompatible raster codec executable.
pub fn unsupported_reason(source: &LidarSource) -> Option<String> {
    if !source.provides_surface_clutter() {
        return Some("Ground companion; this product does not supply above-ground clutter".into());
    }
    if source.integration.status == "excluded" {
        return Some(source.integration.reason.clone());
    }
    if source.id == "usa-lidar-frontend" {
        return Some(
            "Application frontend; no independent numerical delivery inventory is configured"
                .into(),
        );
    }
    if source
        .discovery
        .parameters
        .get("request_payer")
        .and_then(Value::as_str)
        == Some("requester")
    {
        return Some(
            "Requester Pays S3 requires authenticated AWS signing and billing credentials".into(),
        );
    }
    if source.id == "opentopography-federated-federal"
        || source.discovery.url.contains("/usgsDataset?")
    {
        return Some("Federated OpenTopography export is not an original-hosted bulk collection; its export credentials and selected federal delivery binding are not configured".into());
    }
    if source.product == "dsm" && source.discovery.url.contains("portal.opentopography.org/") {
        return Some("OpenTopography raster collection has no verified downloadable same-survey DSM/DTM pair; the original point-cloud route cannot be substituted for the selected DSM".into());
    }
    if source.id == "ca-ornl-dsm-2523-dsm" {
        return Some("ORNL DAAC numerical files require an Earthdata-authenticated asset route and matching ground; the DOI landing page supplies neither".into());
    }
    if source.id == "or-dogami-legacy-dsm" {
        return Some("Legacy DOGAMI publication bundles include Esri GRID products; no verified GeoTIFF DSM/DTM delivery pair is bound".into());
    }
    if source.id == "ky-dgi-first-return-dsm" {
        return Some("KyFromAbove Phase 2 DSM and DEM ImageServers do not expose queryable raster acquisition records (HTTP 400); a same-acquisition mosaic lock cannot be established".into());
    }
    if source.id == "nh-granit-dsm" {
        return Some("NH DSM combines eight collections through January 2020, while the advertised bare-earth service is 2022 and both reject catalog queries; no verified matching acquisition pair is available".into());
    }
    if source.id == "id-ilc-project-pointcloud" {
        return Some("Idaho's project map links point-cloud delivery through Globus sign-in; the public DSM/terrain layer packages do not supply the selected point-cloud files".into());
    }
    if matches!(
        source.id.as_str(),
        "in-iu-isdp-point-cloud" | "in-iu-isdp-dsm"
    ) {
        return Some("Indiana Spatial Data Portal elevation downloads use a free account and its My Downloads export workflow; no authenticated export route is configured".into());
    }
    if source.id == "nc-ncem-sdd-point-cloud" {
        return Some("North Carolina Spatial Data Download requires its registered-account download workflow; no authenticated point-cloud inventory/export route is configured".into());
    }
    if matches!(
        source.discovery.r#type.as_str(),
        "arcgis_image_server" | "direct_raster"
    ) && source.product == "dsm"
        && source.ground.matching_source_id.is_none()
        && indexes::known_ground_url(source).is_none()
    {
        return Some(
            "Absolute DSM has no configured verified same-survey terrain companion".into(),
        );
    }
    if matches!(source.discovery.r#type.as_str(), "portal" | "web_catalog")
        && !source.discovery.url.contains("portal.opentopography.org/")
        && !source
            .discovery
            .url
            .contains("/sharing/rest/content/items/")
        && !kind(&source.discovery.url, "").is_some_and(|kind| wanted(source, kind))
        && !matches!(
            source.id.as_str(),
            "ms-maris-lidar"
                | "wa-pslc-historical"
                | "mn-mntopo-original-pointcloud"
                | "oh-ogrip-geodata"
                | "nd-dwr-lidar"
                | "sd-geological-survey-lidar"
        )
    {
        return Some("Selected web map/portal has no bound spatial numerical tile inventory; its application page cannot be treated as a LAS or DSM download index".into());
    }
    if source.native_provider().is_none()
        && !matches!(
            source.discovery.r#type.as_str(),
            "stac_api"
                | "stac_catalog"
                | "static_stac"
                | "direct_raster"
                | "arcgis_image_server"
                | "arcgis_map_server"
                | "s3_prefix"
                | "s3_compatible"
                | "http_directory"
                | "portal"
                | "web_catalog"
                | "custom_json"
                | "rest_api"
        )
    {
        return Some(format!(
            "No executable numerical discovery protocol is bound for {}",
            source.discovery.r#type
        ));
    }
    None
}
#[cfg(test)]
pub(crate) fn discover(
    source: &LidarSource,
    area: [f64; 4],
    ctx: &ReadContext,
) -> SurfaceResult<Discovery> {
    let snapshot = crate::engine::lidar::sources::snapshot();
    discover_in_catalog(source, &snapshot.catalog, area, ctx)
}
pub(crate) fn discover_in_catalog(
    source: &LidarSource,
    catalog: &crate::engine::lidar::sources::SourceCatalog,
    area: [f64; 4],
    ctx: &ReadContext,
) -> SurfaceResult<Discovery> {
    ctx.check()?;
    valid_bounds(area).ok_or_else(|| failure("Invalid geographic discovery bounds"))?;
    let mode = adapter(source).ok_or_else(|| {
        failure(format!(
            "{} has no supported numerical clutter delivery route",
            source.name
        ))
    })?;
    let mut session = Session::new(ctx);
    session.ground = source
        .ground
        .matching_source_id
        .as_deref()
        .and_then(|id| catalog.source(id))
        .cloned();
    let mut found = match mode {
        "aist_3ddb" => aist::discover(source, area, &mut session)?,
        "pdok_ahn" => pdok::discover(source, area, &mut session)?,
        "mexico_usumacinta" => mexico::discover(source, area, &mut session)?,
        "stac" => stac::discover(source, area, &mut session)?,
        "england_wcs" | "raster" | "direct_asset" => {
            let kind = (mode == "england_wcs").then_some(AssetKind::WcsPair);
            indexes::direct(source, area, &mut session, kind)?
        }
        "arcgis_index" => indexes::arcgis(source, area, &mut session)?,
        "s3" => indexes::s3(source, area, &mut session)?,
        "wisconsin" => wisconsin::discover(source, area, &mut session)?,
        "washington" | "alaska" => {
            providers::project_portal(source, area, &mut session, mode == "alaska")?
        }
        "neon" => providers::neon(source, area, &mut session)?,
        "colorado" => providers::colorado(source, area, &mut session)?,
        "texas" => providers::texas(source, area, &mut session)?,
        "minnesota" => providers::minnesota(source, area, &mut session)?,
        "ohio" => providers::ohio(source, area, &mut session)?,
        "north_dakota" => providers::north_dakota(source, area, &mut session)?,
        "louisiana" => providers::louisiana(source, area, &mut session)?,
        "montana" => providers::montana(source, area, &mut session)?,
        "vermont" => providers::vermont(source, area, &mut session)?,
        "south_dakota" => providers::south_dakota(source, area, &mut session)?,
        "indiana" => indiana::discover(source, area, &mut session)?,
        "usgs_staged" => providers::usgs_staged(source, area, &mut session)?,
        "noaa_mission" => providers::noaa_mission(source, area, &mut session)?,
        "opentopography" => providers::opentopography(source, area, &mut session)?,
        "portal_item" => indexes::portal_item(source, area, &mut session)?,
        "inventory" if source.discovery.url.ends_with("ept.json") => {
            indexes::direct(source, area, &mut session, None)?
        }
        "inventory" => indexes::inventory(source, area, &mut session)?,
        _ => {
            return Err(failure(
                "Native EPT discovery must use its existing resolver",
            ));
        }
    };
    check_assets(&found.assets)?;
    for asset in &mut found.assets {
        let original = asset.surface.url.clone();
        asset.surface.url = io::canonical_url(&original)?;
        if asset.id == original {
            asset.id = asset.surface.url.clone();
        }
        if asset.acquisition_id == original {
            asset.acquisition_id = asset.surface.url.clone();
        }
        if let Some(ground) = &mut asset.ground {
            ground.url = io::canonical_url(&ground.url)?;
        }
    }
    let mut seen = HashSet::new();
    found.assets.retain(|a| {
        intersects(a.bbox, area)
            && seen.insert((
                a.surface.url.clone(),
                a.ground.as_ref().map(|g| g.url.clone()),
            ))
    });
    let unpaired = found.assets.iter().any(|a| {
        matches!(
            a.kind,
            AssetKind::RasterPair
                | AssetKind::AlignedRasterPair
                | AssetKind::ArcGisPair
                | AssetKind::WcsPair
                | AssetKind::CsvPair
        ) && a.ground.is_none()
    });
    found.assets.retain(|a| {
        !matches!(
            a.kind,
            AssetKind::RasterPair
                | AssetKind::AlignedRasterPair
                | AssetKind::ArcGisPair
                | AssetKind::WcsPair
                | AssetKind::CsvPair
        ) || a.ground.is_some()
    });
    if unpaired {
        note(
            &mut found,
            "A numerical DSM has no verified matching survey/grid ground companion",
        )
    }
    if found.assets.is_empty() {
        return Err(SurfaceError::new(
            if found.complete {
                SurfaceErrorCode::NoAcquisitionCoverage
            } else {
                SurfaceErrorCode::CatalogUnavailable
            },
            found.notes.first().cloned().unwrap_or_else(|| {
                format!(
                    "{} returned no numerical clutter assets intersecting this request",
                    source.name
                )
            }),
        ));
    }
    Ok(found)
}
fn header_filter(
    mut found: Discovery,
    area: [f64; 4],
    session: &mut Session<'_>,
) -> SurfaceResult<Discovery> {
    let mut assets = std::mem::take(&mut found.assets);
    let mut probes = Vec::new();
    for (index, asset) in assets.iter().enumerate() {
        if asset.bbox.is_none()
            && matches!(
                asset.kind,
                AssetKind::Las | AssetKind::Copc | AssetKind::Ept
            )
        {
            if session.probes >= MAX_HEADER_PROBES {
                note(
                    &mut found,
                    "Point-file spatial-index budget reached; provider tile index is needed",
                );
                assets.truncate(index);
                break;
            }
            session.probes += 1;
            probes.push(index);
        }
    }

    let batch = super::super::net::current_transfer_batch();
    let total = probes.len();
    let mut checked = 0;
    let mut unavailable = 0;
    let mut bounds = vec![None; total];
    let publish = |checked, unavailable| {
        if let Some(batch) = &batch {
            batch.set_work("file headers checked", checked, unavailable, total);
        }
    };
    if total > 0 {
        if let Some(batch) = &batch {
            batch.activity("Checking file headers for overlapping LiDAR coverage");
        }
        publish(0, 0);
    }
    super::queue::drain(
        total,
        2 * crate::engine::lidar::surface::memory::NATIVE_METADATA_BYTES,
        |job, _, emit| {
            session.context.check()?;
            let result = crate::engine::lidar::surface::remote_points::asset_bounds(
                &assets[probes[job]],
                session.context,
            );
            if let Err(error) = &result
                && crate::engine::lidar::report::fatal(error)
            {
                return Err(error.clone());
            }
            emit((job, result));
            Ok(())
        },
        |(job, result)| {
            if result.is_ok() {
                checked += 1;
            } else {
                unavailable += 1;
            }
            bounds[job] = Some(result);
            publish(checked, unavailable);
        },
    )?;
    session.context.check()?;
    let mut remove = HashSet::new();
    for (index, result) in probes.into_iter().zip(bounds.into_iter().flatten()) {
        match result {
            Ok(bbox) => {
                assets[index].bbox = Some(bbox);
                assets[index].surface.bbox = Some(bbox);
            }
            Err(error) => {
                remove.insert(index);
                note(
                    &mut found,
                    format!(
                        "Provider point file could not be spatially indexed: {}",
                        error.detail
                    ),
                );
            }
        }
    }
    found.assets = assets
        .into_iter()
        .enumerate()
        .filter_map(|(index, asset)| {
            (!remove.contains(&index) && intersects(asset.bbox, area)).then_some(asset)
        })
        .collect();
    Ok(found)
}
