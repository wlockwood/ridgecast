//! Numeric provider DSM/DTM and relative-height crops. All work runs on workers.
//!
//! The TIFF decoder seeks through the controlled HTTP range reader. Only chunks
//! containing requested sample centres are decoded; provider extents are never
//! substituted for missing TIFF georeferencing.
use super::{AssetKind, AssetSpec, ReadContext, RemoteAsset, crs::Transform, io};
use crate::engine::{
    lidar::{SurfaceError, SurfaceErrorCode, SurfaceResult, cache, geometry::RequestGeometry},
    local_raster::{LocalRaster, LocalRasterSource, RasterRole},
    terrain::{RasterBounds, TerrainTile},
};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    io::{Cursor, Read, Seek, SeekFrom},
    sync::Arc,
};
use tiff::{
    ColorType,
    decoder::{Decoder, DecodingResult, Limits},
    tags::Tag,
};

mod lerc;
mod planning;
pub(crate) use planning::{
    FrozenRasterPlan, build_planned, plan_assets, prefetch_selected_progress,
};

const MAX_CELLS: usize = 4_000_000;
const CHUNK_BYTES: usize = 32 * 1024 * 1024;
const CHUNK_CACHE_BYTES: usize = 48 * 1024 * 1024;
const MAX_EXPORT_BYTES: usize = 32 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 64 * 1024 * 1024;
const MAX_ARCHIVE_MEMBERS: usize = 4096;

trait RasterRead: Read + Seek {}
impl<T: Read + Seek> RasterRead for T {}
#[derive(Clone, Copy)]
enum ArchiveRole {
    Surface,
    Ground,
    RelativeHeight,
}

fn stream_error(error: std::io::Error, detail: &str) -> SurfaceError {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SurfaceError>())
        .cloned()
        .unwrap_or_else(|| invalid(format!("{detail}: {error}")))
}
fn archive_tiff(bytes: Vec<u8>, role: ArchiveRole, ctx: &ReadContext) -> SurfaceResult<Vec<u8>> {
    // Check the ordinary EOCD before the ZIP parser allocates its directory.
    // ZIP64 packages are outside this small-request archive budget.
    let suffix = bytes.len().saturating_sub(65_557);
    let (offset, eocd) = bytes[suffix..]
        .windows(22)
        .enumerate()
        .rev()
        .find(|(offset, w)| {
            w.starts_with(b"PK\x05\x06")
                && suffix + *offset + 22 + usize::from(u16::from_le_bytes([w[20], w[21]]))
                    == bytes.len()
        })
        .map(|(offset, w)| (suffix + offset, w))
        .ok_or_else(|| invalid("numeric ZIP has no bounded central directory"))?;
    let count = usize::from(u16::from_le_bytes([eocd[10], eocd[11]]));
    let directory_bytes = u32::from_le_bytes([eocd[12], eocd[13], eocd[14], eocd[15]]);
    if count == 0
        || count > MAX_ARCHIVE_MEMBERS
        || directory_bytes > 8 * 1024 * 1024
        || eocd[4..8] != [0, 0, 0, 0]
        || eocd[8..10] != eocd[10..12]
        || (offset >= 20 && &bytes[offset - 20..offset - 16] == b"PK\x06\x07")
    {
        return Err(oversized(
            "numeric ZIP central directory exceeds the bounded package limit",
        ));
    }
    ctx.check()?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))
        .map_err(|_| invalid("invalid numeric TIFF ZIP package"))?;
    if archive.len() != count {
        return Err(invalid("numeric ZIP directory entry count is inconsistent"));
    }
    let mut matching = Vec::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        ctx.check()?;
        let member = archive
            .by_index(index)
            .map_err(|_| invalid("could not inspect numeric ZIP entry"))?;
        total = total
            .checked_add(member.size())
            .ok_or_else(|| oversized("numeric ZIP uncompressed size overflow"))?;
        if total > 256 * 1024 * 1024 {
            return Err(oversized(
                "numeric ZIP exceeds its total expanded byte limit",
            ));
        }
        if !member.is_file() {
            continue;
        }
        let filename = member
            .name()
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase();
        if !(filename.ends_with(".tif") || filename.ends_with(".tiff")) {
            continue;
        }
        let product_path = member.name().to_ascii_lowercase();
        let tokens: Vec<_> = product_path
            .split(['_', '-', '.', ' ', '/', '\\'])
            .collect();
        let surface = tokens.contains(&"dsm");
        let ground = tokens.contains(&"dtm") || tokens.contains(&"dem");
        let relative =
            tokens.contains(&"chm") || tokens.contains(&"ndsm") || tokens.contains(&"height");
        let matches = match role {
            ArchiveRole::Surface => surface && !ground && !relative,
            ArchiveRole::Ground => ground && !surface && !relative,
            ArchiveRole::RelativeHeight => relative && !ground,
        };
        if matches {
            if member.size() > MAX_ARCHIVE_BYTES as u64 {
                return Err(oversized(
                    "selected numeric TIFF ZIP member exceeds its byte limit",
                ));
            }
            matching.push(index);
        }
    }
    if matching.len() != 1 {
        return Err(invalid(
            "numeric ZIP requires exactly one explicitly named DSM, DTM/DEM or relative-height TIFF for this product; ambiguous or unlabeled packages are unsupported",
        ));
    }
    let mut member = archive
        .by_index(matching[0])
        .map_err(|_| invalid("could not open selected numeric ZIP TIFF"))?;
    let mut selected = Vec::new();
    selected
        .try_reserve_exact(member.size() as usize)
        .map_err(|_| oversized("could not allocate numeric ZIP TIFF"))?;
    let mut chunk = [0u8; 64 * 1024];
    loop {
        ctx.check()?;
        let count = member
            .read(&mut chunk)
            .map_err(|_| invalid("could not decode selected numeric ZIP TIFF"))?;
        if count == 0 {
            break;
        }
        if selected.len().saturating_add(count) > MAX_ARCHIVE_BYTES {
            return Err(oversized(
                "expanded numeric ZIP TIFF exceeds its byte limit",
            ));
        }
        selected.extend_from_slice(&chunk[..count]);
    }
    ctx.check()?;
    Ok(selected)
}

pub(crate) struct SuppliedCrop {
    pub height: LocalRaster,
    pub ground: Option<LocalRaster>,
    pub identity: String,
    /// Held continuously from publication through immutable overlay lifetime.
    pub leases: Vec<Arc<crate::engine::disk_cache::CacheLease>>,
}

