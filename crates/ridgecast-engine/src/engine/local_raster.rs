//! Strict content-addressed local raster imports. All file operations belong on workers.
use crate::engine::terrain::{RasterBounds, TerrainTile};
use crate::export_job::ExportControl;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    io::{Read, Seek, SeekFrom},
    path::{Path, PathBuf},
    sync::{Arc, RwLock},
};
use tiff::{
    decoder::{Decoder, DecodingResult},
    tags::Tag,
};
/// Largest accepted raster, in pixels.
pub const MAX_PIXELS: usize = 16_000_000;
/// Largest accepted GeoTIFF file, in bytes.
pub const MAX_SOURCE_BYTES: u64 = 128 * 1024 * 1024;
/// Most rasters decoded in a store at once.
pub const MAX_SOURCES: usize = 16;
/// Most registered local DSM/DTM surface pairs.
pub const MAX_SURFACE_PAIRS: usize = 8;
/// What an imported raster represents; fixes how it is validated and used.
/// `ObstructionHeight` is derived (DSM minus DTM) by `import_surface_pair`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RasterRole {
    BareEarthDem,
    SurfaceDsm,
    SurfaceDtm,
    EsaWorldCover2021,
    ClcplusBackbone2021,
    ClcplusBackbone2023,
    ObstructionHeight,
}
impl RasterRole {
    pub fn is_categorical(self) -> bool {
        matches!(
            self,
            Self::EsaWorldCover2021 | Self::ClcplusBackbone2021 | Self::ClcplusBackbone2023
        )
    }
}
/// Serialized manifest entry for an imported raster. The cached copy is addressed by `sha256`
/// of the file bytes, and `load_registered` refuses a copy whose content or grid changed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalRasterSource {
    pub sha256: String,
    pub name: String,
    pub original_path: PathBuf,
    pub cached_path: PathBuf,
    pub role: RasterRole,
    pub bounds: RasterBounds,
    pub width: usize,
    pub height: usize,
    /// First release accepts metres only. Never silently scales a feet raster.
    pub vertical_units: String,
    pub vertical_datum: String,
    #[serde(default)]
    pub vertical_offset_m: f64,
    #[serde(default = "yes")]
    pub enabled: bool,
}
fn yes() -> bool {
    true
}
#[derive(Debug, Clone)]
pub struct LocalRaster {
    pub source: LocalRasterSource,
    pub tile: Arc<TerrainTile>,
}
impl LocalRaster {
    /// Raw pixel containing the point (north/west edges inclusive, south/east exclusive), with
    /// no interpolation and no `vertical_offset_m`. `None` outside the raster or for NoData.
    ///
    /// Raw on purpose: land-cover class codes and relative surface heights are read through
    /// here, and an offset would corrupt them. Callers that want an elevation above the datum
    /// either use [`Self::elevation`] or add the ground raster's `vertical_offset_m` themselves
    /// (as `itm_dsm` does).
    pub fn nearest(&self, lat: f64, lon: f64) -> Option<f32> {
        let b = &self.source.bounds;
        if lon < b.west || lon >= b.east || lat <= b.south || lat > b.north {
            return None;
        }
        let x = (((lon - b.west) / (b.east - b.west)) * self.source.width as f64).floor() as usize;
        let y =
            (((b.north - lat) / (b.north - b.south)) * self.source.height as f64).floor() as usize;
        self.tile
            .dense_pixels()
            .unwrap_or_default()
            .get(y * self.source.width + x)
            .copied()
            .filter(|v| v.is_finite())
    }
    /// Bilinear elevation in metres including `vertical_offset_m`. NoData neighbours are dropped
    /// and the remaining weights renormalised; `None` only if every neighbour is NoData or the
    /// point is outside the raster. Pixel centres sit at half-pixel offsets.
    pub fn elevation(&self, lat: f64, lon: f64) -> Option<f64> {
        let b = self.source.bounds;
        if !b.contains(lat, lon) || self.source.width == 0 || self.source.height == 0 {
            return None;
        }
        let x = (((lon - b.west) / (b.east - b.west)) * self.source.width as f64 - 0.5)
            .clamp(0., (self.source.width - 1) as f64);
        let y = (((b.north - lat) / (b.north - b.south)) * self.source.height as f64 - 0.5)
            .clamp(0., (self.source.height - 1) as f64);
        // Decimal GeoTIFF tiepoints introduce sub-ULP offsets at exact centers.
        // Snap these centers so a NoData sample cannot borrow a tiny neighbor weight.
        let snap = |v: f64| {
            if (v - v.round()).abs() < 1e-10 {
                v.round()
            } else {
                v
            }
        };
        let x = snap(x);
        let y = snap(y);
        let x0 = x.floor() as usize;
        let y0 = y.floor() as usize;
        let x1 = (x0 + 1).min(self.source.width - 1);
        let y1 = (y0 + 1).min(self.source.height - 1);
        let dx = x - x0 as f64;
        let dy = y - y0 as f64;
        let mut sum = 0.;
        let mut weights = 0.;
        for (column, row, weight) in [
            (x0, y0, (1. - dx) * (1. - dy)),
            (x1, y0, dx * (1. - dy)),
            (x0, y1, (1. - dx) * dy),
            (x1, y1, dx * dy),
        ] {
            if let Some(value) = self
                .tile
                .dense_pixels()
                .unwrap_or_default()
                .get(row * self.source.width + column)
                && value.is_finite()
            {
                sum += *value as f64 * weight;
                weights += weight;
            }
        }
        if weights > 0. {
            Some(sum / weights + self.source.vertical_offset_m)
        } else {
            None
        }
    }
}
/// Immutable decoded payload and an eager worker-built content/geometry identity.
/// Capturing this value never reads pixels or performs file I/O.
#[derive(Clone, Debug)]
pub struct RasterSnapshot {
    pub raster: Arc<LocalRaster>,
    pub digest: [u8; 32],
}
impl RasterSnapshot {
    pub(crate) fn new(raster: LocalRaster) -> Self {
        let mut hash = Sha256::new();
        hash.update(crate::engine::coverage_cache::stable_digest(&raster.source));
        hash.update((raster.tile.width as u64).to_le_bytes());
        hash.update((raster.tile.height as u64).to_le_bytes());
        for value in raster.tile.dense_pixels().unwrap_or_default() {
            hash.update(value.to_le_bytes());
        }
        Self {
            raster: Arc::new(raster),
            digest: hash.finalize().into(),
        }
    }
}
impl std::ops::Deref for RasterSnapshot {
    type Target = LocalRaster;
    fn deref(&self) -> &Self::Target {
        &self.raster
    }
}

/// Decoded rasters keyed by source hash, bounded to `MAX_SOURCES` and 256 MiB. `revision` bumps
/// on every change so readers can invalidate derived data.
#[derive(Default)]
pub struct LocalRasterStore {
    rasters: RwLock<HashMap<String, RasterSnapshot>>,
    restore_lock: std::sync::Mutex<()>,
    revision: std::sync::atomic::AtomicU64,
}
impl LocalRasterStore {
    /// Shares already validated immutable payloads and digests without scanning pixels.
    pub(crate) fn fork(&self) -> Self {
        Self {
            rasters: RwLock::new(
                self.rasters
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            restore_lock: std::sync::Mutex::new(()),
            revision: std::sync::atomic::AtomicU64::new(0),
        }
    }
    /// Swaps the whole store for `rasters` if they fit the count and memory budgets; on `Err`
    /// the existing contents are untouched. Hashes every pixel, so worker threads only.
    pub fn replace(&self, rasters: Vec<LocalRaster>) -> Result<(), String> {
        let mut replacements = HashMap::new();
        for raster in rasters {
            replacements.insert(raster.source.sha256.clone(), RasterSnapshot::new(raster));
        }
        if replacements.len() > MAX_SOURCES
            || replacements
                .values()
                .map(|r| r.tile.mem_bytes())
                .sum::<usize>()
                > 256 * 1024 * 1024
        {
            return Err("Decoded local sources exceed 16 rasters or the 256 MiB budget.".into());
        }
        self.publish(replacements)
    }

    /// Installs a worker-populated store without rehashing its decoded payloads.
    pub(crate) fn replace_prepared(&self, prepared: Self) -> Result<(), String> {
        let replacements = prepared
            .rasters
            .into_inner()
            .map_err(|_| "Prepared local source lock poisoned")?;
        self.publish(replacements)
    }

    fn publish(&self, replacements: HashMap<String, RasterSnapshot>) -> Result<(), String> {
        *self
            .rasters
            .write()
            .map_err(|_| "Local source lock poisoned")? = replacements;
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    pub fn insert(&self, raster: LocalRaster) -> Result<(), String> {
        // Hash before taking the store lock: hover readers must not wait on pixels.
        let raster = RasterSnapshot::new(raster);
        let mut m = self
            .rasters
            .write()
            .map_err(|_| "Local source lock poisoned")?;
        if !m.contains_key(&raster.source.sha256) && m.len() >= MAX_SOURCES {
            return Err("At most 16 local rasters may be decoded at once.".into());
        }
        let bytes = m.values().map(|v| v.tile.mem_bytes()).sum::<usize>();
        if bytes + raster.tile.mem_bytes() > 256 * 1024 * 1024
            && !m.contains_key(&raster.source.sha256)
        {
            return Err(
                "Decoded local raster budget is 256 MiB; remove a source or use a smaller survey."
                    .into(),
            );
        }
        m.insert(raster.source.sha256.clone(), raster);
        self.revision
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }
    pub fn revision(&self) -> u64 {
        self.revision.load(std::sync::atomic::Ordering::Relaxed)
    }
    pub fn get(&self, source: &LocalRasterSource) -> Option<Arc<LocalRaster>> {
        self.snapshot(source).map(|snapshot| snapshot.raster)
    }
    pub fn snapshot(&self, source: &LocalRasterSource) -> Option<RasterSnapshot> {
        self.rasters.read().ok()?.get(&source.sha256).cloned()
    }
    /// Drops every decoded raster not named in `sources`.
    pub fn retain(&self, sources: &[LocalRasterSource]) {
        if let Ok(mut m) = self.rasters.write() {
            let before = m.len();
            m.retain(|id, _| sources.iter().any(|s| &s.sha256 == id));
            if m.len() != before {
                self.revision
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
    /// Re-decodes `sources` from their cached copies (e.g. after loading a project) and drops
    /// everything else. Returns one message per source that failed; a failed source is removed
    /// so stale elevations cannot linger. Serialized by `restore_lock`; worker threads only.
    pub fn restore(&self, sources: &[LocalRasterSource], control: &ExportControl) -> Vec<String> {
        let mut errors = Vec::new();
        let _restore = loop {
            if let Err(e) = control.check() {
                return vec![e];
            }
            match self.restore_lock.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(std::sync::TryLockError::Poisoned(_)) => {
                    return vec!["Local source restoration lock poisoned.".into()];
                }
            }
        };
        if sources.len() > MAX_SOURCES {
            errors.push(
                "At most 16 local rasters may be restored; remaining sources were not decoded."
                    .into(),
            );
        }
        for s in sources.iter().take(MAX_SOURCES) {
            if let Err(e) = control
                .check()
                .and_then(|_| load_registered(s, control))
                .and_then(|r| self.insert(r))
            {
                errors.push(format!("{}: {e}", s.name));
                if control.check().is_err() {
                    break;
                }
                // A replaced or missing copy cannot continue supplying old elevations.
                if let Ok(mut rasters) = self.rasters.write()
                    && rasters.remove(&s.sha256).is_some()
                {
                    self.revision
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                }
            }
        }
        self.retain(sources);
        errors
    }
}
#[cfg(any(test, feature = "test-support"))]
pub struct TestSurfaceStoreRestore(HashMap<String, RasterSnapshot>);
#[cfg(any(test, feature = "test-support"))]
impl TestSurfaceStoreRestore {
    /// Caller holds the shared TEST_ROOT_GUARD through restoration.
    pub fn isolate() -> Self {
        Self(std::mem::take(
            &mut *SURFACE_RASTERS.rasters.write().unwrap(),
        ))
    }
}
#[cfg(any(test, feature = "test-support"))]
impl Drop for TestSurfaceStoreRestore {
    fn drop(&mut self) {
        *SURFACE_RASTERS.rasters.write().unwrap() = std::mem::take(&mut self.0);
    }
}

trait ReadSeek: Read + Seek {}
impl<T: Read + Seek> ReadSeek for T {}
struct CancelFile {
    file: Box<dyn ReadSeek>,
    control: ExportControl,
}
impl Read for CancelFile {
    fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
        self.control.check().map_err(std::io::Error::other)?;
        self.file.read(b)
    }
}
impl Seek for CancelFile {
    fn seek(&mut self, p: SeekFrom) -> std::io::Result<u64> {
        self.control.check().map_err(std::io::Error::other)?;
        self.file.seek(p)
    }
}
/// Lowercase hex SHA-256 of the file, read in cancellable chunks; rejects files over the cap.
fn hash_file(path: &Path, control: &ExportControl) -> Result<String, String> {
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if f.metadata().map_err(|e| e.to_string())?.len() > MAX_SOURCE_BYTES {
        return Err("Local GeoTIFF exceeds 128 MiB.".into());
    }
    let mut h = Sha256::new();
    let mut buf = [0; 65536];
    loop {
        control.check()?;
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(format!("{:x}", h.finalize()))
}
/// Strictly validates and decodes a GeoTIFF into a tile plus its content hash. Accepts only a
/// single-band, north-up, geographic EPSG:4326 PixelIsArea raster; elevation roles must be in
/// metres with a declared datum. Non-finite and declared NoData samples become NaN. Any
/// violation is an `Err` with a user-facing fix, never a panic.
fn decode(
    path: &Path,
    role: RasterRole,
    units: &str,
    datum: &str,
    control: &ExportControl,
) -> Result<(TerrainTile, String), String> {
    if !role.is_categorical() && units != "metres" {
        return Err("Unsupported vertical units; export a metre GeoTIFF before importing.".into());
    }
    if !role.is_categorical() && datum.trim().is_empty() {
        return Err("Declare the survey vertical datum (for example NAVD88 or EGM2008).".into());
    }
    let identity = hash_file(path, control)?;
    let input = CancelFile {
        file: Box::new(crate::offline_verification::open_source(path).map_err(|e| e.to_string())?),
        control: control.clone(),
    };
    // WorldCover ships as a palette image; rewrite it to grayscale so the class codes decode as
    // plain samples. If patching fails the original bytes are decoded unchanged.
    let input = if role.is_categorical() {
        let mut input = input;
        let mut bytes = Vec::new();
        let mut chunk = [0u8; 65536];
        loop {
            control.check()?;
            let n = input.read(&mut chunk).map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
        }
        let patched = crate::engine::landcover::LandCoverManager::patch_tiff_palette_to_grayscale(
            bytes.clone(),
        )
        .unwrap_or(bytes);
        CancelFile {
            file: Box::new(std::io::Cursor::new(patched)),
            control: control.clone(),
        }
    } else {
        input
    };
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = 128 * 1024 * 1024;
    limits.intermediate_buffer_size = 128 * 1024 * 1024;
    let mut d = Decoder::new(input)
        .map_err(|e| format!("Invalid GeoTIFF: {e}"))?
        .with_limits(limits);
    let (w, h) = d.dimensions().map_err(|e| e.to_string())?;
    if w == 0
        || h == 0
        || (w as usize)
            .checked_mul(h as usize)
            .is_none_or(|n| n > MAX_PIXELS)
    {
        return Err("Local raster must have 1..16000000 pixels.".into());
    }
    if !matches!(
        d.colortype().map_err(|e| e.to_string())?,
        tiff::ColorType::Gray(_)
    ) {
        return Err("Expected a single-channel elevation or categorical GeoTIFF.".into());
    }
    if d.get_tag_f64_vec(Tag::ModelTransformationTag).is_ok() {
        return Err(
            "Rotated/sheared transforms are unsupported; export a north-up WGS84 raster.".into(),
        );
    }
    let keys = d
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(|_| "Missing GeoTIFF CRS keys; export EPSG:4326 WGS84.")?;
    if keys.len() < 4 || keys[0] != 1 || keys.len() != 4 + keys[3] as usize * 4 {
        return Err("Invalid GeoTIFF key directory.".into());
    }
    // GeoKey ids: 1024 GTModelType (2 = geographic), 1025 GTRasterType (1 = PixelIsArea),
    // 2048 GeographicType (4326 = WGS84), 3072 ProjectedCRS, 4099 VerticalUnits (9001 = metre).
    // Only inline (tag location 0) single-value entries are consulted.
    let key = |id: u16| {
        keys[4..]
            .as_chunks::<4>()
            .0
            .iter()
            .find(|v| v[0] == id && v[1] == 0 && v[2] == 1)
            .map(|v| v[3])
    };
    if !role.is_categorical() && key(4099).is_some_and(|unit| unit != 9001) {
        return Err("GeoTIFF vertical units are not metres (EPSG unit 9001); convert the source before import.".into());
    }
    if key(1024) != Some(2) || key(2048) != Some(4326) || key(3072).is_some() {
        return Err(
            "Only geographic EPSG:4326 WGS84 is supported; reproject outside RidgeCast.".into(),
        );
    }
    if key(1025).unwrap_or(1) != 1 {
        return Err("PixelIsPoint registration is unsupported; export PixelIsArea.".into());
    }
    let scale = d
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(|_| "Missing north-up pixel scale")?;
    let tie = d
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(|_| "Missing raster tiepoint")?;
    if scale.len() < 2
        || tie.len() != 6
        || scale[..2].iter().any(|v| !v.is_finite() || *v <= 0.)
        || tie.iter().any(|v| !v.is_finite())
    {
        return Err("Invalid scale/tiepoint; require one north-up affine tiepoint.".into());
    }
    let west = tie[3] - tie[0] * scale[0];
    let north = tie[4] + tie[1] * scale[1];
    let bounds = RasterBounds {
        west,
        east: west + scale[0] * w as f64,
        north,
        south: north - scale[1] * h as f64,
    };
    if bounds.west < -180.
        || bounds.east > 180.
        || bounds.south < -90.
        || bounds.north > 90.
        || bounds.east <= bounds.west
        || bounds.north <= bounds.south
    {
        return Err("Raster extent lies outside WGS84 longitude/latitude bounds.".into());
    }
    let nodata = d
        .get_tag_ascii_string(Tag::GdalNodata)
        .ok()
        .and_then(|s| s.trim_matches(['\0', ' ', '\n', '\r']).parse::<f64>().ok());
    control.check()?;
    let image = d
        .read_image()
        .map_err(|e| format!("Cannot decode bounded local raster: {e}"))?;
    macro_rules! floats {
        ($v:expr) => {
            $v.into_iter().map(|v| v as f32).collect::<Vec<_>>()
        };
    }
    let mut data = match image {
        DecodingResult::U8(v) => floats!(v),
        DecodingResult::U16(v) => floats!(v),
        DecodingResult::U32(v) => floats!(v),
        DecodingResult::U64(v) => floats!(v),
        DecodingResult::I8(v) => floats!(v),
        DecodingResult::I16(v) => floats!(v),
        DecodingResult::I32(v) => floats!(v),
        DecodingResult::I64(v) => floats!(v),
        DecodingResult::F32(v) => v,
        DecodingResult::F64(v) => floats!(v),
        _ => return Err("Unsupported TIFF sample representation.".into()),
    };
    if data.len() != w as usize * h as usize {
        return Err("Decoded pixel count mismatch.".into());
    }
    for v in &mut data {
        control.check()?;
        if !v.is_finite() || nodata.is_some_and(|n| n as f32 == *v) {
            *v = f32::NAN;
        }
    }
    Ok((
        TerrainTile {
            bounds,
            width: w as usize,
            height: h as usize,
            storage: crate::engine::terrain::TerrainStorage::Dense(data),
        },
        identity,
    ))
}
/// Validates `path`, copies it into `cache/local-sources/<sha256>.tif`, and returns the decoded
/// raster. Errors if the source changes while being copied. Heavy I/O; worker threads only.
pub fn import(
    path: &Path,
    cache: &Path,
    role: RasterRole,
    units: &str,
    datum: &str,
    control: &ExportControl,
) -> Result<LocalRaster, String> {
    let (tile, sha256) = decode(path, role, units, datum, control)?;
    let cached = cache.join("local-sources").join(format!("{sha256}.tif"));
    control.publish(&cached, |staged| {
        let input = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut output = control.writer(std::fs::File::create(staged).map_err(|e| e.to_string())?);
        std::io::copy(&mut input.take(MAX_SOURCE_BYTES + 1), &mut output)
            .map_err(|e| e.to_string())?;
        Ok(())
    })?;
    if hash_file(&cached, control)? != sha256 {
        return Err("Source changed during import; retry after the file stops changing.".into());
    }
    Ok(LocalRaster {
        source: LocalRasterSource {
            sha256,
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into(),
            original_path: path.to_path_buf(),
            cached_path: cached,
            role,
            bounds: tile.bounds,
            width: tile.width,
            height: tile.height,
            vertical_units: units.into(),
            vertical_datum: datum.into(),
            vertical_offset_m: 0.,
            enabled: true,
        },
        tile: Arc::new(tile),
    })
}
/// Re-decodes a previously imported raster from its cached copy, failing if the file's hash or
/// grid no longer matches `source` (so a replaced file is never silently used).
pub fn load_registered(
    source: &LocalRasterSource,
    control: &ExportControl,
) -> Result<LocalRaster, String> {
    if !source.vertical_offset_m.is_finite() || source.vertical_offset_m.abs() > 1000. {
        return Err("Registered vertical offset must be finite within +/-1000 metres.".into());
    }
    let (tile, id) = decode(
        &source.cached_path,
        source.role,
        &source.vertical_units,
        &source.vertical_datum,
        control,
    )?;
    if id != source.sha256
        || tile.bounds != source.bounds
        || tile.width != source.width
        || tile.height != source.height
    {
        return Err(
            "Registered local source was replaced or corrupted; re-import it explicitly.".into(),
        );
    }
    Ok(LocalRaster {
        source: source.clone(),
        tile: Arc::new(tile),
    })
}
/// A DSM and bare-earth DTM on an identical grid, plus the derived obstruction-height raster
/// (DSM minus DTM, floored at 0) that propagation actually samples.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LocalSurfacePair {
    pub dsm: LocalRasterSource,
    pub dtm: LocalRasterSource,
    pub enabled: bool,
    #[serde(default)]
    pub derived: Option<LocalRasterSource>,
}
impl LocalSurfacePair {
    pub fn validate(dsm: &LocalRaster, dtm: &LocalRaster) -> Result<Self, String> {
        if dsm.source.role != RasterRole::SurfaceDsm || dtm.source.role != RasterRole::SurfaceDtm {
            return Err("Select a declared DSM and a declared bare-earth DTM.".into());
        }
        if dsm.source.bounds != dtm.source.bounds
            || dsm.source.width != dtm.source.width
            || dsm.source.height != dtm.source.height
            || dsm.source.vertical_units != dtm.source.vertical_units
            || dsm.source.vertical_datum != dtm.source.vertical_datum
            || dsm.source.vertical_offset_m != dtm.source.vertical_offset_m
        {
            return Err("DSM/DTM must have identical WGS84 grids, metre units and vertical datum; align/reproject them externally.".into());
        }
        Ok(Self {
            dsm: dsm.source.clone(),
            dtm: dtm.source.clone(),
            enabled: true,
            derived: None,
        })
    }
}
/// Process-wide store holding the derived obstruction rasters and DTMs of enabled surface pairs.
pub static SURFACE_RASTERS: std::sync::LazyLock<LocalRasterStore> =
    std::sync::LazyLock::new(LocalRasterStore::default);
/// Imports a DSM/DTM pair, writes the derived obstruction GeoTIFF under `cache/local-derived`,
/// and registers the derived raster and DTM in `SURFACE_RASTERS`. NoData in either input gives
/// NaN; a DTM above the DSM gives 0. Worker threads only.
pub fn import_surface_pair(
    dsm: &Path,
    dtm: &Path,
    cache: &Path,
    units: &str,
    datum: &str,
    control: &ExportControl,
) -> Result<LocalSurfacePair, String> {
    let dsm = import(dsm, cache, RasterRole::SurfaceDsm, units, datum, control)?;
    let dtm = import(dtm, cache, RasterRole::SurfaceDtm, units, datum, control)?;
    let mut pair = LocalSurfacePair::validate(&dsm, &dtm)?;
    let mut height = Vec::with_capacity(dsm.tile.dense_pixels().unwrap_or_default().len());
    for (a, b) in dsm
        .tile
        .dense_pixels()
        .unwrap_or_default()
        .iter()
        .zip(dtm.tile.dense_pixels().unwrap_or_default())
    {
        control.check()?;
        height.push(if a.is_finite() && b.is_finite() {
            (a - b).max(0.)
        } else {
            f32::NAN
        });
    }
    let key = format!(
        "{:x}",
        Sha256::digest(
            format!("obstruction-v1:{}:{}", dsm.source.sha256, dtm.source.sha256).as_bytes()
        )
    );
    let path = cache.join("local-derived").join(format!("{key}.tif"));
    control.publish(&path, |stage| {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let file = std::fs::File::create(stage).map_err(|e| e.to_string())?;
        let mut encoder = TiffEncoder::new(control.writer(file)).map_err(|e| e.to_string())?;
        let mut image = encoder
            .new_image::<Gray32Float>(dsm.source.width as u32, dsm.source.height as u32)
            .map_err(|e| e.to_string())?;
        let b = dsm.source.bounds;
        image
            .encoder()
            .write_tag(
                Tag::ModelPixelScaleTag,
                &[
                    (b.east - b.west) / dsm.source.width as f64,
                    (b.north - b.south) / dsm.source.height as f64,
                    0.,
                ][..],
            )
            .map_err(|e| e.to_string())?;
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0., 0., 0., b.west, b.north, 0.][..],
            )
            .map_err(|e| e.to_string())?;
        image
            .encoder()
            .write_tag(
                Tag::GeoKeyDirectoryTag,
                &[
                    1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                ][..],
            )
            .map_err(|e| e.to_string())?;
        image
            .encoder()
            .write_tag(Tag::GdalNodata, "nan")
            .map_err(|e| e.to_string())?;
        image.write_data(&height).map_err(|e| e.to_string())?;
        Ok(())
    })?;
    let mut derived = import(
        &path,
        cache,
        RasterRole::ObstructionHeight,
        "metres",
        datum,
        control,
    )?;
    derived.source.name = format!("{} minus {}", dsm.source.name, dtm.source.name);
    pair.derived = Some(derived.source.clone());
    SURFACE_RASTERS.insert(derived)?;
    SURFACE_RASTERS.insert(dtm)?;
    Ok(pair)
}
/// Reloads the enabled pairs' derived and DTM rasters into `SURFACE_RASTERS`, discarding the
/// rest. Returns user-facing errors; pairs saved without a derived manifest must be re-imported.
pub fn restore_surfaces(pairs: &[LocalSurfacePair], control: &ExportControl) -> Vec<String> {
    let mut sources = Vec::new();
    let mut errors = Vec::new();
    for pair in pairs.iter().filter(|p| p.enabled) {
        if let Some(h) = &pair.derived {
            sources.push(h.clone());
            sources.push(pair.dtm.clone());
        } else {
            errors.push(
                "Local surface lacks a derived obstruction manifest; re-import the aligned pair."
                    .into(),
            );
        }
    }
    let cold = crate::offline_verification::local_surfaces();
    errors.extend(
        cold.as_deref()
            .unwrap_or(&SURFACE_RASTERS)
            .restore(&sources, control),
    );
    errors
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(path: &Path, data: &[f32]) {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut f = std::fs::File::create(path).unwrap();
        let mut e = TiffEncoder::new(&mut f).unwrap();
        let mut im = e.new_image::<Gray32Float>(2, 2).unwrap();
        im.encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.][..])
            .unwrap();
        im.encoder()
            .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., -123., 48., 0.][..])
            .unwrap();
        im.encoder()
            .write_tag(
                Tag::GeoKeyDirectoryTag,
                &[
                    1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                ][..],
            )
            .unwrap();
        im.encoder().write_tag(Tag::GdalNodata, "-9999").unwrap();
        im.write_data(data).unwrap();
    }
    #[test]
    fn rejects_projected_rotated_and_declared_feet_geotiffs() {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let d = tempfile::tempdir().unwrap();
        let c = ExportControl::default();
        for (name, crs, units, rotated) in [
            ("projected", 32610, 9001, false),
            ("feet", 4326, 9002, false),
            ("rotated", 4326, 9001, true),
        ] {
            let p = d.path().join(format!("{name}.tif"));
            let file = std::fs::File::create(&p).unwrap();
            let mut e = TiffEncoder::new(file).unwrap();
            let mut im = e.new_image::<Gray32Float>(1, 1).unwrap();
            im.encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.][..])
                .unwrap();
            im.encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., 0., 1., 0.][..])
                .unwrap();
            im.encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 4, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, crs, 4099, 0, 1,
                        units,
                    ][..],
                )
                .unwrap();
            if rotated {
                im.encoder()
                    .write_tag(Tag::ModelTransformationTag, &[1f64; 16][..])
                    .unwrap();
            }
            im.write_data(&[5.]).unwrap();
            drop(e);
            assert!(
                import(
                    &p,
                    d.path(),
                    RasterRole::BareEarthDem,
                    "metres",
                    "NAVD88",
                    &c
                )
                .is_err(),
                "{name}"
            );
        }
        let bad = d.path().join("broken.tif");
        std::fs::write(&bad, b"not a TIFF").unwrap();
        assert!(
            import(
                &bad,
                d.path(),
                RasterRole::BareEarthDem,
                "metres",
                "NAVD88",
                &c
            )
            .is_err()
        );
    }
    #[test]
    fn aligned_survey_derivation_preserves_nodata_and_negative_height() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = TestSurfaceStoreRestore::isolate();
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("dsm.tif");
        let b = d.path().join("dtm.tif");
        fixture(&a, &[15., 5., -9999., 8.]);
        fixture(&b, &[10., 10., 3., 8.]);
        let c = ExportControl::default();
        let pair = import_surface_pair(&a, &b, d.path(), "metres", "NAVD88", &c).unwrap();
        let h = SURFACE_RASTERS.get(pair.derived.as_ref().unwrap()).unwrap();
        assert_eq!(h.nearest(47.95, -122.95), Some(5.));
        assert_eq!(h.nearest(47.95, -122.85), Some(0.));
        assert_eq!(h.nearest(47.85, -122.95), None);
        assert_eq!(h.nearest(47.85, -122.85), Some(0.));
        assert!(restore_surfaces(std::slice::from_ref(&pair), &c).is_empty());
        let mut mismatch = load_registered(&pair.dtm, &c).unwrap();
        mismatch.source.vertical_datum = "EGM2008".into();
        let dsm = load_registered(&pair.dsm, &c).unwrap();
        assert!(LocalSurfacePair::validate(&dsm, &mismatch).is_err());
    }
    #[test]
    fn dem_priority_nodata_offset_and_removal_keep_fallback_honest() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("first.tif");
        let b = d.path().join("second.tif");
        fixture(&a, &[10., 20., -9999., 40.]);
        fixture(&b, &[100., 100., 100., 100.]);
        let c = ExportControl::default();
        let first = import(
            &a,
            d.path(),
            RasterRole::BareEarthDem,
            "metres",
            "NAVD88",
            &c,
        )
        .unwrap();
        let second = import(
            &b,
            d.path(),
            RasterRole::BareEarthDem,
            "metres",
            "NAVD88",
            &c,
        )
        .unwrap();
        let mut config = crate::engine::terrain::TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_glo30: false,
            enable_legacy_skadi_fallback: false,
            local_dem_sources: vec![first.source.clone(), second.source.clone()],
            ..Default::default()
        };
        let terrain = crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(d.path().join("terrain")),
            config.clone(),
        );
        assert!(terrain.restore_local_sources(&c).is_empty());
        assert_eq!(terrain.get_elevation_cached_only(47.95, -122.95), 10.);
        assert_eq!(terrain.get_elevation_cached_only(47.85, -122.95), 100.);
        config.local_dem_sources[0].vertical_offset_m = 7.;
        terrain.update_config(config.clone());
        assert_eq!(terrain.get_elevation_cached_only(47.95, -122.95), 17.);
        config.local_dem_sources.remove(0);
        terrain.update_config(config);
        assert_eq!(terrain.get_elevation_cached_only(47.95, -122.95), 100.);
    }
    #[test]
    fn strict_fixture_coordinates_nodata_identity_reopen_cancel_units() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("dem.tif");
        fixture(&p, &[10., 20., -9999., 40.]);
        let c = ExportControl::default();
        let r = import(
            &p,
            d.path(),
            RasterRole::BareEarthDem,
            "metres",
            "NAVD88",
            &c,
        )
        .unwrap();
        assert_eq!(r.nearest(47.95, -122.95), Some(10.));
        assert_eq!(r.nearest(47.85, -122.95), None);
        assert!(load_registered(&r.source, &c).is_ok());
        assert!(import(&p, d.path(), RasterRole::BareEarthDem, "feet", "NAVD88", &c).is_err());
        fixture(&r.source.cached_path, &[11., 20., 30., 40.]);
        assert!(
            load_registered(&r.source, &c)
                .unwrap_err()
                .contains("replaced")
        );
        c.cancel();
        assert!(
            import(
                &p,
                d.path(),
                RasterRole::BareEarthDem,
                "metres",
                "NAVD88",
                &c
            )
            .is_err()
        );
    }
}