fn invalid(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, detail)
}
fn oversized(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}
fn tiff_error(error: tiff::TiffError) -> SurfaceError {
    if let tiff::TiffError::IoError(io) = &error
        && let Some(surface) = io
            .get_ref()
            .and_then(|inner| inner.downcast_ref::<SurfaceError>())
    {
        return surface.clone();
    }
    if matches!(error, tiff::TiffError::LimitsExceeded) {
        return oversized("provider TIFF exceeds the bounded decoder allocation limits");
    }
    invalid(format!("provider numeric GeoTIFF: {error}"))
}

#[derive(Clone, Debug, serde::Serialize)]
struct Grid {
    bounds: RasterBounds,
    width: usize,
    height: usize,
}
impl Grid {
    fn for_crop(
        area: &RequestGeometry,
        crop: (f64, f64, f64, f64),
        resolution: f64,
    ) -> SurfaceResult<Self> {
        let (x0, x1, y0, y1) = crop;
        let mut bounds = RasterBounds {
            west: 180.,
            east: -180.,
            south: 90.,
            north: -90.,
        };
        // Densify curved local-frame edges before deriving geographic bounds.
        for n in 0..=32 {
            let t = n as f64 / 32.;
            for (x, y) in [
                (x0 + (x1 - x0) * t, y0),
                (x0 + (x1 - x0) * t, y1),
                (x0, y0 + (y1 - y0) * t),
                (x1, y0 + (y1 - y0) * t),
            ] {
                let (lat, lon) = area.frame.inverse(x, y);
                bounds.west = bounds.west.min(lon);
                bounds.east = bounds.east.max(lon);
                bounds.south = bounds.south.min(lat);
                bounds.north = bounds.north.max(lat);
            }
        }
        if bounds.west >= bounds.east || bounds.south >= bounds.north {
            return Err(invalid(
                "numeric surface crop has a degenerate geographic envelope",
            ));
        }
        if bounds.east - bounds.west > 180. || bounds.south <= -89.9 || bounds.north >= 89.9 {
            return Err(invalid(
                "numeric surface crops crossing the dateline or poles are unsupported",
            ));
        }
        let midlat = (bounds.south + bounds.north) * 0.5;
        let width = ((bounds.east - bounds.west) * 111_195.08 * midlat.to_radians().cos()
            / resolution)
            .ceil()
            .max(1.);
        let height = ((bounds.north - bounds.south) * 111_195.08 / resolution)
            .ceil()
            .max(1.);
        if !width.is_finite() || !height.is_finite() || width * height > MAX_CELLS as f64 {
            return Err(oversized(
                "numeric surface crop exceeds the four-million-cell limit",
            ));
        }
        Ok(Self {
            bounds,
            width: width as usize,
            height: height as usize,
        })
    }
    fn centre(&self, index: usize) -> (f64, f64) {
        let lon = self.bounds.west
            + (index % self.width) as f64 * (self.bounds.east - self.bounds.west)
                / self.width as f64
            + 0.5 * (self.bounds.east - self.bounds.west) / self.width as f64;
        let lat = self.bounds.north
            - (index / self.width) as f64 * (self.bounds.north - self.bounds.south)
                / self.height as f64
            - 0.5 * (self.bounds.north - self.bounds.south) / self.height as f64;
        (lon, lat)
    }
}

/// Provider pixel-to-CRS affine, including the PixelIsPoint half-cell adjustment.
#[derive(Clone, Debug, serde::Serialize)]
struct GeoReference {
    epsg: u32,
    affine: [f64; 6],
    width: u32,
    height: u32,
    vertical_scale: f64,
    datum: Option<String>,
}
impl GeoReference {
    fn read<R: Read + Seek>(decoder: &mut Decoder<R>, spec: &AssetSpec) -> SurfaceResult<Self> {
        let (width, height) = decoder.dimensions().map_err(tiff_error)?;
        if width == 0 || height == 0 {
            return Err(invalid("empty provider raster"));
        }
        if !matches!(decoder.colortype().map_err(tiff_error)?, ColorType::Gray(_)) {
            return Err(invalid(
                "provider raster must be single-band numeric elevation, not display imagery",
            ));
        }
        if decoder.get_tag_u32(Tag::Orientation).unwrap_or(1) != 1 {
            return Err(invalid("provider raster has unsupported TIFF orientation"));
        }
        let keys = if decoder
            .find_tag(Tag::GeoKeyDirectoryTag)
            .map_err(tiff_error)?
            .is_some()
        {
            decoder
                .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
                .map_err(tiff_error)?
        } else {
            Vec::new()
        };
        if !keys.is_empty()
            && (keys.len() < 4 || keys[0] != 1 || keys.len() != 4 + usize::from(keys[3]) * 4)
        {
            return Err(invalid("provider TIFF has an invalid GeoKey directory"));
        }
        let key = |id| -> Option<u16> {
            keys.get(4..)?
                .as_chunks::<4>()
                .0
                .iter()
                .find(|k| k[0] == id && k[1] == 0 && k[2] == 1)
                .map(|k| k[3])
        };
        let tagged_epsg = match key(1024) {
            Some(1) => key(3072),
            Some(2) => key(2048),
            Some(3) => return Err(invalid("geocentric provider rasters are unsupported")),
            _ => key(3072).or_else(|| key(2048)),
        }
        .filter(|&v| v != 32767)
        .map(u32::from);
        if let (Some(a), Some(b)) = (tagged_epsg, spec.epsg)
            && a != b
        {
            return Err(invalid(
                "provider TIFF CRS differs from acquisition metadata",
            ));
        }
        let epsg = tagged_epsg
            .or(spec.epsg)
            .ok_or_else(|| invalid("provider TIFF has no known EPSG coordinate system"))?;
        if key(1025).is_some_and(|v| v != 1 && v != 2) {
            return Err(invalid("unsupported provider TIFF pixel registration"));
        }
        let mut affine = if decoder
            .find_tag(Tag::ModelTransformationTag)
            .map_err(tiff_error)?
            .is_some()
        {
            let m = decoder
                .get_tag_f64_vec(Tag::ModelTransformationTag)
                .map_err(tiff_error)?;
            if m.len() != 16
                || [m[2], m[6], m[12], m[13], m[14]].iter().any(|v| *v != 0.)
                || m[15] != 1.
            {
                return Err(invalid("unsupported provider TIFF affine transformation"));
            }
            [m[3], m[0], m[1], m[7], m[4], m[5]]
        } else {
            let scale = decoder
                .get_tag_f64_vec(Tag::ModelPixelScaleTag)
                .map_err(tiff_error)?;
            let tie = decoder
                .get_tag_f64_vec(Tag::ModelTiepointTag)
                .map_err(tiff_error)?;
            if scale.len() < 2
                || tie.len() < 6
                || !tie.len().is_multiple_of(6)
                || scale[0] <= 0.
                || scale[1] <= 0.
            {
                return Err(invalid(
                    "provider TIFF lacks a valid pixel scale and tiepoint",
                ));
            }
            [
                tie[3] - tie[0] * scale[0],
                scale[0],
                0.,
                tie[4] + tie[1] * scale[1],
                0.,
                -scale[1],
            ]
        };
        if key(1025) == Some(2) {
            affine[0] -= 0.5 * (affine[1] + affine[2]);
            affine[3] -= 0.5 * (affine[4] + affine[5]);
        }
        let determinant = affine[1] * affine[5] - affine[2] * affine[4];
        if affine.iter().any(|v| !v.is_finite())
            || !determinant.is_finite()
            || determinant.abs() < f64::MIN_POSITIVE
        {
            return Err(invalid(
                "provider TIFF has a singular or non-finite coordinate grid",
            ));
        }
        let tagged_scale = key(4099)
            .map(|units| match units {
                9001 => Ok(1.),
                9002 => Ok(0.3048),
                9003 => Ok(1200. / 3937.),
                _ => Err(invalid("unsupported TIFF vertical units")),
            })
            .transpose()?;
        if let (Some(a), Some(b)) = (tagged_scale, spec.vertical_scale_m)
            && (a - b).abs() > 1e-9
        {
            return Err(invalid(
                "TIFF vertical units conflict with acquisition metadata",
            ));
        }
        let vertical_scale = tagged_scale
            .or(spec.vertical_scale_m)
            .filter(|v| v.is_finite() && *v > 0.)
            .ok_or_else(|| invalid("provider elevation vertical units are unknown"))?;
        let datum = key(4096)
            .filter(|&v| v != 32767)
            .map(|v| format!("EPSG:{v}"))
            .or_else(|| spec.vertical_datum.clone());
        Ok(Self {
            epsg,
            affine,
            width,
            height,
            vertical_scale,
            datum,
        })
    }
    fn compatible(&self, other: &Self) -> SurfaceResult<()> {
        if self.epsg != other.epsg
            || self.width != other.width
            || self.height != other.height
            || self
                .affine
                .iter()
                .zip(other.affine)
                .any(|(a, b)| (a - b).abs() > 1e-9 * a.abs().max(b.abs()).max(1.))
        {
            return Err(invalid(
                "DSM and DTM must have the same CRS, dimensions, registration and grid",
            ));
        }
        if (self.vertical_scale - other.vertical_scale).abs() > 1e-9
            || self.datum.is_none()
            || self.datum != other.datum
        {
            return Err(invalid(
                "DSM and DTM lack compatible vertical units and a common acquisition datum",
            ));
        }
        Ok(())
    }
    fn compatible_aligned(&self, other: &Self) -> SurfaceResult<()> {
        if self.epsg != other.epsg
            || self.vertical_scale != other.vertical_scale
            || self.datum.is_none()
            || self.datum != other.datum
            || self.affine[2] != 0.
            || self.affine[4] != 0.
            || other.affine[2] != 0.
            || other.affine[4] != 0.
            || self.affine[1] == 0.
            || self.affine[5] == 0.
            || (self.affine[1] - other.affine[1]).abs() > 1e-9
            || (self.affine[5] - other.affine[5]).abs() > 1e-9
        {
            return Err(invalid(
                "paired rasters lack matching CRS, pixel spacing or vertical reference",
            ));
        }
        for offset in [
            (self.affine[0] - other.affine[0]) / self.affine[1],
            (self.affine[3] - other.affine[3]) / self.affine[5],
        ] {
            if !offset.is_finite() || (offset - offset.round()).abs() > 1e-6 {
                return Err(invalid("paired raster pixel grids are not aligned"));
            }
        }
        Ok(())
    }
    fn pixel(&self, x: f64, y: f64) -> Option<(u32, u32)> {
        let a = self.affine;
        let (dx, dy) = (x - a[0], y - a[3]);
        let det = a[1] * a[5] - a[2] * a[4];
        let col = (dx * a[5] - dy * a[2]) / det;
        let row = (dy * a[1] - dx * a[4]) / det;
        (col.is_finite()
            && row.is_finite()
            && col >= 0.
            && row >= 0.
            && col < self.width as f64
            && row < self.height as f64)
            .then_some((col.floor() as u32, row.floor() as u32))
    }
}

struct Chunk {
    id: u32,
    width: u32,
    pixels: Vec<f32>,
}
struct NumericTiff<R: Read + Seek> {
    decoder: Decoder<R>,
    lerc: Option<lerc::LercChunks>,
    geo: GeoReference,
    transform: Transform,
    nodata: Option<f64>,
    chunk_width: u32,
    chunk_height: u32,
    chunks: VecDeque<Chunk>,
    cached_bytes: usize,
}
impl<R: Read + Seek> NumericTiff<R> {
    fn open(reader: R, spec: &AssetSpec) -> SurfaceResult<Self> {
        let mut limits = Limits::default();
        limits.decoding_buffer_size = CHUNK_BYTES;
        limits.intermediate_buffer_size = CHUNK_BYTES;
        limits.ifd_value_size = 8 * 1024 * 1024;
        let mut decoder = Decoder::new(reader)
            .map_err(tiff_error)?
            .with_limits(limits);
        let geo = GeoReference::read(&mut decoder, spec)?;
        let transform = Transform::new(geo.epsg)?;
        let nodata = decoder
            .find_tag(Tag::GdalNodata)
            .map_err(tiff_error)?
            .map(|_| {
                decoder
                    .get_tag_ascii_string(Tag::GdalNodata)
                    .map_err(tiff_error)?
                    .trim_matches('\0')
                    .trim()
                    .parse::<f64>()
                    .map_err(|_| invalid("provider TIFF has invalid NoData metadata"))
            })
            .transpose()?;
        let (chunk_width, chunk_height) = decoder.chunk_dimensions();
        if chunk_width == 0
            || chunk_height == 0
            || u64::from(chunk_width.min(geo.width)) * u64::from(chunk_height.min(geo.height)) * 8
                > CHUNK_BYTES as u64
        {
            return Err(oversized(
                "provider TIFF chunk exceeds the bounded decoder workspace; a tiled raster is required",
            ));
        }
        let lerc = lerc::LercChunks::inspect(&mut decoder)?;
        Ok(Self {
            decoder,
            lerc,
            geo,
            transform,
            nodata,
            chunk_width,
            chunk_height,
            chunks: VecDeque::new(),
            cached_bytes: 0,
        })
    }
    #[cfg(test)]
    fn sample(&mut self, lon: f64, lat: f64, ctx: &ReadContext) -> SurfaceResult<Option<f32>> {
        let (x, y) = self.transform.to_source(lon, lat)?;
        let Some((col, row)) = self.geo.pixel(x, y) else {
            return Ok(None);
        };
        self.sample_pixel(col, row, ctx)
    }
    fn sample_pixel(
        &mut self,
        col: u32,
        row: u32,
        ctx: &ReadContext,
    ) -> SurfaceResult<Option<f32>> {
        let across = self.geo.width.div_ceil(self.chunk_width);
        let id = (row / self.chunk_height)
            .checked_mul(across)
            .and_then(|n| n.checked_add(col / self.chunk_width))
            .ok_or_else(|| oversized("TIFF chunk index exceeds its supported range"))?;
        let position = if let Some(position) = self.chunks.iter().position(|c| c.id == id) {
            position
        } else {
            ctx.check()?;
            let (width, height) = self.decoder.chunk_data_dimensions(id);
            let pixels = if let Some(lerc) = &self.lerc {
                lerc.read_chunk(
                    &mut self.decoder,
                    id,
                    (width, height),
                    self.nodata,
                    self.geo.vertical_scale,
                    ctx,
                )?
            } else {
                let decoded = self.decoder.read_chunk(id).map_err(tiff_error)?;
                numeric_pixels(decoded, self.nodata, self.geo.vertical_scale, Some(ctx))?
            };
            if pixels.len() != width as usize * height as usize {
                return Err(invalid(
                    "provider TIFF chunk has an inconsistent sample count",
                ));
            }
            let bytes = pixels.len() * 4;
            while self.cached_bytes + bytes > CHUNK_CACHE_BYTES {
                let Some(old) = self.chunks.pop_front() else {
                    return Err(oversized("provider TIFF chunk cache exceeds its limit"));
                };
                self.cached_bytes -= old.pixels.len() * 4;
            }
            self.cached_bytes += bytes;
            self.chunks.push_back(Chunk { id, width, pixels });
            self.chunks.len() - 1
        };
        let chunk = &self.chunks[position];
        let offset = (row % self.chunk_height) as usize * chunk.width as usize
            + (col % self.chunk_width) as usize;
        Ok(chunk.pixels.get(offset).copied().filter(|v| v.is_finite()))
    }
}

fn numeric_pixels(
    decoded: DecodingResult,
    nodata: Option<f64>,
    scale: f64,
    ctx: Option<&ReadContext>,
) -> SurfaceResult<Vec<f32>> {
    macro_rules! convert {
        ($v:expr, $f32_samples:expr) => {{
            $v.into_iter()
                .enumerate()
                .map(|(index, v)| {
                    if index % 4096 == 0
                        && let Some(ctx) = ctx
                    {
                        ctx.check()?;
                    }
                    let value = v as f64;
                    let metres = value * scale;
                    Ok(
                        if value.is_finite()
                            && nodata != Some(value)
                            && !($f32_samples && nodata.is_some_and(|n| n as f32 == value as f32))
                            && metres.is_finite()
                            && metres.abs() <= f32::MAX as f64
                        {
                            metres as f32
                        } else {
                            f32::NAN
                        },
                    )
                })
                .collect::<SurfaceResult<Vec<_>>>()?
        }};
    }
    Ok(match decoded {
        DecodingResult::F32(v) => convert!(v, true),
        DecodingResult::F64(v) => convert!(v, false),
        DecodingResult::U8(v) => convert!(v, false),
        DecodingResult::U16(v) => convert!(v, false),
        DecodingResult::U32(v) => convert!(v, false),
        DecodingResult::U64(v) => convert!(v, false),
        DecodingResult::I8(v) => convert!(v, false),
        DecodingResult::I16(v) => convert!(v, false),
        DecodingResult::I32(v) => convert!(v, false),
        DecodingResult::I64(v) => convert!(v, false),
        _ => return Err(invalid("unsupported provider TIFF numeric sample type")),
    })
}

fn sample_crop<A: Read + Seek, B: Read + Seek>(
    surface: &mut NumericTiff<A>,
    mut ground: Option<&mut NumericTiff<B>>,
    grid: &Grid,
    area: &RequestGeometry,
    ctx: &ReadContext,
) -> SurfaceResult<(Vec<f32>, Option<Vec<f32>>)> {
    let count = grid.width * grid.height;
    let mut heights = vec![f32::NAN; count];
    let mut ground_pixels = ground.as_ref().map(|_| vec![f32::NAN; count]);
    for (index, height) in heights.iter_mut().enumerate() {
        if index % 4096 == 0 {
            ctx.check()?;
        }
        let (lon, lat) = grid.centre(index);
        let local = area.frame.forward(lat, lon);
        if !area
            .rings
            .iter()
            .any(|ring| crate::engine::lidar::geometry::point_in_ring(ring, local))
        {
            continue;
        }
        let (x, y) = surface.transform.to_source(lon, lat)?;
        let Some((col, row)) = surface.geo.pixel(x, y) else {
            continue;
        };
        let s = surface.sample_pixel(col, row, ctx)?;
        if let Some(g) = &mut ground {
            // Pair validation establishes the same CRS; grid origins can differ.
            let terrain = if let Some((ground_col, ground_row)) = g.geo.pixel(x, y) {
                g.sample_pixel(ground_col, ground_row, ctx)?
            } else {
                None
            };
            if let (Some(terrain), Some(pixels)) = (terrain, ground_pixels.as_mut()) {
                pixels[index] = terrain;
            }
            if let (Some(s), Some(g)) = (s, terrain) {
                let difference = (f64::from(s) - f64::from(g)).max(0.);
                if difference <= f64::from(f32::MAX) {
                    *height = difference as f32;
                }
            }
        } else if let Some(s) = s {
            *height = s.max(0.);
        }
    }
    ctx.check()?;
    Ok((heights, ground_pixels))
}

fn paired_ground(asset: &RemoteAsset) -> SurfaceResult<&AssetSpec> {
    if asset.acquisition_id.trim().is_empty() {
        return Err(invalid("DSM/DTM pair has no frozen acquisition identity"));
    }
    asset
        .ground
        .as_ref()
        .ok_or_else(|| invalid("provider DSM has no acquisition-matched ground raster"))
}

fn finish_crop(
    grid: &Grid,
    height: Vec<f32>,
    ground: Option<Vec<f32>>,
    identity: &str,
    datum: &str,
    ctx: &ReadContext,
) -> SurfaceResult<SuppliedCrop> {
    let mut leases = Vec::with_capacity(2);
    let h = publish_raster(
        grid,
        height,
        RasterRole::ObstructionHeight,
        datum,
        ctx,
        &mut leases,
    )?;
    let g = ground
        .map(|pixels| {
            publish_raster(
                grid,
                pixels,
                RasterRole::SurfaceDtm,
                datum,
                ctx,
                &mut leases,
            )
        })
        .transpose()?;
    let identity = format!(
        "{identity}:{}:{}",
        h.source.sha256,
        g.as_ref()
            .map(|g| g.source.sha256.as_str())
            .unwrap_or("relative")
    );
    Ok(SuppliedCrop {
        height: h,
        ground: g,
        identity,
        leases,
    })
}

fn encode_tiff(grid: &Grid, pixels: &[f32]) -> SurfaceResult<Vec<u8>> {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut encoder = TiffEncoder::new(&mut buffer).map_err(tiff_error)?;
        let mut image = encoder
            .new_image::<Gray32Float>(grid.width as u32, grid.height as u32)
            .map_err(tiff_error)?;
        image
            .encoder()
            .write_tag(
                Tag::ModelPixelScaleTag,
                &[
                    (grid.bounds.east - grid.bounds.west) / grid.width as f64,
                    (grid.bounds.north - grid.bounds.south) / grid.height as f64,
                    0.,
                ][..],
            )
            .map_err(tiff_error)?;
        image
            .encoder()
            .write_tag(
                Tag::ModelTiepointTag,
                &[0., 0., 0., grid.bounds.west, grid.bounds.north, 0.][..],
            )
            .map_err(tiff_error)?;
        image
            .encoder()
            .write_tag(
                Tag::GeoKeyDirectoryTag,
                &[
                    1u16, 1, 0, 4, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 4099, 0, 1, 9001,
                ][..],
            )
            .map_err(tiff_error)?;
        image
            .encoder()
            .write_tag(Tag::GdalNodata, "nan")
            .map_err(tiff_error)?;
        image.write_data(pixels).map_err(tiff_error)?;
    }
    Ok(buffer.into_inner())
}
fn publish_raster(
    grid: &Grid,
    pixels: Vec<f32>,
    role: RasterRole,
    datum: &str,
    ctx: &ReadContext,
    leases: &mut Vec<Arc<crate::engine::disk_cache::CacheLease>>,
) -> SurfaceResult<LocalRaster> {
    ctx.check()?;
    let encoded = encode_tiff(grid, &pixels)?;
    ctx.check()?;
    let sha256 = format!("{:x}", Sha256::digest(&encoded));
    let directory = cache::Store::Surfaces
        .path()
        .ok_or_else(|| invalid("LiDAR surface cache is not configured"))?
        .join("numeric");
    let path = directory.join(format!("{sha256}.tif"));
    crate::engine::disk_cache::admit_category_storage(
        crate::engine::disk_cache::CacheCategory::LidarSurfaces,
        encoded.len() as u64,
    )
    .map_err(|e| oversized(e.to_string()))?;
    // Acquire before the publication boundary. Earlier crop/height leases
    // remain held while later products undergo admission and publication.
    leases.push(Arc::new(crate::engine::disk_cache::CacheLease::acquire(
        path.clone(),
    )));
    cache::write_bytes_atomically(&path, &encoded)
        .map_err(|e| invalid(format!("could not cache numeric surface: {e}")))?;
    crate::engine::disk_cache::touch(&path);
    crate::engine::disk_cache::note_bytes_written(encoded.len());
    ctx.check()?;
    Ok(LocalRaster {
        source: LocalRasterSource {
            sha256,
            name: "Provider numeric LiDAR crop".into(),
            original_path: path.clone(),
            cached_path: path,
            role,
            bounds: grid.bounds,
            width: grid.width,
            height: grid.height,
            vertical_units: "metres".into(),
            vertical_datum: datum.into(),
            vertical_offset_m: 0.,
            enabled: true,
        },
        tile: Arc::new(TerrainTile::from_dense(
            grid.bounds,
            grid.width,
            grid.height,
            pixels,
        )),
    })
}

// Esri numeric export contract:
// https://developers.arcgis.com/rest/services-reference/enterprise/export-image/
fn service_url(spec: &AssetSpec, operation: Option<&str>) -> SurfaceResult<reqwest::Url> {
    let mut url = reqwest::Url::parse(&spec.url).map_err(|_| invalid("invalid ImageServer URL"))?;
    if let Some(operation) = operation {
        let path = format!("{}/{operation}", url.path().trim_end_matches('/'));
        url.set_path(&path);
    }
    Ok(url)
}
fn export_url(spec: &AssetSpec, grid: &Grid) -> SurfaceResult<String> {
    let mut url = service_url(spec, Some("exportImage"))?;
    // Preserve an acquisition-locking mosaicRule supplied by discovery, while
    // replacing presentation/size parameters with the numeric export contract.
    let retained: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| {
            !matches!(
                key.as_ref(),
                "f" | "bbox"
                    | "bboxSR"
                    | "imageSR"
                    | "size"
                    | "format"
                    | "pixelType"
                    | "adjustAspectRatio"
                    | "renderingRule"
                    | "interpolation"
            )
        })
        .map(|(k, v)| (k.into_owned(), v.into_owned()))
        .collect();
    url.set_query(None);
    let bbox = format!(
        "{},{},{},{}",
        grid.bounds.west, grid.bounds.south, grid.bounds.east, grid.bounds.north
    );
    let size = format!("{},{}", grid.width, grid.height);
    url.query_pairs_mut().extend_pairs(retained).extend_pairs([
        ("f", "image"),
        ("bbox", bbox.as_str()),
        ("bboxSR", "4326"),
        ("imageSR", "4326"),
        ("size", size.as_str()),
        ("format", "tiff"),
        ("pixelType", "F32"),
        ("adjustAspectRatio", "false"),
        ("interpolation", "RSP_NearestNeighbor"),
        ("renderingRule", r#"{"rasterFunction":"None"}"#),
    ]);
    Ok(url.to_string())
}
fn inspect_service(metadata: &Value, spec: &AssetSpec) -> SurfaceResult<AssetSpec> {
    if metadata.get("error").is_some() {
        return Err(invalid("provider ImageServer returned an error"));
    }
    if metadata.get("bandCount").and_then(Value::as_u64) != Some(1)
        || !matches!(
            metadata.get("pixelType").and_then(Value::as_str),
            Some("F32" | "F64" | "S16" | "S32" | "U16" | "U32")
        )
    {
        return Err(invalid(
            "ImageServer is not a single-band numeric elevation service",
        ));
    }
    if let Some(kind) = metadata.get("serviceDataType").and_then(Value::as_str)
        && !kind.to_ascii_lowercase().contains("elevation")
    {
        return Err(invalid(
            "ImageServer advertises display data rather than elevation",
        ));
    }
    let mut result = spec.clone();
    let units = metadata
        .pointer("/heightModelInfo/heightUnit")
        .or_else(|| metadata.get("verticalUnits"))
        .and_then(Value::as_str);
    let scale = units
        .map(|unit| match unit.to_ascii_lowercase().as_str() {
            "meter" | "meters" | "metre" | "metres" | "esrimeters" => Ok(1.),
            "foot" | "feet" | "esrifeet" => Ok(0.3048),
            "us-survey-foot" | "us_survey_foot" => Ok(1200. / 3937.),
            _ => Err(invalid("ImageServer has unsupported vertical units")),
        })
        .transpose()?;
    if let (Some(a), Some(b)) = (scale, result.vertical_scale_m)
        && (a - b).abs() > 1e-9
    {
        return Err(invalid(
            "ImageServer vertical units conflict with acquisition metadata",
        ));
    }
    result.vertical_scale_m = scale.or(result.vertical_scale_m);
    if result.vertical_scale_m.is_none() {
        return Err(invalid("ImageServer elevation units are unknown"));
    }
    let datum = metadata
        .pointer("/spatialReference/vcsWkid")
        .and_then(Value::as_u64)
        .map(|v| format!("EPSG:{v}"));
    result.vertical_datum = datum.or(result.vertical_datum);
    // Exports explicitly request WGS84 regardless of the service's native CRS.
    result.epsg = Some(4326);
    Ok(result)
}
fn check_service_extent(metadata: &Value, grid: &Grid) -> SurfaceResult<()> {
    let extent = metadata
        .get("extent")
        .ok_or_else(|| invalid("ImageServer lacks a declared source extent"))?;
    let epsg = extent
        .pointer("/spatialReference/latestWkid")
        .or_else(|| extent.pointer("/spatialReference/wkid"))
        .or_else(|| metadata.pointer("/spatialReference/latestWkid"))
        .or_else(|| metadata.pointer("/spatialReference/wkid"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| invalid("ImageServer extent has no supported CRS"))?;
    let transform = Transform::new(epsg)?;
    let number = |key| {
        extent
            .get(key)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| invalid("ImageServer extent is invalid"))
    };
    let (xmin, xmax, ymin, ymax) = (
        number("xmin")?,
        number("xmax")?,
        number("ymin")?,
        number("ymax")?,
    );
    if xmin >= xmax || ymin >= ymax {
        return Err(invalid("ImageServer has an empty source extent"));
    }
    let mut crop_extent = [
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    for step in 0..=16 {
        let t = step as f64 / 16.;
        for (lon, lat) in [
            (
                grid.bounds.west + (grid.bounds.east - grid.bounds.west) * t,
                grid.bounds.south,
            ),
            (
                grid.bounds.west + (grid.bounds.east - grid.bounds.west) * t,
                grid.bounds.north,
            ),
            (
                grid.bounds.west,
                grid.bounds.south + (grid.bounds.north - grid.bounds.south) * t,
            ),
            (
                grid.bounds.east,
                grid.bounds.south + (grid.bounds.north - grid.bounds.south) * t,
            ),
        ] {
            let (x, y) = transform.to_source(lon, lat)?;
            crop_extent[0] = crop_extent[0].min(x);
            crop_extent[1] = crop_extent[1].max(x);
            crop_extent[2] = crop_extent[2].min(y);
            crop_extent[3] = crop_extent[3].max(y);
        }
    }
    // This is a coverage guard, not permission to replace TIFF georeferencing.
    if crop_extent[1] < xmin
        || crop_extent[0] > xmax
        || crop_extent[3] < ymin
        || crop_extent[2] > ymax
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::NoAcquisitionCoverage,
            "ImageServer extent does not intersect this crop",
        ));
    }
    Ok(())
}

/// An identical requested export grid cannot establish that two unrelated
/// source services have compatible native registrations.
fn compatible_services(surface: &Value, ground: &Value) -> SurfaceResult<()> {
    let epsg = |metadata: &Value| {
        metadata
            .pointer("/spatialReference/latestWkid")
            .or_else(|| metadata.pointer("/spatialReference/wkid"))
            .or_else(|| metadata.pointer("/extent/spatialReference/latestWkid"))
            .or_else(|| metadata.pointer("/extent/spatialReference/wkid"))
            .and_then(Value::as_u64)
    };
    if epsg(surface).is_none() || epsg(surface) != epsg(ground) {
        return Err(invalid(
            "ImageServer DSM and DTM use incompatible native coordinate systems",
        ));
    }
    let number = |metadata: &Value, path: &str| {
        metadata
            .pointer(path)
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite())
            .ok_or_else(|| invalid("ImageServer lacks a declared native pixel grid"))
    };
    for (size, origin) in [
        ("/pixelSizeX", "/extent/xmin"),
        ("/pixelSizeY", "/extent/ymax"),
    ] {
        let a = number(surface, size)?.abs();
        let b = number(ground, size)?.abs();
        if a <= 0. || b <= 0. || (a - b).abs() > 1e-8 * a.max(b) {
            return Err(invalid(
                "ImageServer DSM and DTM use incompatible native pixel sizes",
            ));
        }
        let phase = (number(surface, origin)? - number(ground, origin)?) / a;
        if (phase - phase.round()).abs() > 1e-5 {
            return Err(invalid(
                "ImageServer DSM and DTM native grids are not aligned",
            ));
        }
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn paired_mosaic_grids_accept_integer_offsets_and_reject_misalignment() {
        let surface = GeoReference {
            epsg: 32615,
            affine: [690000., 0.5, 0., 1970000., 0., -0.5],
            width: 100,
            height: 100,
            vertical_scale: 1.,
            datum: Some("survey datum".into()),
        };
        let mut ground = surface.clone();
        ground.affine[0] += 2.5;
        ground.width = 90;
        assert!(surface.compatible(&ground).is_err());
        assert!(surface.compatible_aligned(&ground).is_ok());
        ground.affine[0] += 0.25;
        assert!(surface.compatible_aligned(&ground).is_err());
        ground.affine[0] -= 0.25;
        ground.datum = Some("other datum".into());
        assert!(surface.compatible_aligned(&ground).is_err());
    }
    fn fixture(epsg: u16, values: &[f32], scale: f64, tie: [f64; 6]) -> Vec<u8> {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut enc = TiffEncoder::new(&mut bytes).unwrap();
            let mut im = enc.new_image::<Gray32Float>(2, 2).unwrap();
            im.encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[scale, scale, 0.][..])
                .unwrap();
            im.encoder()
                .write_tag(Tag::ModelTiepointTag, &tie[..])
                .unwrap();
            im.encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16,
                        1,
                        0,
                        5,
                        1024,
                        0,
                        1,
                        if epsg == 4326 { 2 } else { 1 },
                        1025,
                        0,
                        1,
                        1,
                        if epsg == 4326 { 2048 } else { 3072 },
                        0,
                        1,
                        epsg,
                        4099,
                        0,
                        1,
                        9001,
                        4096,
                        0,
                        1,
                        5703,
                    ][..],
                )
                .unwrap();
            im.encoder().write_tag(Tag::GdalNodata, "-9999").unwrap();
            im.write_data(values).unwrap();
        }
        bytes.into_inner()
    }
    #[test]
    fn genuine_tiff_pair_preserves_nodata_and_numeric_grid() {
        let spec = AssetSpec::new("https://example.invalid/test.tif");
        let a = fixture(
            4326,
            &[12., -9999., 8., 3.],
            0.001,
            [0., 0., 0., -123., 48., 0.],
        );
        let b = fixture(
            4326,
            &[2., 5., 10., 1.],
            0.001,
            [0., 0., 0., -123., 48., 0.],
        );
        let mut dsm = NumericTiff::open(Cursor::new(a), &spec).unwrap();
        let mut dtm = NumericTiff::open(Cursor::new(b), &spec).unwrap();
        dsm.geo.compatible(&dtm.geo).unwrap();
        let frame = crate::engine::lidar::geometry::LocalFrame::centered(47.999, -122.999);
        let area = RequestGeometry {
            frame,
            rings: vec![vec![
                (-1000., -1000.),
                (1000., -1000.),
                (1000., 1000.),
                (-1000., 1000.),
                (-1000., -1000.),
            ]],
            crops: vec![],
        };
        let grid = Grid {
            bounds: RasterBounds {
                west: -123.,
                east: -122.998,
                south: 47.998,
                north: 48.,
            },
            width: 2,
            height: 2,
        };
        let ctx = ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: grid.bounds,
        };
        let (heights, terrain) = sample_crop(&mut dsm, Some(&mut dtm), &grid, &area, &ctx).unwrap();
        assert_eq!(heights[0], 10.);
        assert!(heights[1].is_nan());
        assert_eq!(heights[2], 0.);
        assert_eq!(heights[3], 2.);
        assert_eq!(terrain.unwrap(), vec![2., 5., 10., 1.]);
        assert_eq!(dsm.geo.pixel(-122.9995, 47.9995), Some((0, 0)));
        let bytes = encode_tiff(&grid, &heights).unwrap();
        let decoded = NumericTiff::open(Cursor::new(bytes), &spec).unwrap();
        assert_eq!(decoded.geo.epsg, 4326);
        assert_eq!(decoded.geo.vertical_scale, 1.);
        assert_eq!(decoded.geo.pixel(-122.9995, 47.9995), Some((0, 0)));
    }
    #[test]
    fn projected_tiff_uses_its_crs_and_rejects_mismatched_grid() {
        let spec = AssetSpec::new("https://example.invalid/test.tif");
        let a = fixture(32610, &[12.; 4], 1., [0., 0., 0., 500000., 5316301.224, 0.]);
        let b = fixture(32610, &[2.; 4], 1., [0., 0., 0., 500001., 5316301.224, 0.]);
        let dsm = NumericTiff::open(Cursor::new(a), &spec).unwrap();
        let dtm = NumericTiff::open(Cursor::new(b), &spec).unwrap();
        assert!(dsm.geo.compatible(&dtm.geo).is_err());
        let (lon, lat) = dsm.transform.to_wgs84(500000., 5316301.224).unwrap();
        assert!((lon + 123.).abs() < 1e-6);
        assert!((lat - 48.).abs() < 1e-5);
    }
    #[test]
    fn export_is_numeric_wgs84_and_preserves_acquisition_lock() {
        let spec = AssetSpec::new(
            "https://example.invalid/arcgis/rest/services/DSM/ImageServer?mosaicRule=%7B%22lockRasterIds%22%3A%5B42%5D%7D&format=png",
        );
        let grid = Grid {
            bounds: RasterBounds {
                west: -123.,
                east: -122.9,
                south: 47.9,
                north: 48.,
            },
            width: 12,
            height: 14,
        };
        let url = reqwest::Url::parse(&export_url(&spec, &grid).unwrap()).unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().collect();
        assert_eq!(query["pixelType"], "F32");
        assert_eq!(query["format"], "tiff");
        assert_eq!(query["bboxSR"], "4326");
        assert_eq!(query["imageSR"], "4326");
        assert_eq!(query["adjustAspectRatio"], "false");
        assert!(query["mosaicRule"].contains("42"));
        assert_eq!(query["renderingRule"], r#"{"rasterFunction":"None"}"#);
    }
    #[test]
    fn missing_units_and_display_images_are_rejected() {
        let spec = AssetSpec::new("https://example.invalid/ImageServer");
        assert!(
            inspect_service(&serde_json::json!({"bandCount":3,"pixelType":"U8"}), &spec).is_err()
        );
        assert!(
            inspect_service(&serde_json::json!({"bandCount":1,"pixelType":"F32"}), &spec).is_err()
        );
    }
    #[test]
    fn decimal_float_nodata_survives_rounding_and_cancellation_is_observed() {
        let value = -3.4028235e38_f32;
        let converted = numeric_pixels(
            DecodingResult::F32(vec![value, 5.]),
            Some(-3.4028235e38),
            1.,
            None,
        )
        .unwrap();
        assert!(converted[0].is_nan());
        assert_eq!(converted[1], 5.);
        let ctx = ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(true)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: 0.,
                east: 1.,
                south: 0.,
                north: 1.,
            },
        };
        assert_eq!(
            numeric_pixels(DecodingResult::F32(vec![1.]), None, 1., Some(&ctx))
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
    }
    #[test]
    fn service_pair_native_grid_is_checked_before_equal_exports() {
        let a = serde_json::json!({"spatialReference":{"wkid":26915},"pixelSizeX":1.,"pixelSizeY":1.,"extent":{"xmin":500000.,"ymax":4600000.}});
        let mut b = a.clone();
        compatible_services(&a, &b).unwrap();
        b["extent"]["xmin"] = serde_json::json!(500000.5);
        assert!(compatible_services(&a, &b).is_err());
        b["extent"]["xmin"] = serde_json::json!(500001.);
        compatible_services(&a, &b).unwrap();
        b["pixelSizeX"] = serde_json::json!(2.);
        assert!(compatible_services(&a, &b).is_err());
    }
    #[test]
    fn provider_bounds_do_not_replace_missing_georeferencing() {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            encoder.write_image::<Gray32Float>(1, 1, &[9.]).unwrap();
        }
        let mut spec = AssetSpec::new("https://example.invalid/statewide.tif");
        spec.bbox = Some([-125., 40., -115., 50.]);
        spec.epsg = Some(4326);
        spec.vertical_scale_m = Some(1.);
        assert!(NumericTiff::open(Cursor::new(bytes.into_inner()), &spec).is_err());
    }
    #[test]
    fn selected_strip_reads_leave_distant_pixels_unread() {
        use std::io::SeekFrom;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        struct CountingReader {
            cursor: Cursor<Vec<u8>>,
            count: Arc<AtomicUsize>,
        }
        impl Read for CountingReader {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let length = self.cursor.read(buffer)?;
                self.count.fetch_add(length, Ordering::Relaxed);
                Ok(length)
            }
        }
        impl Seek for CountingReader {
            fn seek(&mut self, offset: SeekFrom) -> std::io::Result<u64> {
                self.cursor.seek(offset)
            }
        }
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new_big(&mut bytes).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(256, 256).unwrap();
            image.rows_per_strip(1).unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.001, 0.001, 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., -123., 48., 0.][..])
                .unwrap();
            image.write_data(&vec![7.; 256 * 256]).unwrap();
        }
        let bytes = bytes.into_inner();
        let length = bytes.len();
        let counter = Arc::new(AtomicUsize::new(0));
        let reader = CountingReader {
            cursor: Cursor::new(bytes),
            count: Arc::clone(&counter),
        };
        let mut spec = AssetSpec::new("https://example.invalid/large.tif");
        spec.epsg = Some(4326);
        spec.vertical_scale_m = Some(1.);
        let mut raster = NumericTiff::open(reader, &spec).unwrap();
        let ctx = ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: -123.,
                east: -122.,
                south: 47.,
                north: 48.,
            },
        };
        assert_eq!(raster.sample(-122.9995, 47.9995, &ctx).unwrap(), Some(7.));
        assert_eq!(raster.chunks.len(), 1);
        assert!(
            counter.load(Ordering::Relaxed) < length / 4,
            "a point crop must not read the entire BigTIFF"
        );
    }
    #[test]
    fn crop_cell_budget_rejects_before_allocation() {
        let area = RequestGeometry {
            frame: crate::engine::lidar::geometry::LocalFrame::centered(48., -123.),
            rings: vec![],
            crops: vec![],
        };
        assert_eq!(
            Grid::for_crop(&area, (-10000., 10000., -10000., 10000.), 0.1)
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
    fn archive_fixture(members: &[(&str, &[u8])]) -> Vec<u8> {
        use std::io::Write;
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in members {
            zip.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(body).unwrap();
        }
        zip.finish().unwrap().into_inner()
    }
    fn archive_context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: -123.,
                east: -122.,
                south: 47.,
                north: 48.,
            },
        }
    }
    #[test]
    fn numeric_zip_selects_explicit_product_names_instead_of_member_order() {
        let dsm = fixture(4326, &[12.; 4], 0.001, [0., 0., 0., -123., 48., 0.]);
        let dtm = fixture(4326, &[2.; 4], 0.001, [0., 0., 0., -123., 48., 0.]);
        let bytes = archive_fixture(&[
            ("DTM/first.tif", &dtm),
            ("notes.txt", b"metadata"),
            ("nested/DSM/last.tif", &dsm),
        ]);
        let selected_surface =
            archive_tiff(bytes.clone(), ArchiveRole::Surface, &archive_context()).unwrap();
        let selected_ground = archive_tiff(bytes, ArchiveRole::Ground, &archive_context()).unwrap();
        assert_eq!(selected_surface, dsm);
        assert_eq!(selected_ground, dtm);
        let spec = AssetSpec::new("https://example.invalid/download?ids=42");
        let surface = NumericTiff::open(Cursor::new(selected_surface), &spec).unwrap();
        let ground = NumericTiff::open(Cursor::new(selected_ground), &spec).unwrap();
        surface.geo.compatible(&ground.geo).unwrap();
    }
    #[test]
    fn numeric_zip_rejects_unlabeled_or_ambiguous_tiffs_and_bounded_directory_overflow() {
        let unlabeled = archive_fixture(&[("tile.tif", b"TIFF")]);
        assert!(archive_tiff(unlabeled, ArchiveRole::Surface, &archive_context()).is_err());
        let ambiguous = archive_fixture(&[("DSM_one.tif", b"TIFF"), ("DSM_two.tif", b"TIFF")]);
        assert!(archive_tiff(ambiguous, ArchiveRole::Surface, &archive_context()).is_err());
        let mut excessive = archive_fixture(&[("DSM.tif", b"TIFF")]);
        let end = excessive.len() - 22;
        excessive[end + 8..end + 10].copy_from_slice(&4097u16.to_le_bytes());
        excessive[end + 10..end + 12].copy_from_slice(&4097u16.to_le_bytes());
        assert_eq!(
            archive_tiff(excessive, ArchiveRole::Surface, &archive_context())
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
    #[test]
    fn published_numeric_crops_retain_both_files_until_the_last_lease_owner_drops() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let grid = Grid {
            bounds: RasterBounds {
                west: -123.,
                east: -122.998,
                south: 47.998,
                north: 48.,
            },
            width: 2,
            height: 2,
        };
        let crop = finish_crop(
            &grid,
            vec![1.; 4],
            Some(vec![100.; 4]),
            "paired-source",
            "EPSG:5703",
            &archive_context(),
        )
        .unwrap();
        let height_path = crop.height.source.cached_path.clone();
        let ground_path = crop.ground.as_ref().unwrap().source.cached_path.clone();
        assert_eq!(crop.leases.len(), 2);
        assert!(crate::engine::disk_cache::is_leased(&height_path));
        assert!(crate::engine::disk_cache::is_leased(&ground_path));
        let retained = Arc::clone(&crop.leases[0]);
        drop(crop);
        assert!(crate::engine::disk_cache::is_leased(&height_path));
        assert!(!crate::engine::disk_cache::is_leased(&ground_path));
        drop(retained);
        assert!(!crate::engine::disk_cache::is_leased(&height_path));
    }
}
