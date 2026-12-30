//! Bounded remote point readers. COPC reads only intersecting hierarchy pages/chunks;
//! direct LAS/LAZ is admitted as one finite selected tile. Neither path treats a URL as a path.
use super::*;
use crate::engine::lidar::binary::{f64le, i32le, u16le, u32le, u64le};
use crate::engine::lidar::remote::{AssetKind, AssetSpec, ReadContext, RemoteAsset, crs, io};
use crate::engine::lidar::report::{
    FailedNode, FailureStage, MAX_SOURCE_FAILURES, SurfaceBuildReport, fatal,
};
use laz::record::{LayeredPointRecordDecompressor, RecordDecompressor};
use std::io::{Cursor, Read, Seek, SeekFrom};
mod csv_pair;
mod planning;
mod zip_selective;
#[cfg(test)]
use planning::prefetch;
pub(crate) use planning::{PointPlan, build_planned, plan_assets, prefetch_selected_progress};

const MAX_TILE_BYTES: usize = 128 * 1024 * 1024;
const MAX_METADATA_RECORDS: u32 = 4096;
const MAX_PAGE_BYTES: u64 = 1024 * 1024;
const MAX_HIERARCHY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HIERARCHY_ENTRIES: usize = 131_072;
const MAX_COPC_DEPTH: u32 = 21;
const MAX_ARCHIVE_MEMBERS: usize = 64;
const MAX_ARCHIVE_INFLATED: u64 = 256 * 1024 * 1024;
/// Range-reader block, replacement/cache candidate, controlled response and transfer scratch.
const REMOTE_IO_BYTES: u64 = 4 * 1024 * 1024;

fn malformed(detail: impl std::fmt::Display) -> SurfaceError {
    SurfaceError::new(
        SurfaceErrorCode::PdalFailed,
        format!("invalid remote LiDAR: {detail}"),
    )
}
fn io_error(error: std::io::Error) -> SurfaceError {
    error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<SurfaceError>())
        .cloned()
        .unwrap_or_else(|| malformed(error))
}
fn las_error(error: las::Error) -> SurfaceError {
    match error {
        las::Error::Io(error) => io_error(error),
        other => malformed(other),
    }
}
fn endpoint(offset: u64, size: u64, length: u64) -> SurfaceResult<u64> {
    offset
        .checked_add(size)
        .filter(|end| *end <= length)
        .ok_or_else(|| malformed("range extends beyond object"))
}
fn read_at<R: Read + Seek>(
    reader: &mut R,
    offset: u64,
    bytes: &mut [u8],
    length: u64,
) -> SurfaceResult<()> {
    endpoint(offset, bytes.len() as u64, length)?;
    reader.seek(SeekFrom::Start(offset)).map_err(io_error)?;
    reader.read_exact(bytes).map_err(io_error)
}
#[derive(Clone, Copy, Debug)]
struct CopcInfo {
    center: [f64; 3],
    halfsize: f64,
    spacing: f64,
    root_offset: u64,
    root_size: u64,
}
#[derive(Debug)]
struct Metadata {
    header: las::Header,
    zip: Option<Vec<u8>>,
    copc: Option<CopcInfo>,
    epsg: Option<u32>,
    vertical_scale: Option<f64>,
    vertical_error: Option<SurfaceError>,
    vertical_conflict: bool,
    point_offset: u64,
    retained: u64,
}
impl Metadata {
    fn horizontal(&self, spec: &AssetSpec) -> SurfaceResult<crs::Transform> {
        fn canonical(code: u32) -> u32 {
            match code {
                3785 | 900_913 | 102_100 | 102_113 => 3857,
                code => code,
            }
        }
        if let (Some(actual), Some(declared)) = (self.epsg, spec.epsg)
            && canonical(actual) != canonical(declared)
            && crs::Transform::new(actual).is_ok()
        {
            return Err(malformed(
                "LAS horizontal CRS conflicts with the asset declaration",
            ));
        }
        let epsg = spec
            .epsg
            .or(self.epsg)
            .ok_or_else(|| malformed("source has no identifiable horizontal EPSG CRS"))?;
        crs::Transform::new(epsg)
    }
    fn projection(&self, spec: &AssetSpec) -> SurfaceResult<(crs::Transform, f64)> {
        let transform = self.horizontal(spec)?;
        let vertical = if let Some(scale) = spec.vertical_scale_m {
            if self.vertical_conflict {
                return Err(malformed(
                    "LAS contains conflicting vertical-unit declarations",
                ));
            }
            if let Some(actual) = self.vertical_scale
                && self.vertical_error.is_none()
                && (actual - scale).abs() > 1e-12 * actual.abs().max(scale.abs())
            {
                return Err(malformed(
                    "LAS vertical units conflict with the asset declaration",
                ));
            }
            scale
        } else {
            if let Some(error) = &self.vertical_error {
                return Err(error.clone());
            }
            self.vertical_scale.ok_or_else(|| {
                malformed("source has no declared vertical units; provide an elevation scale")
            })?
        };
        if !vertical.is_finite() || vertical <= 0.0 {
            return Err(malformed("invalid vertical unit scale"));
        }
        Ok((transform, vertical))
    }
}

/// Parse only bounded VLRs and relevant EVLRs. In particular, las::Header::new is never
/// called for COPC: it would eagerly load a national dataset's hierarchy EVLR.
fn metadata<R: Read + Seek>(
    reader: &mut R,
    length: u64,
    ctx: &ReadContext,
) -> SurfaceResult<Metadata> {
    ctx.check()?;
    reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
    let raw = las::raw::Header::read_from(&mut *reader).map_err(las_error)?;
    let point_offset = u64::from(raw.offset_to_point_data);
    endpoint(u64::from(raw.header_size), 0, point_offset)?;
    endpoint(point_offset, 0, length)?;
    if raw.number_of_variable_length_records > MAX_METADATA_RECORDS
        || point_offset > memory::NATIVE_METADATA_BYTES
    {
        return Err(memory::too_large(
            "LAS header/VLR metadata exceeds bounded allowance",
        ));
    }
    let evlr = raw.evlr;
    let mut offset = u64::from(raw.header_size);
    let records = raw.number_of_variable_length_records;
    let mut result = Metadata {
        header: las::Header::from_raw(raw).map_err(malformed)?,
        zip: None,
        copc: None,
        epsg: None,
        vertical_scale: None,
        vertical_error: None,
        vertical_conflict: false,
        point_offset,
        retained: point_offset.saturating_mul(2),
    };
    if result.retained > memory::NATIVE_METADATA_BYTES {
        return Err(memory::too_large("LAS metadata exceeds allowance"));
    }
    memory::admit_bytes(result.retained)?;
    if result.header.transforms().x.scale <= 0.0
        || result.header.transforms().y.scale <= 0.0
        || result.header.transforms().z.scale <= 0.0
        || [
            result.header.transforms().x.scale,
            result.header.transforms().y.scale,
            result.header.transforms().z.scale,
            result.header.transforms().x.offset,
            result.header.transforms().y.offset,
            result.header.transforms().z.offset,
        ]
        .iter()
        .any(|v| !v.is_finite())
    {
        return Err(malformed("invalid LAS coordinate transforms"));
    }
    for index in 0..records {
        ctx.check()?;
        let mut header = [0u8; 54];
        read_at(reader, offset, &mut header, point_offset)?;
        let size = u64::from(u16le(&header, 20)?);
        offset = endpoint(offset, 54, point_offset)?;
        let end = endpoint(offset, size, point_offset)?;
        let user = &header[2..18];
        let id = u16le(&header, 18)?;
        let mut payload = try_filled_vec(size as usize, 0u8)?;
        read_at(reader, offset, &mut payload, point_offset)?;
        if user.starts_with(b"laszip encoded") && id == 22204 {
            if result.zip.is_some() {
                return Err(malformed("duplicate LASzip metadata"));
            }
            result.zip = Some(payload);
        } else if user.starts_with(b"copc") && id == 1 {
            if index != 0 || result.copc.is_some() || payload.len() != 160 {
                return Err(malformed("invalid COPC info VLR"));
            }
            let info = CopcInfo {
                center: [
                    f64le(&payload, 0)?,
                    f64le(&payload, 8)?,
                    f64le(&payload, 16)?,
                ],
                halfsize: f64le(&payload, 24)?,
                spacing: f64le(&payload, 32)?,
                root_offset: u64le(&payload, 40)?,
                root_size: u64le(&payload, 48)?,
            };
            if info.center.iter().any(|v| !v.is_finite())
                || !info.halfsize.is_finite()
                || info.halfsize <= 0.0
                || !info.spacing.is_finite()
                || info.spacing <= 0.0
                || !(2.0 * info.halfsize).is_finite()
                || info
                    .center
                    .iter()
                    .any(|v| !(v - info.halfsize).is_finite() || !(v + info.halfsize).is_finite())
                || payload[72..].iter().any(|v| *v != 0)
            {
                return Err(malformed("invalid COPC extent, spacing or reserved bytes"));
            }
            endpoint(info.root_offset, info.root_size, length)?;
            result.copc = Some(info);
        } else if user.starts_with(b"LASF_Projection") {
            projection_record(&mut result, id, &payload)?;
        }
        offset = end;
    }
    if let Some(evlr) = evlr.filter(|v| v.number_of_evlrs != 0) {
        if evlr.number_of_evlrs > MAX_METADATA_RECORDS {
            return Err(memory::too_large("too many LAS EVLRs"));
        }
        offset = evlr.start_of_first_evlr;
        for _ in 0..evlr.number_of_evlrs {
            ctx.check()?;
            let mut header = [0u8; 60];
            read_at(reader, offset, &mut header, length)?;
            let size = u64le(&header, 20)?;
            offset = endpoint(offset, 60, length)?;
            let end = endpoint(offset, size, length)?;
            // Unrelated EVLR payloads, including the hierarchy, are not materialized.
            if header[2..18].starts_with(b"LASF_Projection") {
                result.retained = memory::add(result.retained, size.saturating_mul(2))?;
                if result.retained > memory::NATIVE_METADATA_BYTES {
                    return Err(memory::too_large(
                        "LAS projection metadata exceeds allowance",
                    ));
                }
                memory::admit_bytes(result.retained)?;
                let mut payload = try_filled_vec(size as usize, 0u8)?;
                read_at(reader, offset, &mut payload, length)?;
                projection_record(&mut result, u16le(&header, 18)?, &payload)?;
            }
            offset = end;
        }
    }
    Ok(result)
}

/// Geographic index envelope from bounded LAS/COPC metadata only. Directory discovery can
/// spatially select tiles without downloading their point records. ZIP members are inspected
/// through bounded directory and decompressed header prefixes.
pub(crate) fn asset_bounds(asset: &RemoteAsset, ctx: &ReadContext) -> SurfaceResult<[f64; 4]> {
    ctx.check()?;
    if asset.kind == AssetKind::Ept {
        let bytes = ept_document(&asset.surface, ctx)?;
        let header: EptHeader = serde_json::from_slice(&bytes).map_err(malformed)?;
        let crs = header.crs()?;
        let epsg = asset.surface.epsg.unwrap_or(match crs {
            SourceCrs::Wgs84 => 4326,
            SourceCrs::WebMercator => 3857,
            SourceCrs::Utm { zone, north } => {
                if north {
                    32600 + u32::from(zone)
                } else {
                    32700 + u32::from(zone)
                }
            }
            SourceCrs::Epsg(code) => code,
        });
        return geographic_envelope(
            &crs::Transform::new(epsg)?,
            [
                header.bounds[0],
                header.bounds[3],
                header.bounds[1],
                header.bounds[4],
            ],
            ctx,
        );
    }
    if !matches!(asset.kind, AssetKind::Copc | AssetKind::Las) {
        return Err(malformed("point-header indexing requires LAS/LAZ or COPC"));
    }
    let mut reader = io::HttpRangeReader::open(&asset.surface, ctx)?;
    let length = reader.len();
    let mut signature = [0; 4];
    read_at(&mut reader, 0, &mut signature, length)?;
    if signature.starts_with(b"PK") {
        return zip_selective::asset_bounds(asset, ctx);
    }
    let meta = metadata(&mut reader, length, ctx)?;
    let transform = meta.horizontal(&asset.surface)?;
    let bounds = meta.header.bounds();
    geographic_envelope(
        &transform,
        [bounds.min.x, bounds.max.x, bounds.min.y, bounds.max.y],
        ctx,
    )
}
fn geographic_envelope(
    transform: &crs::Transform,
    bounds: [f64; 4],
    ctx: &ReadContext,
) -> SurfaceResult<[f64; 4]> {
    let [min_x, max_x, min_y, max_y] = bounds;
    if [min_x, max_x, min_y, max_y].iter().any(|v| !v.is_finite()) || min_x > max_x || min_y > max_y
    {
        return Err(malformed("invalid LAS tile extent"));
    }
    let mut geographic = [180.0_f64, 90.0_f64, -180.0_f64, -90.0_f64];
    for sample in 0..=32 {
        ctx.check()?;
        let t = f64::from(sample) / 32.0;
        for (x, y) in [
            (min_x + (max_x - min_x) * t, min_y),
            (min_x + (max_x - min_x) * t, max_y),
            (min_x, min_y + (max_y - min_y) * t),
            (max_x, min_y + (max_y - min_y) * t),
        ] {
            let (lon, lat) = transform.to_wgs84(x, y)?;
            geographic[0] = geographic[0].min(lon);
            geographic[1] = geographic[1].min(lat);
            geographic[2] = geographic[2].max(lon);
            geographic[3] = geographic[3].max(lat);
        }
    }
    if geographic[2] - geographic[0] > 180.0 {
        geographic[0] = -180.0;
        geographic[2] = 180.0;
    }
    let dx = ((geographic[2] - geographic[0]) * 0.01).max(1e-7);
    let dy = ((geographic[3] - geographic[1]) * 0.01).max(1e-7);
    geographic[0] = (geographic[0] - dx).max(-180.0);
    geographic[2] = (geographic[2] + dx).min(180.0);
    geographic[1] = (geographic[1] - dy).max(-90.0);
    geographic[3] = (geographic[3] + dy).min(90.0);
    Ok(geographic)
}
fn set_value<T: Copy + PartialEq>(slot: &mut Option<T>, value: T) -> SurfaceResult<()> {
    if slot.is_some_and(|old| old != value) {
        return Err(malformed("conflicting CRS or vertical-unit metadata"));
    }
    *slot = Some(value);
    Ok(())
}
fn set_scale(slot: &mut Option<f64>, scale: f64) -> SurfaceResult<()> {
    if slot.is_some_and(|old| (old - scale).abs() > 1e-12 * old.abs().max(scale.abs())) {
        return Err(malformed("conflicting vertical-unit metadata"));
    }
    *slot = Some(scale);
    Ok(())
}
fn record_vertical_scale(metadata: &mut Metadata, scale: f64) {
    if let Err(error) = set_scale(&mut metadata.vertical_scale, scale) {
        metadata.vertical_error = Some(error);
        metadata.vertical_conflict = true;
    }
}
fn projection_record(metadata: &mut Metadata, id: u16, bytes: &[u8]) -> SurfaceResult<()> {
    match id {
        34735 => {
            if bytes.len() < 8 || !bytes.len().is_multiple_of(2) {
                return Err(malformed("short LAS GeoKey directory"));
            }
            let count = usize::from(u16le(bytes, 6)?);
            if count > 4096 || 8 + count * 8 > bytes.len() {
                return Err(malformed("invalid LAS GeoKey count"));
            }
            let mut geographic = None;
            let mut projected = None;
            let mut vertical_epsg = None;
            let mut vertical_unit = None;
            for key in bytes[8..8 + count * 8].as_chunks::<8>().0 {
                let id = u16le(key, 0)?;
                if !matches!(id, 2048 | 3072 | 4096 | 4099) {
                    continue;
                }
                if u16le(key, 2)? != 0 || u16le(key, 4)? != 1 {
                    return Err(malformed("unsupported indirect CRS GeoKey"));
                }
                let code = u16le(key, 6)?;
                match id {
                    3072 if code != 0 && code != 32767 => projected = Some(u32::from(code)),
                    2048 if code != 0 && code != 32767 => geographic = Some(u32::from(code)),
                    4099 => {
                        let scale = match code {
                            9001 => 1.0,
                            9002 => 0.3048,
                            9003 => 1200.0 / 3937.0,
                            _ => {
                                metadata.vertical_error =
                                    Some(malformed("unrecognized LAS vertical units"));
                                continue;
                            }
                        };
                        vertical_unit = Some(scale);
                    }
                    4096 => vertical_epsg = Some(u32::from(code)),
                    _ => {}
                }
            }
            if let Some(code) = projected.or(geographic) {
                set_value(&mut metadata.epsg, code)?;
            }
            if let Some(scale) = vertical_unit {
                record_vertical_scale(metadata, scale);
            } else if let Some(code) = vertical_epsg
                && let Some(scale) = crs::vertical_epsg_scale(code)?
            {
                record_vertical_scale(metadata, scale);
            }
        }
        2112 => {
            let wkt = std::str::from_utf8(bytes).map_err(malformed)?;
            if let Some(code) = crs::wkt_epsg(wkt)? {
                set_value(&mut metadata.epsg, code)?;
            }
            match crs::wkt_vertical_scale(wkt) {
                Ok(Some(scale)) => record_vertical_scale(metadata, scale),
                Ok(None) => {}
                Err(error) => metadata.vertical_error = Some(error),
            }
        }
        _ => {}
    }
    Ok(())
}

/// The shared raster filter semantics: withheld/noise/non-finite returns never contribute;
/// exact local crop and ring tests follow horizontal projection and independent Z scaling.
fn project(
    point: las::Point,
    transform: &crs::Transform,
    vertical_scale: f64,
    area: &geometry::RequestGeometry,
) -> Option<DecodedPoint> {
    let class = u8::from(point.classification);
    let z = point.z * vertical_scale;
    let raster_z = z as f32;
    if point.is_withheld || class == 7 || class == 18 || !raster_z.is_finite() || raster_z == NODATA
    {
        return None;
    }
    let (lon, lat) = transform.to_wgs84(point.x, point.y).ok()?;
    let (x, y) = area.frame.forward(lat, lon);
    if !area
        .crops
        .iter()
        .any(|&(min_x, max_x, min_y, max_y)| x >= min_x && x <= max_x && y >= min_y && y <= max_y)
        || !area
            .rings
            .iter()
            .any(|ring| geometry::point_in_ring(ring, (x, y)))
    {
        return None;
    }
    Some(DecodedPoint { x, y, z, class })
}
fn stream_points(
    points: impl Iterator<Item = las::Result<las::Point>>,
    expected: u64,
    projection: (&crs::Transform, f64),
    area: &geometry::RequestGeometry,
    pairs: &[SurfacePair],
    aggregate: &mut compiler::cpu::NodeAggregate,
    ctx: &ReadContext,
) -> SurfaceResult<()> {
    let mut chunk = Vec::new();
    chunk
        .try_reserve_exact(memory::CHUNK_POINTS)
        .map_err(|e| memory::too_large(e.to_string()))?;
    let mut count = 0u64;
    for point in points {
        if count.is_multiple_of(1024) {
            ctx.check()?;
        }
        count = count
            .checked_add(1)
            .ok_or_else(|| malformed("point count overflow"))?;
        if count > expected {
            return Err(malformed("too many points in selected tile"));
        }
        let point = point.map_err(las_error)?;
        if let Some(point) = project(point, projection.0, projection.1, area) {
            chunk.push(point);
        }
        if chunk.len() == memory::CHUNK_POINTS {
            aggregate.ingest(pairs, &chunk, &ctx.cancel)?;
            chunk.clear();
        }
    }
    ctx.check()?;
    if count != expected {
        return Err(malformed("truncated selected point tile"));
    }
    aggregate.ingest(pairs, &chunk, &ctx.cancel)
}

#[cfg(test)]
pub(crate) fn build(
    asset: &RemoteAsset,
    area: &geometry::RequestGeometry,
    resolution_m: f64,
    ctx: &ReadContext,
) -> SurfaceResult<SurfaceBuild> {
    build_group(std::slice::from_ref(asset), area, resolution_m, ctx)
}
/// Decode every selected asset from one survey into shared unfinished surfaces. Classified
/// ground transitions and support counts cross tile boundaries; gap filling happens once.
#[cfg(test)]
pub(crate) fn build_assets(
    assets: &[RemoteAsset],
    area: &geometry::RequestGeometry,
    resolution_m: f64,
    ctx: &ReadContext,
) -> SurfaceResult<SurfaceBuild> {
    if assets.len() == 1 {
        return build(&assets[0], area, resolution_m, ctx);
    }
    build_group(assets, area, resolution_m, ctx)
}
#[cfg(test)]
fn build_group(
    assets: &[RemoteAsset],
    area: &geometry::RequestGeometry,
    resolution_m: f64,
    ctx: &ReadContext,
) -> SurfaceResult<SurfaceBuild> {
    ctx.check()?;
    if assets.len() > MAX_NODES {
        return Err(memory::too_large("too many point tiles in one acquisition"));
    }
    if assets.iter().any(|asset| {
        !matches!(
            asset.kind,
            AssetKind::Ept | AssetKind::Copc | AssetKind::Las
        )
    }) {
        return Err(malformed("asset is not a point cloud"));
    }
    if assets.first().is_some_and(|first| {
        assets
            .iter()
            .any(|asset| asset.acquisition_id != first.acquisition_id)
    }) {
        return Err(malformed(
            "point assets from different acquisitions cannot share ground classification",
        ));
    }
    geometry::validate_extraction(&area.frame, &area.rings, &area.crops, resolution_m)?;
    runtime::with_build_reservation(&ctx.cancel, || {
        let build = runtime::install(&ctx.cancel, || {
            let working = memory::WorkingSet::for_crops(&area.crops, resolution_m)?.admit()?;
            let mut pairs = surface_pairs_for_crops(&area.crops, resolution_m)?;
            let mut report = SurfaceBuildReport::default();
            if area.crops.is_empty() {
                return Ok(SurfaceBuild { pairs, report });
            }
            let available =
                memory::available().saturating_sub(working.persistent + REMOTE_IO_BYTES);
            for (index, asset) in assets.iter().enumerate() {
                ctx.check()?;
                let result = if asset.kind == AssetKind::Ept {
                    let plan = ept_plan(&asset.surface, area, resolution_m, ctx);
                    plan.and_then(|plan| {
                        ingest_surfaces_from_plan(&plan, &ctx.cancel, ctx.generation, &mut pairs)
                    })
                    .and_then(|other| merge_report(&mut report, other))
                } else {
                    memory::with_available(available, || match asset.kind {
                        AssetKind::Copc => {
                            let mut reader = io::HttpRangeReader::open(&asset.surface, ctx)?;
                            let length = reader.len();
                            build_copc(
                                &mut reader,
                                length,
                                &asset.surface,
                                area,
                                resolution_m,
                                ctx,
                                &mut pairs,
                                &mut report,
                            )
                        }
                        AssetKind::Las => {
                            let bytes = io::get(&asset.surface, MAX_TILE_BYTES, ctx)?;
                            let encoded = bytes.capacity() as u64;
                            memory::with_available(
                                memory::available().saturating_sub(encoded),
                                || {
                                    if bytes.starts_with(b"PK\x03\x04")
                                        || bytes.starts_with(b"PK\x05\x06")
                                    {
                                        build_archive(
                                            bytes,
                                            &asset.surface,
                                            area,
                                            ctx,
                                            &mut pairs,
                                            &mut report,
                                        )
                                    } else {
                                        build_direct_tile(
                                            bytes,
                                            &asset.surface,
                                            area,
                                            ctx,
                                            &mut pairs,
                                            &mut report,
                                        )
                                    }
                                },
                            )
                        }
                        _ => unreachable!("non-EPT point-cloud kind checked above"),
                    })
                };
                if let Err(error) = result {
                    if fatal(&error) {
                        return Err(error);
                    }
                    record_failure(
                        &mut report,
                        format!("0-{index}-0-0"),
                        union_of(&area.crops),
                        FailureStage::Reader,
                        error,
                        &mut pairs,
                        ctx,
                    )?;
                }
            }
            ctx.check()?;
            Ok(SurfaceBuild { pairs, report })
        })?;
        runtime::finish_build(build, &ctx.cancel)
    })
}

fn ept_plan(
    spec: &AssetSpec,
    area: &geometry::RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<PlannedTiles> {
    ctx.check()?;
    let mirrors = generic_ept_mirrors(spec)?;
    let mut plan =
        crate::engine::download_tracker::with_download_generation(ctx.generation, || {
            plan_tiles_with_mirrors(
                &spec.url,
                &area.frame,
                &area.rings,
                &area.crops,
                resolution,
                &ctx.cancel,
                mirrors,
            )
        })?;
    let mut metadata_fingerprint = None;
    let scale = match spec.vertical_scale_m {
        Some(scale) => scale,
        None => {
            let bytes = ept_document(spec, ctx)?;
            let document: serde_json::Value = serde_json::from_slice(&bytes).map_err(malformed)?;
            metadata_fingerprint = Some(crate::engine::coverage_cache::stable_digest(&(
                document.get("srs"),
                document.get("schema"),
            )));
            ept_vertical_scale(&document)?.ok_or_else(|| {
                malformed("EPT has no declared vertical units; provide an elevation scale")
            })?
        }
    };
    if !scale.is_finite() || scale <= 0.0 {
        return Err(malformed("invalid EPT elevation scale"));
    }
    plan.vertical_scale_m = scale;
    if let Some(fingerprint) = metadata_fingerprint {
        plan.detail.dependency_digest = crate::engine::coverage_cache::stable_digest(&(
            plan.detail.dependency_digest,
            fingerprint,
        ));
    }
    if scale != 1.0 {
        plan.detail.dependency_digest =
            crate::engine::coverage_cache::stable_digest(&(plan.detail.dependency_digest, scale));
    }
    plan.integrity = crate::engine::coverage_cache::stable_digest(&(
        &plan.tiles,
        &plan.detail,
        &plan.budget_fallback,
        &plan.asset_mirrors,
        scale,
    ));
    ctx.check()?;
    Ok(plan)
}
fn ept_document(spec: &AssetSpec, ctx: &ReadContext) -> SurfaceResult<Vec<u8>> {
    ctx.check()?;
    if let Some(path) =
        crate::engine::lidar::cache::dataset_document_path(&base_url_of(&spec.url), "ept")
        && let Some(bytes) = read_dataset_document(&path, &ctx.cancel)?
        && serde_json::from_slice::<EptHeader>(&bytes).is_ok()
    {
        return Ok(bytes);
    }
    io::get(spec, MAX_EPT_DOCUMENT_BYTES, ctx)
}
fn generic_ept_mirrors(
    spec: &AssetSpec,
) -> SurfaceResult<Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>> {
    let Some(mut mirrors) = spec.mirrors.clone() else {
        return Ok(None);
    };
    let base = reqwest::Url::parse(&base_url_of(&spec.url)).map_err(malformed)?;
    let host = base.host_str().unwrap_or_default();
    let usgs = (host == "s3-us-west-2.amazonaws.com"
        && base.path().starts_with("/usgs-lidar-public/"))
        || matches!(
            host,
            "usgs-lidar-public.s3.amazonaws.com"
                | "usgs-lidar-public.s3-us-west-2.amazonaws.com"
                | "usgs-lidar-public.s3.us-west-2.amazonaws.com"
        );
    if usgs {
        let prefix = base.path().trim_start_matches('/');
        for mirror in &mut mirrors {
            mirror.url_template = mirror
                .url_template
                .replace("{path}", &format!("{prefix}{{path}}"));
        }
    }
    Ok(Some(mirrors))
}

fn ept_vertical_scale(document: &serde_json::Value) -> SurfaceResult<Option<f64>> {
    let srs = &document["srs"];
    let mut resolved = None;
    if let Some(wkt) = srs["wkt"].as_str()
        && let Some(scale) = crs::wkt_vertical_scale(wkt)?
    {
        set_scale(&mut resolved, scale)?;
    }
    let vertical = srs["vertical"]
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .or_else(|| srs["vertical"].as_str().and_then(|s| s.parse::<u32>().ok()));
    if let Some(code) = vertical
        && let Some(scale) = crs::vertical_epsg_scale(code)?
    {
        set_scale(&mut resolved, scale)?;
    }
    if let Some(schema) = document["schema"].as_array() {
        for field in schema
            .iter()
            .filter(|field| field["name"].as_str() == Some("Z"))
        {
            let unit = field["unit"].as_str().or_else(|| field["units"].as_str());
            if let Some(unit) = unit {
                let unit = unit.trim().to_ascii_lowercase();
                let scale = match unit.as_str() {
                    "m" | "meter" | "meters" | "metre" | "metres" => 1.0,
                    "ft" | "foot" | "feet" | "international foot" => 0.3048,
                    "us-ft" | "ftus" | "foot_us" | "us survey foot" | "us survey feet" => {
                        1200.0 / 3937.0
                    }
                    _ => return Err(malformed("unrecognized EPT Z schema unit")),
                };
                set_scale(&mut resolved, scale)?;
            }
        }
    }
    Ok(resolved)
}

fn merge_report(report: &mut SurfaceBuildReport, other: SurfaceBuildReport) -> SurfaceResult<()> {
    if report
        .failed_nodes
        .len()
        .saturating_add(other.failed_nodes.len())
        > MAX_SOURCE_FAILURES
    {
        return Err(memory::too_large(
            "point acquisition failure report exceeds bounded allowance",
        ));
    }
    report.selected_nodes += other.selected_nodes;
    report.decoded_nodes += other.decoded_nodes;
    report.empty_nodes += other.empty_nodes;
    report.accepted_points = report.accepted_points.saturating_add(other.accepted_points);
    report.cache_corruptions += other.cache_corruptions;
    report.recovered_nodes += other.recovered_nodes;
    report.failed_nodes.extend(other.failed_nodes);
    Ok(())
}
fn record_failure(
    report: &mut SurfaceBuildReport,
    key: String,
    bounds: (f64, f64, f64, f64),
    stage: FailureStage,
    error: SurfaceError,
    pairs: &mut [SurfacePair],
    ctx: &ReadContext,
) -> SurfaceResult<()> {
    if report.failed_nodes.len() >= MAX_SOURCE_FAILURES {
        return Err(memory::too_large(
            "point acquisition failure report exceeds bounded allowance",
        ));
    }
    report
        .failed_nodes
        .try_reserve(1)
        .map_err(|e| memory::too_large(e.to_string()))?;
    report.selected_nodes += 1;
    report.failed_nodes.push(FailedNode {
        key,
        bounds: [bounds.0, bounds.1, bounds.2, bounds.3],
        stage,
        error,
        cached_candidate: false,
        attempts: 1,
    });
    // A failed unindexed tile may have covered any cell of the requested acquisition. Retain
    // that uncertainty even where another tile contributed a return; never imply open ground.
    for pair in pairs {
        pair.mark_failed_region(bounds, &ctx.cancel)?;
    }
    Ok(())
}

fn build_direct_tile(
    bytes: Vec<u8>,
    spec: &AssetSpec,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut super::super::report::SurfaceBuildReport,
) -> SurfaceResult<()> {
    ctx.check()?;
    if !bytes.starts_with(b"LASF") {
        return Err(malformed(
            "selected asset is not LAS/LAZ; zLAS and other point encodings are unsupported",
        ));
    }
    let meta = metadata(&mut Cursor::new(&bytes), bytes.len() as u64, ctx)?;
    let (transform, vertical) = meta.projection(spec)?;
    let mut reader =
        memory::with_available(memory::available().saturating_sub(meta.retained), || {
            native::reader_cancellable(Cursor::new(bytes), &ctx.cancel)
        })?;
    let expected = reader.header().number_of_points();
    let reader_bytes = native::PointStream::decode_bytes(&reader);
    let allowance = memory::available()
        .saturating_sub(reader_bytes)
        .saturating_sub(meta.retained);
    let mut aggregate = compiler::cpu::NodeAggregate::new(expected, pairs.len(), allowance)?;
    stream_points(
        reader.points(),
        expected,
        (&transform, vertical),
        area,
        pairs,
        &mut aggregate,
        ctx,
    )?;
    ctx.check()?;
    report.selected_nodes += 1;
    report.decoded_nodes += 1;
    report.empty_nodes += u64::from(aggregate.accepted == 0);
    report.accepted_points = report.accepted_points.saturating_add(aggregate.accepted);
    aggregate.commit_cancellable(pairs, &ctx.cancel)
}

/// Bound the ZIP central directory before ZipArchive parses its allocation claims.
/// ZIP64 and multi-disk archives are refused: direct point delivery is deliberately tile-sized.
fn validate_archive(bytes: &[u8]) -> SurfaceResult<()> {
    let start = bytes.len().saturating_sub(65_557);
    let index = (start..bytes.len().saturating_sub(21))
        .rev()
        .find(|&n| {
            bytes[n..].starts_with(b"PK\x05\x06")
                && u16le(bytes, n + 20).is_ok_and(|len| n + 22 + usize::from(len) == bytes.len())
        })
        .ok_or_else(|| malformed("ZIP has no bounded end-of-directory record"))?;
    let end = &bytes[index..];
    if index >= 20 && bytes[index - 20..].starts_with(b"PK\x06\x07") {
        return Err(malformed(
            "ZIP64 point archives exceed the bounded metadata format",
        ));
    }
    let members = usize::from(u16le(end, 10)?);
    let size = u64::from(u32le(end, 12)?);
    let offset = u64::from(u32le(end, 16)?);
    if u16le(end, 4)? != 0 || u16le(end, 6)? != 0 || u16le(end, 8)? != u16le(end, 10)? {
        return Err(malformed("multi-disk ZIP point archives are unsupported"));
    }
    if members == 0 || members > MAX_ARCHIVE_MEMBERS || size > 1024 * 1024 {
        return Err(memory::too_large(
            "ZIP point archive exceeds member or directory limits",
        ));
    }
    endpoint(offset, size, index as u64)?;
    Ok(())
}
fn build_archive(
    bytes: Vec<u8>,
    spec: &AssetSpec,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut super::super::report::SurfaceBuildReport,
) -> SurfaceResult<()> {
    ctx.check()?;
    validate_archive(&bytes)?;
    memory::admit_bytes(memory::native_decode_bytes() + 8 * 1024 * 1024)?;
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(malformed)?;
    if archive.len() > MAX_ARCHIVE_MEMBERS {
        return Err(memory::too_large("too many ZIP point archive members"));
    }
    let mut selected = Vec::new();
    let mut total = 0u64;
    for index in 0..archive.len() {
        ctx.check()?;
        let member = archive.by_index(index).map_err(malformed)?;
        if member.is_dir() {
            continue;
        }
        if member.name().len() > 1024 {
            return Err(malformed("ZIP member name exceeds limit"));
        }
        let name = member.name().to_ascii_lowercase();
        if name.ends_with(".zlas") {
            return Err(malformed("ZIP contains unsupported zLAS point data"));
        }
        if !name.ends_with(".las") && !name.ends_with(".laz") {
            continue;
        }
        if member.encrypted() {
            return Err(malformed("encrypted ZIP point archives are unsupported"));
        }
        if member.size() == 0 || member.size() > MAX_TILE_BYTES as u64 {
            return Err(memory::too_large(
                "ZIP point member exceeds bounded tile size",
            ));
        }
        total = memory::add(total, member.size())?;
        if total > MAX_ARCHIVE_INFLATED {
            return Err(memory::too_large(
                "ZIP point archive exceeds inflated-byte allowance",
            ));
        }
        selected.push((index, member.size() as usize));
    }
    if selected.is_empty() {
        return Err(malformed("ZIP contains no supported LAS/LAZ members"));
    }
    // All members belong to the selected acquisition and are cropped to the same exact AOI.
    // No files are extracted to disk; CRC/length validation finishes before native decode.
    for (index, size) in selected {
        ctx.check()?;
        memory::admit_bytes(memory::add(
            size as u64,
            memory::native_decode_bytes() + 8 * 1024 * 1024,
        )?)?;
        let mut member = archive.by_index(index).map_err(malformed)?;
        let mut data = try_filled_vec(size, 0u8)?;
        for chunk in data.chunks_mut(memory::ENCODED_IO_BYTES as usize) {
            ctx.check()?;
            member.read_exact(chunk).map_err(malformed)?;
        }
        let mut trailing = [0u8; 1];
        if member.read(&mut trailing).map_err(malformed)? != 0 {
            return Err(malformed("ZIP member exceeds its declared length"));
        }
        ctx.check()?;
        memory::with_available(
            memory::available().saturating_sub(data.capacity() as u64 + 8 * 1024 * 1024),
            || build_direct_tile(data, spec, area, ctx, pairs, report),
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct Key {
    depth: u32,
    x: u32,
    y: u32,
    z: u32,
}
#[derive(Clone, Copy, Debug)]
struct Entry {
    key: Key,
    offset: u64,
    size: u64,
    count: i32,
}
fn entry(bytes: &[u8], length: u64) -> SurfaceResult<Entry> {
    let depth = i32le(bytes, 0)?;
    if !(0..=MAX_COPC_DEPTH as i32).contains(&depth) {
        return Err(malformed("invalid COPC node depth"));
    }
    let key = Key {
        depth: depth as u32,
        x: u32le(bytes, 4)?,
        y: u32le(bytes, 8)?,
        z: u32le(bytes, 12)?,
    };
    let side = 1u32 << key.depth;
    if key.x >= side || key.y >= side || key.z >= side {
        return Err(malformed("invalid COPC octree coordinates"));
    }
    let offset = u64le(bytes, 16)?;
    let size = i32le(bytes, 24)?;
    let count = i32le(bytes, 28)?;
    if size < 0
        || count < -1
        || (count != 0 && size == 0)
        || (count == 0 && (size != 0 || offset != 0))
    {
        return Err(malformed("invalid COPC entry size/count"));
    }
    endpoint(offset, size as u64, length)?;
    Ok(Entry {
        key,
        offset,
        size: size as u64,
        count,
    })
}
fn source_request_bounds(
    area: &geometry::RequestGeometry,
    transform: &crs::Transform,
    ctx: &ReadContext,
) -> SurfaceResult<[f64; 4]> {
    let mut bounds = [
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    // Densify local straight edges before projection; include a margin for projection curvature.
    for ring in &area.rings {
        ctx.check()?;
        for (a, b) in ring
            .iter()
            .zip(ring.iter().cycle().skip(1))
            .take(ring.len())
        {
            ctx.check()?;
            for sample in 0..=16 {
                let t = f64::from(sample) / 16.0;
                let (lat, lon) = area
                    .frame
                    .inverse(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t);
                let (x, y) = transform.to_source(lon, lat)?;
                bounds[0] = bounds[0].min(x);
                bounds[1] = bounds[1].max(x);
                bounds[2] = bounds[2].min(y);
                bounds[3] = bounds[3].max(y);
            }
        }
    }
    if bounds.iter().any(|v| !v.is_finite()) {
        return Err(malformed("empty COPC request geometry"));
    }
    let padding = ((bounds[1] - bounds[0]).max(bounds[3] - bounds[2]) * 0.01).max(1e-7);
    bounds[0] -= padding;
    bounds[1] += padding;
    bounds[2] -= padding;
    bounds[3] += padding;
    Ok(bounds)
}
fn overlaps(info: &CopcInfo, key: Key, bounds: [f64; 4]) -> bool {
    let width = 2.0 * info.halfsize / 2f64.powi(key.depth as i32);
    let x = info.center[0] - info.halfsize + f64::from(key.x) * width;
    let y = info.center[1] - info.halfsize + f64::from(key.y) * width;
    x <= bounds[1] && x + width >= bounds[0] && y <= bounds[3] && y + width >= bounds[2]
}
fn depth_for_resolution(
    info: &CopcInfo,
    transform: &crs::Transform,
    area: &geometry::RequestGeometry,
    resolution: f64,
) -> SurfaceResult<u32> {
    // Estimate native spacing at the actual request, not at a remote root cube's centre.
    let (x, y) = transform.to_source(area.frame.origin_lon, area.frame.origin_lat)?;
    let mut distance: f64 = 0.0;
    for (a, b) in [(x + info.spacing, y), (x, y + info.spacing)] {
        let (lon, lat) = transform.to_wgs84(a, b)?;
        distance = distance.max(crate::engine::terrain::haversine_distance_m(
            area.frame.origin_lat,
            area.frame.origin_lon,
            lat,
            lon,
        ));
    }
    if !distance.is_finite() || distance <= 0.0 {
        return Err(malformed("invalid COPC source spacing"));
    }
    Ok((distance / resolution)
        .log2()
        .ceil()
        .clamp(0.0, f64::from(MAX_COPC_DEPTH)) as u32)
}
fn select<R: Read + Seek>(
    reader: &mut R,
    length: u64,
    info: &CopcInfo,
    bounds: [f64; 4],
    depth: u32,
    point_offset: u64,
    ctx: &ReadContext,
) -> SurfaceResult<Vec<Entry>> {
    memory::admit_bytes(MAX_PAGE_BYTES + MAX_HIERARCHY_ENTRIES as u64 * 128)?;
    let mut pending = vec![(
        info.root_offset,
        info.root_size,
        Key {
            depth: 0,
            x: 0,
            y: 0,
            z: 0,
        },
    )];
    let mut pages = HashSet::new();
    let mut nodes = HashSet::new();
    let mut selected = Vec::new();
    let mut total = 0u64;
    let mut entries = 0usize;
    let mut page_ranges = Vec::new();
    while let Some((offset, size, parent)) = pending.pop() {
        ctx.check()?;
        if size == 0
            || !size.is_multiple_of(32)
            || size > MAX_PAGE_BYTES
            || offset < point_offset
            || !pages.insert(offset)
        {
            return Err(malformed("invalid, repeated or cyclic COPC hierarchy page"));
        }
        total = memory::add(total, size)?;
        entries = entries
            .checked_add(size as usize / 32)
            .ok_or_else(|| memory::too_large("COPC hierarchy entry count overflow"))?;
        if total > MAX_HIERARCHY_BYTES || entries > MAX_HIERARCHY_ENTRIES || pages.len() > MAX_NODES
        {
            return Err(memory::too_large(
                "COPC hierarchy walk exceeds bounded allowance",
            ));
        }
        let mut bytes = try_filled_vec(size as usize, 0u8)?;
        read_at(reader, offset, &mut bytes, length)?;
        page_ranges.push((offset, offset + size));
        for (index, raw) in bytes.as_chunks::<32>().0.iter().enumerate() {
            if index.is_multiple_of(1024) {
                ctx.check()?;
            }
            let entry = entry(raw, length)?;
            let difference =
                entry.key.depth.checked_sub(parent.depth).ok_or_else(|| {
                    malformed("COPC hierarchy node lies outside its page subtree")
                })?;
            if entry.key.x >> difference != parent.x
                || entry.key.y >> difference != parent.y
                || entry.key.z >> difference != parent.z
            {
                return Err(malformed(
                    "COPC hierarchy node lies outside its page subtree",
                ));
            }
            if entry.count != 0 && entry.offset < point_offset {
                return Err(malformed("COPC entry aliases header metadata"));
            }
            if entry.count >= 0 && !nodes.insert(entry.key) {
                return Err(malformed("duplicate COPC node"));
            }
            if entry.key.depth > depth || !overlaps(info, entry.key, bounds) {
                continue;
            }
            if entry.count == -1 {
                if pending.len() >= MAX_NODES {
                    return Err(memory::too_large("too many COPC hierarchy pages"));
                }
                pending.push((entry.offset, entry.size, entry.key));
            } else if entry.count > 0 {
                if selected.len() >= MAX_NODES {
                    return Err(memory::too_large(
                        "selected COPC nodes exceed request budget; use a coarser grid",
                    ));
                }
                selected.push(entry);
            }
        }
    }
    // A malicious hierarchy must not decode one byte range repeatedly under different keys.
    selected.sort_by_key(|entry| entry.offset);
    for pair in selected.windows(2) {
        if pair[0].offset + pair[0].size > pair[1].offset {
            return Err(malformed("overlapping COPC point chunks"));
        }
    }
    page_ranges.sort_unstable();
    for pair in page_ranges.windows(2) {
        if pair[0].1 > pair[1].0 {
            return Err(malformed("overlapping COPC hierarchy pages"));
        }
    }
    for entry in &selected {
        ctx.check()?;
        if page_ranges
            .iter()
            .any(|&(start, end)| entry.offset < end && entry.offset + entry.size > start)
        {
            return Err(malformed("COPC point chunk overlaps hierarchy metadata"));
        }
    }
    Ok(selected)
}

/// COPC allows only LAS 1.4 point formats 6/7/8 and LASzip v3 layered items.
/// Validate all allocation-driving item sizes before constructing laz's field decoders.
fn zip_layout(zip: &[u8], header: &las::Header) -> SurfaceResult<(laz::LazVlr, usize, u64)> {
    if zip.len() < 34
        || u16le(zip, 0)? != 3
        || header.version() != las::Version::new(1, 4)
        || !header.point_format().is_compressed
    {
        return Err(malformed(
            "COPC requires LAS 1.4 with layered LASzip compression",
        ));
    }
    let items = usize::from(u16le(zip, 32)?);
    if items == 0 || items > 3 || zip.len() != 34 + items * 6 {
        return Err(malformed("invalid COPC LASzip items"));
    }
    let mut size = 0usize;
    let mut layers = 0usize;
    let mut extra = 0usize;
    let mut kinds = HashSet::new();
    for (index, item) in zip[34..].as_chunks::<6>().0.iter().enumerate() {
        let kind = u16le(item, 0)?;
        let bytes = usize::from(u16le(item, 2)?);
        if u16le(item, 4)? != 3 || !kinds.insert(kind) {
            return Err(malformed(
                "unsupported COPC LASzip version or duplicate item",
            ));
        }
        let (expected, n) = match kind {
            10 if index == 0 => (30, 9),
            11 => (6, 1),
            12 => (8, 2),
            14 if bytes > 0 => {
                extra = bytes;
                (bytes, bytes)
            }
            _ => return Err(malformed("unsupported COPC LASzip item")),
        };
        if bytes != expected {
            return Err(malformed("inconsistent COPC LASzip item length"));
        }
        size += bytes;
        layers += n;
    }
    let format = header.point_format();
    if !format.is_extended
        || format.has_waveform
        || size != usize::from(format.len())
        || !kinds.contains(&10)
        || (format.has_color && !kinds.contains(&11) && !kinds.contains(&12))
        || (!format.has_color && (kinds.contains(&11) || kinds.contains(&12)))
        || (format.has_nir != kinds.contains(&12))
        || (usize::from(format.extra_bytes) != extra)
    {
        return Err(malformed(
            "COPC LASzip items differ from declared point format",
        ));
    }
    let models = memory::add(
        items as u64 * 8 * 1024 * 1024,
        memory::mul(extra, 256 * 1024)?,
    )?;
    if models > memory::NATIVE_CODEC_BYTES {
        return Err(memory::too_large(
            "COPC arithmetic models exceed codec allowance",
        ));
    }
    Ok((
        laz::LazVlr::read_from(zip).map_err(malformed)?,
        layers,
        models,
    ))
}

/// A chunk decoder cannot read or seek outside its validated immutable object range.
struct Chunk<'a, R> {
    reader: &'a mut R,
    start: u64,
    end: u64,
    position: u64,
}
impl<R: Read + Seek> Read for Chunk<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let size = (self.end - self.position).min(bytes.len() as u64) as usize;
        let n = self.reader.read(&mut bytes[..size])?;
        self.position += n as u64;
        Ok(n)
    }
}
impl<R: Read + Seek> Seek for Chunk<'_, R> {
    fn seek(&mut self, seek: SeekFrom) -> std::io::Result<u64> {
        let position = match seek {
            SeekFrom::Start(n) => i128::from(self.start) + i128::from(n),
            SeekFrom::Current(n) => i128::from(self.position) + i128::from(n),
            SeekFrom::End(n) => i128::from(self.end) + i128::from(n),
        };
        if position < i128::from(self.start) || position > i128::from(self.end) {
            return Err(std::io::Error::other(
                "COPC decoder seek outside selected chunk",
            ));
        }
        self.reader.seek(SeekFrom::Start(position as u64))?;
        self.position = position as u64;
        Ok(self.position - self.start)
    }
}
#[derive(Clone, Copy)]
struct CopcDecode<'a> {
    metadata: &'a Metadata,
    layout: &'a (laz::LazVlr, usize, u64),
    projection: (&'a crs::Transform, f64),
    area: &'a geometry::RequestGeometry,
    pairs: &'a [SurfacePair],
    ctx: &'a ReadContext,
}
fn decode_entry<R: Read + Seek>(
    reader: &mut R,
    entry: Entry,
    decode: CopcDecode<'_>,
) -> SurfaceResult<compiler::cpu::NodeAggregate> {
    let CopcDecode {
        metadata,
        layout,
        projection,
        area,
        pairs,
        ctx,
    } = decode;
    ctx.check()?;
    let record = u64::from(metadata.header.point_format().len());
    let mut maxima = try_filled_vec(layout.1, 0u64)?;
    let (end, count) = native::validate_layers(
        reader,
        entry.offset,
        record,
        entry.offset + entry.size,
        &mut maxima,
        layout.2,
    )?;
    if end != entry.offset + entry.size || count != entry.count as u64 {
        return Err(malformed(
            "COPC chunk layer lengths/count differ from hierarchy",
        ));
    }
    memory::admit_bytes(memory::native_decode_bytes())?;
    let allowance = memory::available().saturating_sub(memory::native_decode_bytes());
    let mut aggregate = compiler::cpu::NodeAggregate::new(count, pairs.len(), allowance)?;
    reader
        .seek(SeekFrom::Start(entry.offset))
        .map_err(io_error)?;
    let chunk = Chunk {
        reader,
        start: entry.offset,
        end,
        position: entry.offset,
    };
    let mut decoder = LayeredPointRecordDecompressor::new(chunk);
    decoder
        .set_fields_from(layout.0.items())
        .map_err(malformed)?;
    let mut bytes = try_filled_vec(record as usize, 0u8)?;
    let mut points = Vec::new();
    points
        .try_reserve_exact(memory::CHUNK_POINTS)
        .map_err(|e| memory::too_large(e.to_string()))?;
    for index in 0..count {
        if index.is_multiple_of(1024) {
            ctx.check()?;
        }
        decoder.decompress_next(&mut bytes).map_err(io_error)?;
        let raw = las::raw::Point::read_from(Cursor::new(&bytes), metadata.header.point_format())
            .map_err(las_error)?;
        let point = las::Point::new(raw, metadata.header.transforms());
        if let Some(point) = project(point, projection.0, projection.1, area) {
            points.push(point);
        }
        if points.len() == memory::CHUNK_POINTS {
            aggregate.ingest(pairs, &points, &ctx.cancel)?;
            points.clear();
        }
    }
    ctx.check()?;
    aggregate.ingest(pairs, &points, &ctx.cancel)?;
    Ok(aggregate)
}
#[expect(
    clippy::too_many_arguments,
    reason = "Stream selected points directly into caller-owned accumulators and diagnostics"
)]
#[cfg(test)]
fn build_copc<R: Read + Seek>(
    reader: &mut R,
    length: u64,
    spec: &AssetSpec,
    area: &geometry::RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut super::super::report::SurfaceBuildReport,
) -> SurfaceResult<()> {
    let metadata = metadata(reader, length, ctx)?;
    let info = metadata
        .copc
        .ok_or_else(|| malformed("missing COPC info VLR"))?;
    zip_layout(
        metadata
            .zip
            .as_deref()
            .ok_or_else(|| malformed("missing COPC LASzip VLR"))?,
        &metadata.header,
    )?;
    let (transform, _) = metadata.projection(spec)?;
    let bounds = source_request_bounds(area, &transform, ctx)?;
    let depth = depth_for_resolution(&info, &transform, area, resolution)?;
    let selected = select(
        reader,
        length,
        &info,
        bounds,
        depth,
        metadata.point_offset,
        ctx,
    )?;
    ingest_copc_selection(reader, &metadata, &selected, spec, area, ctx, pairs, report)
}

/// The same sparse-map ceiling as `NodeAggregate::new`, charged before parallel dispatch.
fn copc_aggregate_bytes(entry: Entry, crops: usize) -> u64 {
    (entry.count.max(0) as u64)
        .saturating_mul(crops as u64)
        .min(1_048_576)
        * 96
        + 1024 // HashMap minimum buckets, controls and allocator metadata.
}

/// All encoded blocks stay resident while independent decoders and transactions run.
/// A block that cannot fit this wave is streamed through the original single-reader path.
fn copc_wave_width(entries: &[Entry], workers: usize, available: u64, crops: usize) -> usize {
    let mut held = 0u64;
    entries
        .iter()
        .take(workers)
        .take_while(|&&entry| {
            let Some(next) = held
                .checked_add(entry.size)
                .and_then(|n| n.checked_add(memory::native_decode_bytes()))
                .and_then(|n| n.checked_add(copc_aggregate_bytes(entry, crops)))
            else {
                return false;
            };
            if next > available {
                return false;
            }
            held = next;
            true
        })
        .count()
}

fn decode_copc_wave(
    staged: Vec<(Entry, SurfaceResult<Vec<u8>>)>,
    decode: CopcDecode<'_>,
) -> SurfaceResult<Vec<SurfaceResult<compiler::cpu::NodeAggregate>>> {
    map_copc_wave(staged, decode.ctx, decode.pairs.len(), |entry, bytes| {
        // Buffered objects begin at zero; source-file offsets are invalid here.
        decode_entry(
            &mut Cursor::new(bytes),
            Entry { offset: 0, ..entry },
            decode,
        )
    })
}

fn map_copc_wave<T: Send>(
    staged: Vec<(Entry, SurfaceResult<Vec<u8>>)>,
    ctx: &ReadContext,
    crops: usize,
    decode: impl Fn(Entry, Vec<u8>) -> SurfaceResult<T> + Sync,
) -> SurfaceResult<Vec<SurfaceResult<T>>> {
    use crate::engine::download_tracker;
    ctx.check()?;
    let policy = download_tracker::current_download_policy();
    let task = download_tracker::current_task_cancellation();
    let request = download_tracker::current_request_context();
    let config = runtime::current_config();
    let trace = compiler::capture_trace();
    runtime::cpu_stage(&ctx.cancel, || {
        Ok(staged
            .into_par_iter()
            .map(|(entry, bytes)| {
                let allowance = memory::native_decode_bytes() + copc_aggregate_bytes(entry, crops);
                memory::with_available(allowance, || {
                    download_tracker::with_download_policy(policy, || {
                        runtime::with_config(config, || {
                            let execute = || {
                                ctx.check()?;
                                decode(entry, bytes?)
                            };
                            let execute = || {
                                if let Some(trace) = trace.clone() {
                                    trace.run(execute)
                                } else {
                                    execute()
                                }
                            };
                            let _context =
                                request.clone().map(download_tracker::set_download_context);
                            if let Some(task) = task.clone() {
                                download_tracker::with_task_cancellation(task, execute)
                            } else {
                                execute()
                            }
                        })
                    })
                })
            })
            .collect())
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Stream selected points directly into caller-owned accumulators and diagnostics"
)]
fn ingest_copc_selection<R: Read + Seek>(
    reader: &mut R,
    metadata: &Metadata,
    selected: &[Entry],
    spec: &AssetSpec,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut SurfaceBuildReport,
) -> SurfaceResult<()> {
    let layout = zip_layout(
        metadata
            .zip
            .as_deref()
            .ok_or_else(|| malformed("missing COPC LASzip VLR"))?,
        &metadata.header,
    )?;
    let (transform, vertical) = metadata.projection(spec)?;
    let retained = memory::add(
        metadata.retained,
        memory::mul(selected.len(), std::mem::size_of::<Entry>() + 128)?,
    )?;
    memory::with_available(memory::available().saturating_sub(retained), || {
        let mut position = 0;
        while position < selected.len() {
            ctx.check()?;
            let decode = CopcDecode {
                metadata,
                layout: &layout,
                projection: (&transform, vertical),
                area,
                pairs,
                ctx,
            };
            let width = copc_wave_width(
                &selected[position..],
                runtime::current_config().workers,
                memory::available(),
                pairs.len(),
            );
            let outcomes = if width > 1 {
                let entries = &selected[position..position + width];
                let workspace = entries.iter().try_fold(0u64, |bytes, &entry| {
                    memory::add(
                        bytes,
                        memory::native_decode_bytes() + copc_aggregate_bytes(entry, pairs.len()),
                    )
                })?;
                let mut encoded = 0u64;
                let mut staged = Vec::new();
                staged
                    .try_reserve_exact(width)
                    .map_err(|e| memory::too_large(e.to_string()))?;
                // The range reader remains sequential, preserving its provider limits and
                // cache behavior. Only CPU decoding and projection fan out onto the pool.
                for &entry in entries {
                    ctx.check()?;
                    memory::admit_bytes(memory::add(
                        memory::add(workspace, encoded)?,
                        entry.size,
                    )?)?;
                    let size = usize::try_from(entry.size)
                        .map_err(|_| memory::too_large("COPC block exceeds address space"))?;
                    let mut bytes = try_filled_vec(size, 0u8)?;
                    encoded = memory::add(encoded, bytes.capacity() as u64)?;
                    memory::admit_bytes(memory::add(workspace, encoded)?)?;
                    let result = reader
                        .seek(SeekFrom::Start(entry.offset))
                        .and_then(|_| reader.read_exact(&mut bytes))
                        .map(|()| bytes)
                        .map_err(io_error);
                    staged.push((entry, result));
                }
                decode_copc_wave(staged, decode)?
            } else {
                vec![decode_entry(reader, selected[position], decode)]
            };
            // Indexed parallel collection and serial publication retain source ordering.
            // Malformed chunks never publish partial surface counts.
            for outcome in outcomes {
                let entry = selected[position];
                position += 1;
                ctx.check()?;
                match outcome {
                    Ok(aggregate) => {
                        report.selected_nodes += 1;
                        report.decoded_nodes += 1;
                        report.empty_nodes += u64::from(aggregate.accepted == 0);
                        report.accepted_points =
                            report.accepted_points.saturating_add(aggregate.accepted);
                        aggregate.commit_cancellable(pairs, &ctx.cancel)?;
                    }
                    Err(error) if fatal(&error) => return Err(error),
                    Err(error) => record_failure(
                        report,
                        format!(
                            "{}-{}-{}-{}",
                            entry.key.depth, entry.key.x, entry.key.y, entry.key.z
                        ),
                        union_of(&area.crops),
                        FailureStage::Decode,
                        error,
                        pairs,
                        ctx,
                    )?,
                }
            }
        }
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lidar::report::SurfaceBuildReport;
    const FIXTURE: &[u8] = include_bytes!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/tests/fixtures/lidar/autzen.copc.laz"
    ));
    struct Server {
        base: String,
        stop: std::sync::Arc<AtomicBool>,
        revision: std::sync::Arc<std::sync::atomic::AtomicU64>,
        range_bytes: std::sync::Arc<std::sync::atomic::AtomicU64>,
        missing: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        thread: Option<std::thread::JoinHandle<()>>,
    }
    impl Server {
        fn tiles(tiles: Vec<Vec<u8>>) -> Self {
            use std::io::Write;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            listener.set_nonblocking(true).unwrap();
            let stop = std::sync::Arc::new(AtomicBool::new(false));
            let signal = stop.clone();
            let revision = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
            let entity = revision.clone();
            let range_bytes = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let transferred = range_bytes.clone();
            let missing = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
            let unavailable = missing.clone();
            let thread = std::thread::spawn(move || {
                while !signal.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut socket, _)) => {
                            socket.set_nonblocking(false).unwrap();
                            socket
                                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                                .unwrap();
                            let mut request = [0; 8192];
                            let mut n = 0;
                            while n < request.len()
                                && !request[..n].windows(4).any(|bytes| bytes == b"\r\n\r\n")
                            {
                                match socket.read(&mut request[n..]) {
                                    Ok(0) | Err(_) => break,
                                    Ok(read) => n += read,
                                }
                            }
                            let line = String::from_utf8_lossy(&request[..n]);
                            let request_path = line.split_whitespace().nth(1).unwrap_or("");
                            let index = line
                                .split_whitespace()
                                .nth(1)
                                .and_then(|s| s.trim_matches('/').strip_suffix(".las"))
                                .and_then(|s| s.parse::<usize>().ok());
                            let tile_body = index
                                .filter(|index| *index != unavailable.load(Ordering::Acquire))
                                .and_then(|index| tiles.get(index))
                                .map(Vec::as_slice);
                            let metadata = if request_path.ends_with("/ept.json") {
                                Some(&br#"{"bounds":[-16,-16,-16,16,16,16],"span":16,"points":2,"srs":{"horizontal":"3857","vertical":"5703"}}"#[..])
                            } else if request_path.ends_with("/ept-hierarchy/0-0-0-0.json") {
                                Some(&br#"{"0-0-0-0":2}"#[..])
                            } else {
                                None
                            };
                            let body = metadata.or(tile_body);
                            let (status, body) = body
                                .map_or(("404 Not Found", &b"missing"[..]), |body| {
                                    ("200 OK", body)
                                });
                            let range = line
                                .lines()
                                .find_map(|line| {
                                    line.to_ascii_lowercase()
                                        .strip_prefix("range: bytes=")
                                        .map(str::to_owned)
                                })
                                .and_then(|range| {
                                    let (a, b) = range.trim().split_once('-')?;
                                    Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?))
                                });
                            let version = entity.load(Ordering::Acquire);
                            if let Some((start, end)) = range.filter(|&(start, end)| {
                                status == "200 OK" && start <= end && end < body.len()
                            }) {
                                if end > start {
                                    transferred
                                        .fetch_add((end - start + 1) as u64, Ordering::Relaxed);
                                }
                                let _ = write!(
                                    socket,
                                    "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nETag: \"v{version}\"\r\nConnection: close\r\n\r\n",
                                    end - start + 1,
                                    body.len()
                                );
                                let _ = socket.write_all(&body[start..=end]);
                            } else {
                                let _ = write!(
                                    socket,
                                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nETag: \"v{version}\"\r\nConnection: close\r\n\r\n",
                                    body.len()
                                );
                                let _ = socket.write_all(body);
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2))
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base,
                stop,
                revision,
                range_bytes,
                missing,
                thread: Some(thread),
            }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            self.thread.take().unwrap().join().unwrap();
        }
    }
    fn tile(points: &[(f64, f64, u8)]) -> Vec<u8> {
        let mut builder = las::Builder::from((1, 4));
        builder.point_format = las::point::Format::new(6).unwrap();
        builder.transforms.x.scale = 1e-8;
        builder.transforms.y.scale = 1e-8;
        let mut writer =
            las::Writer::new(Cursor::new(Vec::new()), builder.into_header().unwrap()).unwrap();
        for &(x, z, class) in points {
            writer
                .write_point(las::Point {
                    x,
                    y: 0.0,
                    z,
                    classification: las::point::Classification::new(class).unwrap(),
                    gps_time: Some(0.0),
                    return_number: 1,
                    number_of_returns: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        writer.into_inner().unwrap().into_inner()
    }
    #[test]
    fn grouped_tiles_share_ground_transition_and_finish_once() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let server = Server::tiles(vec![
            tile(&[(-0.00004, 80.0, 1)]),
            tile(&[(0.00004, 3.0, 2), (0.00004, 20.0, 6)]),
        ]);
        let ctx = context();
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(0.0, 0.0),
            rings: vec![vec![
                (-10.0, -10.0),
                (10.0, -10.0),
                (10.0, 10.0),
                (-10.0, 10.0),
            ]],
            crops: vec![(-10.0, 10.0, -10.0, 10.0)],
        };
        let mut assets = Vec::new();
        for index in 0..2 {
            let mut spec = AssetSpec::new(format!("{}/{index}.las", server.base));
            spec.epsg = Some(4326);
            spec.vertical_scale_m = Some(1.0);
            assets.push(RemoteAsset {
                id: index.to_string(),
                acquisition_id: "survey".into(),
                year: 2025,
                kind: AssetKind::Las,
                surface: spec,
                ground: None,
                bbox: None,
            });
        }
        let build = build_assets(&assets, &area, 1.0, &ctx).unwrap();
        assert_eq!(
            (
                build.report.selected_nodes,
                build.report.decoded_nodes,
                build.report.accepted_points
            ),
            (2, 2, 3)
        );
        assert!(build.report.failed_nodes.is_empty());
        let pair = &build.pairs[0];
        assert!(pair.has_classified_ground);
        assert_eq!(
            pair.occupancy
                .total
                .iter()
                .map(|v| u64::from(*v))
                .sum::<u64>(),
            3
        );
        let left = pair
            .support
            .cells
            .iter()
            .find(|cell| cell.surface_returns == 1)
            .unwrap();
        assert_eq!(
            left.ground_returns, 0,
            "unclassified minima from the first tile must not become observed ground"
        );
        assets[1].surface.url = format!("{}/missing.las", server.base);
        let partial = build_assets(&assets, &area, 1.0, &ctx).unwrap();
        assert_eq!(partial.report.selected_nodes, 2);
        assert_eq!(partial.report.decoded_nodes, 1);
        assert_eq!(partial.report.failed_nodes.len(), 1);
        assert_eq!(partial.report.accepted_points, 1);
    }
    #[test]
    fn frozen_copc_plan_prefetches_selected_dependencies_and_refuses_changed_entity() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let server = Server::tiles(vec![FIXTURE.to_vec()]);
        let ctx = context();
        let area = fixture_area(&ctx);
        let asset = RemoteAsset {
            id: "fixture".into(),
            acquisition_id: "survey".into(),
            year: 2025,
            kind: AssetKind::Copc,
            surface: AssetSpec::new(format!("{}/0.las", server.base)),
            ground: None,
            bbox: None,
        };
        let plan = plan_assets(&[asset], &area, 10.0, &ctx).unwrap();
        assert_eq!(plan.dependencies().len(), 1, "{plan:?}");
        assert!(
            plan.dependencies()[0]
                .compressed_bytes
                .is_some_and(|size| size > 0)
        );
        assert!(plan.retained_bytes() > 0);
        assert_ne!(plan.integrity_digest(), [0; 32]);
        let mut ready = Vec::new();
        assert_eq!(
            prefetch(&plan, &ctx, |id| ready.push(id.to_owned())).unwrap(),
            1
        );
        assert_eq!(ready, [plan.dependencies()[0].id.clone()]);
        assert!(plan.dependency_cached(&ready[0]));
        let build = build_planned(&plan, &area, 10.0, &ctx).unwrap();
        assert_eq!(build.report.decoded_nodes, 1, "{:?}", build.report);
        assert!(build.report.accepted_points > 0);
        assert!(build_planned(&plan, &area, 20.0, &ctx).is_err());
        server.revision.store(2, Ordering::Release);
        let changed = build_planned(&plan, &area, 10.0, &ctx).unwrap();
        assert_eq!(changed.report.accepted_points, 0);
        assert_eq!(changed.report.failed_nodes.len(), 1);
        assert!(
            changed.report.failed_nodes[0]
                .error
                .detail
                .contains("changed since selection")
        );
        assert_eq!(
            prefetch(&plan, &ctx, |_| panic!(
                "changed entity cannot report cached readiness"
            ))
            .unwrap(),
            0
        );
    }
    fn separated_copc_fixture() -> Vec<u8> {
        // Separate metadata pages from the tiny point chunk so planning's bounded range
        // read-ahead cannot accidentally make the entire point dependency a cache hit.
        let point = u32le(FIXTURE, 96).unwrap() as usize;
        let evlr = u64le(FIXTURE, 235).unwrap() as usize;
        let root = u64le(FIXTURE, 469).unwrap() as usize;
        let before = 16 * 1024;
        let after = 32 * 1024;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&FIXTURE[..point]);
        bytes.resize(bytes.len() + before, 0);
        bytes.extend_from_slice(&FIXTURE[point..evlr]);
        bytes.resize(bytes.len() + after, 0);
        bytes.extend_from_slice(&FIXTURE[evlr..]);
        bytes[96..100].copy_from_slice(&((point + before) as u32).to_le_bytes());
        bytes[235..243].copy_from_slice(&((evlr + before + after) as u64).to_le_bytes());
        bytes[469..477].copy_from_slice(&((root + before + after) as u64).to_le_bytes());
        let chunk = u64le(FIXTURE, root + 16).unwrap();
        bytes[root + before + after + 16..root + before + after + 24]
            .copy_from_slice(&(chunk + before as u64).to_le_bytes());
        let table = i64::from_le_bytes(FIXTURE[point..point + 8].try_into().unwrap());
        if table > 0 {
            bytes[point + before..point + before + 8]
                .copy_from_slice(&(table + before as i64).to_le_bytes());
        }
        bytes
    }
    #[test]
    fn global_remote_plan_unions_shared_payload_once_and_reuses_prefetched_bytes() {
        use crate::engine::lidar::{PairRequest, Terminal, catalog, plan};
        use crate::engine::propagation::DsmSource;
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let server = Server::tiles(vec![separated_copc_fixture()]);
        let ctx = context();
        let area = fixture_area(&ctx);
        let asset = RemoteAsset {
            id: "fixture".into(),
            acquisition_id: "survey".into(),
            year: 2025,
            kind: AssetKind::Copc,
            surface: AssetSpec::new(format!("{}/0.las", server.base)),
            ground: None,
            bbox: None,
        };
        let execution = std::sync::Arc::new(
            plan_assets(std::slice::from_ref(&asset), &area, 10.0, &ctx).unwrap(),
        );
        assert_eq!(execution.dependencies().len(), 1);
        assert!(!execution.dependency_cached(&execution.dependencies()[0].id));
        let rings: Vec<Vec<_>> = area
            .rings
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&(x, y)| {
                        let (lat, lon) = area.frame.inverse(x, y);
                        (lon, lat)
                    })
                    .collect()
            })
            .collect();
        let terminal = |id: &str| Terminal {
            node_id: id.into(),
            name: id.into(),
            lat: area.frame.origin_lat,
            lon: area.frame.origin_lon,
            height_agl_m: 20.0,
        };
        let request = PairRequest {
            label: "remote fixture".into(),
            corridor_spans: vec![(0.0, 1.0)],
            a: terminal("a"),
            b: terminal("b"),
            distance_m: 0.0,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: Some("copc-fixture".into()),
            catalog_revision: Some([7; 32]),
            corridor_half_width_m: 1000.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 10.0,
            surface_footprints_only: true,
            clutter_footprints: rings.clone(),
        };
        request.validate().unwrap();
        let request_plan = plan::RequestPlan {
            request,
            geometry: area.clone(),
            remote: Some(std::sync::Arc::new(
                crate::engine::lidar::remote::Discovery {
                    assets: vec![asset.clone()],
                    complete: true,
                    notes: Vec::new(),
                },
            )),
            remote_points: vec![Some(execution.clone())],
            remote_rasters: Vec::new(),
            coverage: catalog::CorridorCoverage {
                acquisitions: vec![catalog::Acquisition {
                    id: "survey".into(),
                    year: 2025,
                    ept_url: asset.surface.url,
                    source: DsmSource::Usgs3dep,
                    rings,
                    polygons: Vec::new(),
                    point_count: Some(107),
                }],
                covered_fraction: 1.0,
                catalog_complete: true,
            },
            acquisitions: vec![Ok(None)],
        };
        let requests = [
            Some(std::sync::Arc::new(request_plan.clone())),
            Some(std::sync::Arc::new(request_plan)),
        ];
        let union = plan::plan_resolved(&requests, &ctx.cancel).unwrap();
        assert_eq!(union.total_tiles(), 1);
        assert_eq!(union.missing_tiles(), 1);
        assert_eq!(union.per_request[0].missing, union.per_request[1].missing);
        assert_eq!(
            union.per_request[0].missing,
            [execution.dependencies()[0].id.clone()]
        );
        let mut initial_progress = None;
        let mut final_progress = None;
        let mut last_error = None;
        let warmed = plan::prefetch_for_download_generation(
            &union,
            &ctx.cancel,
            ctx.generation,
            |progress| {
                let batch = crate::engine::download_tracker::get_active_downloads()
                    .into_iter()
                    .find(|row| row.download_type == "LiDAR tile downloads");
                let batch = batch.expect("the queued prefetch must have a Downloads row");
                let work = batch.work.expect("the row must show the entire queue");
                assert_eq!(work.ready, progress.done);
                assert_eq!(work.total, progress.total);
                assert_eq!(
                    work.pending(),
                    progress.total - progress.done - progress.failed
                );
                if work.ready > 0 {
                    assert!(
                        batch.bytes_downloaded > 0,
                        "the same row must track HTTP bytes"
                    );
                }
                initial_progress.get_or_insert((progress.done, progress.total));
                final_progress = Some((progress.done, progress.total, progress.failed));
                last_error = progress.last_error.clone();
            },
        )
        .unwrap();
        assert_eq!(warmed, 1, "{last_error:?}");
        assert_eq!(initial_progress, Some((0, 1)));
        assert_eq!(final_progress, Some((1, 1, 0)));
        assert!(execution.dependency_cached(&execution.dependencies()[0].id));
        let transferred = server.range_bytes.load(Ordering::Acquire);
        let build = build_planned(&execution, &area, 10.0, &ctx).unwrap();
        assert_eq!(build.report.decoded_nodes, 1);
        assert!(build.report.accepted_points > 0);
        assert_eq!(
            server.range_bytes.load(Ordering::Acquire),
            transferred,
            "planned decode must reuse the warmed compressed point range"
        );
    }
    #[test]
    fn remote_prefetch_reports_nonfatal_failure_and_continues_other_assets() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let server = Server::tiles(vec![FIXTURE.to_vec(), FIXTURE.to_vec()]);
        let ctx = context();
        let area = fixture_area(&ctx);
        let assets: Vec<_> = (0..2)
            .map(|index| RemoteAsset {
                id: index.to_string(),
                acquisition_id: "survey".into(),
                year: 2025,
                kind: AssetKind::Las,
                surface: AssetSpec::new(format!("{}/{index}.las", server.base)),
                ground: None,
                bbox: None,
            })
            .collect();
        let plan = plan_assets(&assets, &area, 10.0, &ctx).unwrap();
        assert_eq!(plan.dependencies().len(), 2);
        server.missing.store(0, Ordering::Release);
        let wanted = plan
            .dependencies()
            .iter()
            .map(|dependency| dependency.id.clone())
            .collect();
        let mut failed = Vec::new();
        let mut ready = Vec::new();
        let count = prefetch_selected_progress(&plan, &wanted, &ctx, |id, error| {
            if let Some(error) = error {
                failed.push((id.to_owned(), error));
            } else {
                ready.push(id.to_owned());
            }
        })
        .unwrap();
        assert_eq!(count, 1);
        assert_eq!(failed.len(), 1);
        assert_eq!(ready, [plan.dependencies()[1].id.clone()]);
        assert!(plan.dependency_cached(&ready[0]));
    }
    #[test]
    fn paired_xyz_archives_freeze_prefetch_and_build_without_duplicate_surface_counts() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let transform = crs::Transform::new(26915).unwrap();
        let (x, y) = transform.to_source(-91.14, 30.45).unwrap();
        let raw = csv_pair::tests::archive(&format!(
            "x,y,z\n{:.8},{:.8},10\n{:.8},{:.8},20\n",
            x + 1.0,
            y + 1.0,
            x + 1.0,
            y + 1.0
        ));
        let ground = csv_pair::tests::archive(&format!("{:.8},{:.8},3\n", x + 1.0, y + 1.0));
        let server = Server::tiles(vec![raw, ground]);
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(30.45, -91.14),
            rings: vec![vec![
                (-10.0, -10.0),
                (10.0, -10.0),
                (10.0, 10.0),
                (-10.0, 10.0),
            ]],
            crops: vec![(-10.0, 10.0, -10.0, 10.0)],
        };
        let ctx = context();
        let mut surface = AssetSpec::new(format!("{}/0.las", server.base));
        surface.epsg = Some(26915);
        surface.vertical_scale_m = Some(0.3048);
        surface.vertical_datum = Some("NAVD88 GEOID99".into());
        let mut edited = surface.clone();
        edited.url = format!("{}/1.las", server.base);
        let asset = RemoteAsset {
            id: "paired XYZ fixture".into(),
            acquisition_id: "survey".into(),
            year: 2000,
            kind: AssetKind::CsvPair,
            surface,
            ground: Some(edited),
            bbox: None,
        };
        let plan = plan_assets(&[asset], &area, 1.0, &ctx).unwrap();
        assert_eq!(plan.dependencies().len(), 2);
        assert_eq!(prefetch(&plan, &ctx, |_| {}).unwrap(), 2);
        let build = build_planned(&plan, &area, 1.0, &ctx).unwrap();
        assert!(build.report.failed_nodes.is_empty(), "{:?}", build.report);
        assert_eq!(
            (
                build.report.selected_nodes,
                build.report.decoded_nodes,
                build.report.accepted_points
            ),
            (2, 2, 3)
        );
        let pair = &build.pairs[0];
        assert_eq!(
            pair.support
                .cells
                .iter()
                .map(|cell| u64::from(cell.surface_returns))
                .sum::<u64>(),
            2
        );
        assert_eq!(
            pair.support
                .cells
                .iter()
                .map(|cell| u64::from(cell.ground_returns))
                .sum::<u64>(),
            1
        );
        assert!(
            pair.try_density()
                .unwrap()
                .percent
                .iter()
                .all(|value| *value == geometry::DENSITY_NODATA)
        );
    }
    #[test]
    fn large_remote_zip_selects_only_intersecting_member_and_reuses_frozen_ranges() {
        use std::io::Write;
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "near.las",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&tile(&[(0.00004, 10.0, 2)])).unwrap();
        writer
            .start_file(
                "distant.las",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Stored),
            )
            .unwrap();
        writer.write_all(&tile(&[(1.0, 999.0, 2)])).unwrap();
        let small = writer.finish().unwrap().into_inner();
        let eocd = small.len() - 22;
        let central = u32le(&small, eocd + 16).unwrap() as usize;
        // A large unused gap is valid ZIP padding and exercises a county-sized container
        // without requiring a large point payload or any whole-container HTTP response.
        let gap = MAX_TILE_BYTES + 4096;
        let mut bytes = Vec::with_capacity(small.len() + gap);
        bytes.extend_from_slice(&small[..central]);
        bytes.resize(bytes.len() + gap, 0);
        bytes.extend_from_slice(&small[central..]);
        bytes[eocd + gap + 16..eocd + gap + 20]
            .copy_from_slice(&((central + gap) as u32).to_le_bytes());
        assert!(bytes.len() > MAX_TILE_BYTES);
        let server = Server::tiles(vec![bytes]);
        let ctx = context();
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(0.0, 0.0),
            rings: vec![vec![
                (-10.0, -10.0),
                (10.0, -10.0),
                (10.0, 10.0),
                (-10.0, 10.0),
            ]],
            crops: vec![(-10.0, 10.0, -10.0, 10.0)],
        };
        let mut spec = AssetSpec::new(format!("{}/0.las", server.base));
        spec.epsg = Some(4326);
        spec.vertical_scale_m = Some(1.0);
        let asset = RemoteAsset {
            id: "county archive".into(),
            acquisition_id: "survey".into(),
            year: 2025,
            kind: AssetKind::Las,
            surface: spec,
            ground: None,
            bbox: None,
        };
        let plan = plan_assets(&[asset], &area, 1.0, &ctx).unwrap();
        assert_eq!(plan.dependencies().len(), 1, "{plan:?}");
        assert!(
            plan.retained_bytes() < 1024 * 1024,
            "directory decoder workspace is not retained plan memory"
        );
        assert!(
            server.range_bytes.load(Ordering::Acquire) < 4 * 1024 * 1024,
            "planning downloaded the container instead of bounded member headers"
        );
        assert_eq!(prefetch(&plan, &ctx, |_| {}).unwrap(), 1);
        assert!(plan.dependency_cached(&plan.dependencies()[0].id));
        let before = server.range_bytes.load(Ordering::Acquire);
        let build = build_planned(&plan, &area, 1.0, &ctx).unwrap();
        assert!(build.report.failed_nodes.is_empty(), "{:?}", build.report);
        assert_eq!(
            (build.report.decoded_nodes, build.report.accepted_points),
            (1, 1)
        );
        assert!(!build.pairs[0].dsm.data.iter().any(|value| *value > 100.0));
        let warm = build_planned(&plan, &area, 1.0, &ctx).unwrap();
        assert_eq!(warm.report, build.report);
        assert_eq!(
            server.range_bytes.load(Ordering::Acquire),
            before,
            "warm selective ZIP read transferred another payload"
        );
        server.revision.store(2, Ordering::Release);
        let changed = build_planned(&plan, &area, 1.0, &ctx).unwrap();
        assert_eq!(changed.report.decoded_nodes, 0);
        assert_eq!(changed.report.failed_nodes.len(), 1);
    }
    #[test]
    fn ept_declared_vertical_authority_and_schema_units_do_not_follow_xy_units() {
        assert_eq!(
            ept_vertical_scale(&serde_json::json!({"srs":{"horizontal":"2926","vertical":"5703"}}))
                .unwrap(),
            Some(1.0)
        );
        assert!(
            (ept_vertical_scale(&serde_json::json!({"srs":{"horizontal":"3857","vertical":6360}}))
                .unwrap()
                .unwrap()
                - 1200.0 / 3937.0)
                .abs()
                < 1e-14
        );
        assert_eq!(
            ept_vertical_scale(&serde_json::json!({"schema":[{"name":"Z","unit":"metre"}]}))
                .unwrap(),
            Some(1.0)
        );
        assert_eq!(
            ept_vertical_scale(&serde_json::json!({"srs":{"horizontal":"3857"}})).unwrap(),
            None
        );
        assert!(
            ept_vertical_scale(&serde_json::json!({"schema":[{"name":"Z","unit":"mystery"}]}))
                .is_err()
        );
    }
    #[test]
    fn ept_metadata_overrides_preserve_cached_header_hierarchy_and_full_usgs_object_path() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let ctx = context();
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(0.0, 0.0),
            rings: vec![vec![(-8.0, -8.0), (8.0, -8.0), (8.0, 8.0), (-8.0, 8.0)]],
            crops: vec![(-8.0, 8.0, -8.0, 8.0)],
        };
        let mut spec =
            AssetSpec::new("https://s3-us-west-2.amazonaws.com/usgs-lidar-public/project/ept.json");
        for (name,bytes) in [("ept",&br#"{"bounds":[-16,-16,-16,16,16,16],"span":16,"points":2,"srs":{"horizontal":"3857","vertical":"5703"}}"#[..]),("0-0-0-0",&br#"{"0-0-0-0":2}"#[..])] {
            let path=crate::engine::lidar::cache::dataset_document_path(&base_url_of(&spec.url),name).unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();std::fs::write(path,bytes).unwrap();
        }
        spec.mirrors = Some(vec![crate::engine::geodata_sources::MirrorEndpoint::new(
            "local mirror",
            "https://mirror.example/{path}",
        )]);
        let plan = ept_plan(&spec, &area, 1.0, &ctx).unwrap();
        assert_eq!(plan.tiles.len(), 1);
        assert_eq!(plan.vertical_scale_m, 1.0);
        let urls = crate::engine::lidar::mirrors::asset_urls(
            &plan.base_url,
            "ept-data/0-0-0-0.laz",
            plan.asset_mirrors.as_deref(),
        );
        assert_eq!(
            urls,
            ["https://mirror.example/usgs-lidar-public/project/ept-data/0-0-0-0.laz"]
        );
        // Disabled endpoints still admit a fully cached descriptor and hierarchy.
        spec.mirrors = Some(Vec::new());
        assert_eq!(ept_plan(&spec, &area, 1.0, &ctx).unwrap().tiles.len(), 1);
    }
    #[test]
    fn ept_cached_metadata_allocation_and_cancellation_are_bounded() {
        let file = tempfile::NamedTempFile::new().unwrap();
        file.as_file()
            .set_len(MAX_EPT_DOCUMENT_BYTES as u64 + 1)
            .unwrap();
        assert_eq!(
            read_dataset_document(file.path(), &AtomicBool::new(false))
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        assert_eq!(
            read_dataset_document(file.path(), &AtomicBool::new(true))
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
    }
    #[test]
    fn legacy_ept_header_serialization_keeps_the_original_fingerprint_shape() {
        let old: EptHeader = serde_json::from_value(serde_json::json!({"bounds":[-16,-16,-16,16,16,16],"span":16,"points":2,"srs":{"authority":"EPSG","horizontal":"3857"}})).unwrap();
        let mut with_wkt = old.clone();
        with_wkt.srs.wkt = Some(r#"PROJCS["Mercator",AUTHORITY["EPSG","3857"]]"#.into());
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            serde_json::to_value(&with_wkt).unwrap()
        );
        assert!(with_wkt.srs.wkt.is_some());
    }
    #[test]
    #[ignore = "requires public Microsoft STAC/SAS/COPC network reads; set RIDGECAST_LIVE_LIDAR=1"]
    fn live_microsoft_copc_discovery_plan_prefetch_build_and_warm_reuse() {
        assert_eq!(std::env::var("RIDGECAST_LIVE_LIDAR").as_deref(), Ok("1"));
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _cache = crate::engine::lidar::cache::TestRootRestore::replace(scratch.path());
        let area = geometry::RequestGeometry {
            frame: LocalFrame::centered(38.478_089_44, -81.712_507_91),
            rings: vec![vec![
                (-10.0, -10.0),
                (10.0, -10.0),
                (10.0, 10.0),
                (-10.0, 10.0),
            ]],
            crops: vec![(-10.0, 10.0, -10.0, 10.0)],
        };
        let bounds = crate::engine::lidar::remote::area_bounds(&area);
        let ctx = ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::current_download_generation(),
            bounds,
        };
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(concat!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        let source = catalog.source("microsoft-3dep-copc").unwrap();
        let before = io::successful_response_bytes();
        let discovery = crate::engine::lidar::remote::discovery::discover_in_catalog(
            source,
            &catalog,
            [bounds.west, bounds.south, bounds.east, bounds.north],
            &ctx,
        )
        .expect("public Microsoft STAC discovery");
        assert!(
            !discovery.assets.is_empty(),
            "known-covered West Virginia sample has no current COPC assets"
        );
        let acquisition = discovery.assets[0].acquisition_id.clone();
        let assets: Vec<_> = discovery
            .assets
            .iter()
            .filter(|asset| asset.acquisition_id == acquisition)
            .cloned()
            .collect();
        assert!(assets.iter().all(|asset| asset.kind == AssetKind::Copc));
        let after_discovery = io::successful_response_bytes();
        let plan = plan_assets(&assets, &area, 2.0, &ctx).unwrap();
        assert_eq!(plan.planning_failures(), 0, "{plan:?}");
        let selected_bytes: u64 = plan
            .dependencies()
            .iter()
            .map(|dependency| dependency.compressed_bytes.expect("COPC range length"))
            .sum();
        assert!(
            selected_bytes > 0 && selected_bytes <= 32 * 1024 * 1024,
            "live witness exceeds its 32 MiB compressed-point allowance"
        );
        let after_plan = io::successful_response_bytes();
        let wanted = plan
            .dependencies()
            .iter()
            .map(|dependency| dependency.id.clone())
            .collect();
        let mut failures = Vec::new();
        let warmed = prefetch_selected_progress(&plan, &wanted, &ctx, |_, error| {
            if let Some(error) = error {
                failures.push(error);
            }
        })
        .unwrap();
        assert!(failures.is_empty(), "{failures:?}");
        assert_eq!(warmed, plan.dependencies().len());
        assert!(
            plan.dependencies()
                .iter()
                .all(|dependency| plan.dependency_cached(&dependency.id))
        );
        let after_prefetch = io::successful_response_bytes();
        let build = build_planned(&plan, &area, 2.0, &ctx).unwrap();
        let after_build = io::successful_response_bytes();
        let warm = build_planned(&plan, &area, 2.0, &ctx).unwrap();
        let after_warm = io::successful_response_bytes();
        let report = serde_json::json!({"source":"microsoft-3dep-copc","acquisition":acquisition,"assets":assets.len(),"catalog_complete":discovery.complete,"crop_metres":20,"resolution_m":2,"selected_dependencies":plan.dependencies().len(),"selected_compressed_bytes":selected_bytes,"successful_response_body_bytes":{"discovery":after_discovery-before,"planning":after_plan-after_discovery,"prefetch":after_prefetch-after_plan,"build":after_build-after_prefetch,"warm_build":after_warm-after_build},"build":build.report,"warm_build":warm.report});
        std::fs::create_dir_all("target/test-reports").unwrap();
        std::fs::write(
            "target/test-reports/live-microsoft-copc.json",
            serde_json::to_vec_pretty(&report).unwrap(),
        )
        .unwrap();
        println!("{report}");
        assert!(build.report.failed_nodes.is_empty(), "{:?}", build.report);
        assert!(build.report.decoded_nodes > 0 && build.report.accepted_points > 0);
        assert_eq!(build.report, warm.report);
        assert!(
            after_build - after_prefetch <= assets.len() as u64,
            "cold build transferred point payload after prefetch"
        );
        assert!(
            after_warm - after_build <= assets.len() as u64,
            "warm build transferred point payload"
        );
    }
    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::current_download_generation(),
            bounds: crate::engine::terrain::RasterBounds {
                west: -124.0,
                east: -122.0,
                south: 43.0,
                north: 45.0,
            },
        }
    }
    fn fixture_area(ctx: &ReadContext) -> geometry::RequestGeometry {
        let meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, ctx).unwrap();
        let (transform, _) = meta
            .projection(&AssetSpec::new("https://fixture.invalid/autzen.copc.laz"))
            .unwrap();
        let bounds = meta.header.bounds();
        let (lon, lat) = transform
            .to_wgs84(
                (bounds.min.x + bounds.max.x) / 2.0,
                (bounds.min.y + bounds.max.y) / 2.0,
            )
            .unwrap();
        geometry::RequestGeometry {
            frame: LocalFrame::centered(lat, lon),
            rings: vec![vec![
                (-1000.0, -1000.0),
                (1000.0, -1000.0),
                (1000.0, 1000.0),
                (-1000.0, 1000.0),
            ]],
            crops: vec![(-1000.0, 1000.0, -1000.0, 1000.0)],
        }
    }
    fn compare(a: &[SurfacePair], b: &[SurfacePair]) {
        for (a, b) in a.iter().zip(b) {
            assert_eq!(a.dsm.data, b.dsm.data);
            assert_eq!(a.dtm.data, b.dtm.data);
            assert_eq!(a.support.cells, b.support.cells);
            assert_eq!(a.occupancy.total, b.occupancy.total);
            assert_eq!(a.occupancy.bare, b.occupancy.bare);
            assert_eq!(a.has_classified_ground, b.has_classified_ground);
        }
    }
    #[test]
    fn copc_wave_admits_all_workers_and_charges_encoded_codec_and_aggregates() {
        let sample = Entry {
            key: Key {
                depth: 0,
                x: 0,
                y: 0,
                z: 0,
            },
            offset: 0,
            size: 1024,
            count: 10,
        };
        let selected = vec![sample; 40];
        let slot = memory::native_decode_bytes() + sample.size + copc_aggregate_bytes(sample, 1);
        assert_eq!(copc_wave_width(&selected, 32, 32 * slot, 1), 32);
        assert_eq!(copc_wave_width(&selected, 32, 3 * slot - 1, 1), 2);
        assert_eq!(copc_wave_width(&selected, 32, slot - 1, 1), 0);
        assert_eq!(copc_wave_width(&selected[..3], 32, u64::MAX, 1), 3);
        assert_eq!(copc_wave_width(&[], 32, u64::MAX, 1), 0);
        let mut huge = sample;
        huge.size = u64::MAX;
        assert_eq!(copc_wave_width(&[huge], 32, u64::MAX, 1), 0);
    }
    #[test]
    fn copc_wave_uses_shared_workers_and_propagates_memory_policy_and_task() {
        use crate::engine::download_tracker;
        use std::sync::atomic::{AtomicU64, AtomicUsize};
        // The context captures the process-wide Cancel All generation.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = context();
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(4);
        let task = std::sync::Arc::new(AtomicU64::new(1));
        let active = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        runtime::with_config(
            runtime::CompileConfig {
                workers,
                ..Default::default()
            },
            || {
                download_tracker::with_task_cancellation(task.clone(), || {
                    download_tracker::with_cached_downloads_only(|| {
                        let staged = (0..32)
                            .map(|index| {
                                (
                                    Entry {
                                        key: Key {
                                            depth: 0,
                                            x: 0,
                                            y: 0,
                                            z: 0,
                                        },
                                        offset: index,
                                        size: 0,
                                        count: 10,
                                    },
                                    Ok(Vec::new()),
                                )
                            })
                            .collect();
                        let outcomes = map_copc_wave(staged, &ctx, 1, |entry, _| {
                            assert_eq!(runtime::current_config().workers, workers);
                            assert_eq!(
                                memory::available(),
                                memory::native_decode_bytes() + copc_aggregate_bytes(entry, 1)
                            );
                            assert!(download_tracker::current_download_policy().cached_only);
                            assert!(std::sync::Arc::ptr_eq(
                                &download_tracker::current_task_cancellation().unwrap(),
                                &task,
                            ));
                            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                            peak.fetch_max(current, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(2));
                            active.fetch_sub(1, Ordering::SeqCst);
                            Ok(entry.offset)
                        })
                        .unwrap();
                        assert_eq!(
                            outcomes
                                .into_iter()
                                .collect::<SurfaceResult<Vec<_>>>()
                                .unwrap(),
                            (0..32).collect::<Vec<_>>()
                        );
                    });
                });
            },
        );
        assert!(peak.load(Ordering::SeqCst) <= workers);
        if workers > 1 {
            assert!(peak.load(Ordering::SeqCst) > 1);
        }
        ctx.cancel.store(true, Ordering::Release);
        assert_eq!(
            map_copc_wave::<()>(Vec::new(), &ctx, 1, |_, _| panic!("canceled decoder ran"))
                .unwrap_err()
                .code,
            SurfaceErrorCode::Canceled
        );
    }

    #[test]
    fn copc_buffered_waves_match_serial_and_low_memory_with_bad_block_rollback() {
        // The read context captures Cancel All's global generation. Keep other
        // tests' offline/cancel transitions out of this parallel decode trial.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = context();
        let area = fixture_area(&ctx);
        let spec = AssetSpec::new("https://fixture.invalid/autzen.copc.laz");
        let meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx).unwrap();
        let info = meta.copc.unwrap();
        let root = entry(
            &FIXTURE[info.root_offset as usize..info.root_offset as usize + 32],
            FIXTURE.len() as u64,
        )
        .unwrap();
        assert!(root.offset > 0);
        let mut selected = vec![root; 12];
        selected[3].count += 1; // Valid bytes whose declared count is corrupt.
        let build = |workers, allowance| {
            runtime::with_config(
                runtime::CompileConfig {
                    workers,
                    ..Default::default()
                },
                || {
                    memory::with_available(allowance, || {
                        let mut pairs = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
                        let mut report = SurfaceBuildReport::default();
                        ingest_copc_selection(
                            &mut Cursor::new(FIXTURE),
                            &meta,
                            &selected,
                            &spec,
                            &area,
                            &ctx,
                            &mut pairs,
                            &mut report,
                        )
                        .unwrap();
                        (pairs, report)
                    })
                },
            )
        };
        let (serial, report) = build(1, memory::available());
        let (parallel, parallel_report) = build(4, memory::available());
        let (bounded, bounded_report) = build(
            4,
            meta.retained
                + selected.len() as u64 * (std::mem::size_of::<Entry>() as u64 + 128)
                + memory::WorkingSet::for_crops(&area.crops, 10.0)
                    .unwrap()
                    .peak
                + 1024 * 1024,
        );
        compare(&serial, &parallel);
        compare(&serial, &bounded);
        assert_eq!(parallel_report, report);
        assert_eq!(bounded_report, report);
        assert_eq!(report.decoded_nodes, 11);
        assert_eq!(report.failed_nodes.len(), 1);
    }
    #[test]
    fn compact_copc_matches_ordinary_las_reader_surfaces_and_counts() {
        let ctx = context();
        let area = fixture_area(&ctx);
        let spec = AssetSpec::new("https://fixture.invalid/autzen.copc.laz");
        let meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx).unwrap();
        assert_eq!(meta.epsg, Some(2992));
        assert!((meta.vertical_scale.unwrap() - 1200.0 / 3937.0).abs() < 1e-14);
        let (transform, scale) = meta.projection(&spec).unwrap();
        let mut expected = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut reference = las::Reader::new(Cursor::new(FIXTURE)).unwrap();
        assert_eq!(reference.header().number_of_points(), 107);
        let mut aggregate = compiler::cpu::NodeAggregate::new(107, 1, 1024 * 1024).unwrap();
        stream_points(
            reference.points(),
            107,
            (&transform, scale),
            &area,
            &expected,
            &mut aggregate,
            &ctx,
        )
        .unwrap();
        let accepted = aggregate.accepted;
        assert!(accepted > 0);
        aggregate
            .commit_cancellable(&mut expected, &ctx.cancel)
            .unwrap();
        let mut actual = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut report = SurfaceBuildReport::default();
        build_copc(
            &mut Cursor::new(FIXTURE),
            FIXTURE.len() as u64,
            &spec,
            &area,
            10.0,
            &ctx,
            &mut actual,
            &mut report,
        )
        .unwrap();
        assert_eq!(report.selected_nodes, 1);
        assert_eq!(report.decoded_nodes, 1);
        assert_eq!(report.accepted_points, accepted);
        compare(&actual, &expected);
    }
    #[test]
    fn unselected_copc_chunks_are_never_decoded() {
        let ctx = context();
        let mut cursor = Cursor::new(FIXTURE);
        let meta = metadata(&mut cursor, FIXTURE.len() as u64, &ctx).unwrap();
        let info = meta.copc.unwrap();
        let bounds = [
            info.center[0] + info.halfsize * 3.0,
            info.center[0] + info.halfsize * 4.0,
            info.center[1],
            info.center[1] + 1.0,
        ];
        let selected = select(
            &mut cursor,
            FIXTURE.len() as u64,
            &info,
            bounds,
            21,
            meta.point_offset,
            &ctx,
        )
        .unwrap();
        assert!(selected.is_empty());
        // Only the hierarchy range was consumed; the cursor never reached point data.
        assert_eq!(cursor.position(), info.root_offset + info.root_size);
    }
    fn page_entry(offset: u64, size: i32, count: i32) -> [u8; 32] {
        let mut entry = [0; 32];
        entry[16..24].copy_from_slice(&offset.to_le_bytes());
        entry[24..28].copy_from_slice(&size.to_le_bytes());
        entry[28..32].copy_from_slice(&count.to_le_bytes());
        entry
    }
    #[test]
    fn malformed_hierarchy_offsets_counts_and_page_cycles_fail() {
        for end in 0..32 {
            assert!(entry(&[0; 32][..end], 64).is_err());
        }
        assert!(entry(&page_entry(u64::MAX, 1, 1), 64).is_err());
        assert!(entry(&page_entry(1, 1, -2), 64).is_err());
        assert!(entry(&page_entry(1, 1, 0), 64).is_err());
        let ctx = context();
        let info = CopcInfo {
            center: [0.0; 3],
            halfsize: 1.0,
            spacing: 1.0,
            root_offset: 32,
            root_size: 32,
        };
        let mut bytes = vec![0; 32];
        bytes.extend_from_slice(&page_entry(32, 32, -1));
        let error = select(
            &mut Cursor::new(bytes),
            64,
            &info,
            [-1.0, 1.0, -1.0, 1.0],
            0,
            0,
            &ctx,
        )
        .unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::PdalFailed);
        assert!(error.detail.contains("cyclic"));
        let mut oversized = info;
        oversized.root_size = MAX_PAGE_BYTES + 32;
        assert!(
            select(
                &mut Cursor::new(Vec::<u8>::new()),
                u64::MAX,
                &oversized,
                [-1.0, 1.0, -1.0, 1.0],
                0,
                0,
                &ctx
            )
            .is_err()
        );
    }
    #[test]
    fn layer_count_mismatch_is_rejected_without_committing_returns() {
        let ctx = context();
        let area = fixture_area(&ctx);
        let mut bytes = FIXTURE.to_vec();
        let meta = metadata(&mut Cursor::new(&bytes), bytes.len() as u64, &ctx).unwrap();
        let info = meta.copc.unwrap();
        let selected = entry(
            &bytes[info.root_offset as usize..info.root_offset as usize + 32],
            bytes.len() as u64,
        )
        .unwrap();
        let count_offset = selected.offset as usize + usize::from(meta.header.point_format().len());
        bytes[count_offset..count_offset + 4].copy_from_slice(&108u32.to_le_bytes());
        let mut pairs = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut report = SurfaceBuildReport::default();
        build_copc(
            &mut Cursor::new(&bytes),
            bytes.len() as u64,
            &AssetSpec::new("https://fixture.invalid/a.copc.laz"),
            &area,
            10.0,
            &ctx,
            &mut pairs,
            &mut report,
        )
        .unwrap();
        assert_eq!(report.failed_nodes.len(), 1);
        assert_eq!(
            report.failed_nodes[0].error.code,
            SurfaceErrorCode::PdalFailed
        );
        assert!(pairs[0].dsm.data.iter().all(|v| *v == NODATA));
        assert!(pairs[0].occupancy.total.iter().all(|v| *v == 0));
    }
    #[test]
    fn cancellation_and_unknown_vertical_units_are_structured_errors() {
        let ctx = context();
        let mut meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx).unwrap();
        meta.vertical_scale = None;
        let mut spec = AssetSpec::new("https://fixture.invalid/a.laz");
        assert!(meta.projection(&spec).is_err());
        spec.vertical_scale_m = Some(1.0);
        assert!(meta.projection(&spec).is_ok());
        ctx.cancel.store(true, Ordering::Release);
        assert_eq!(
            metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx)
                .err()
                .unwrap()
                .code,
            SurfaceErrorCode::Canceled
        );
    }
    #[test]
    fn artifact_crs_and_vertical_units_cannot_be_silently_replaced_by_catalog_fallbacks() {
        let ctx = context();
        let mut meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx).unwrap();
        let mut spec = AssetSpec::new("https://fixture.invalid/a.laz");
        spec.epsg = Some(3857);
        assert!(
            meta.projection(&spec)
                .err()
                .unwrap()
                .detail
                .contains("horizontal CRS conflicts")
        );
        spec.epsg = Some(2992);
        spec.vertical_scale_m = Some(1.0);
        assert!(
            meta.projection(&spec)
                .err()
                .unwrap()
                .detail
                .contains("vertical units conflict")
        );
        spec.vertical_scale_m = meta.vertical_scale;
        assert!(meta.projection(&spec).is_ok());
        meta.epsg = Some(3857);
        spec.epsg = Some(900_913);
        assert!(meta.projection(&spec).is_ok());
        meta.epsg = Some(999_999);
        spec.epsg = Some(2992);
        assert!(meta.projection(&spec).is_ok());
    }
    #[test]
    fn ept_scaled_decoder_matches_projected_survey_foot_point_contract() {
        // Other tests may advance the process-wide Cancel All generation.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = context();
        let area = fixture_area(&ctx);
        let meta = metadata(&mut Cursor::new(FIXTURE), FIXTURE.len() as u64, &ctx).unwrap();
        let (transform, scale) = meta
            .projection(&AssetSpec::new("https://fixture.invalid/a.laz"))
            .unwrap();
        let mut expected = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut reference = las::Reader::new(Cursor::new(FIXTURE)).unwrap();
        let mut node = compiler::cpu::NodeAggregate::new(107, 1, 1024 * 1024).unwrap();
        stream_points(
            reference.points(),
            107,
            (&transform, scale),
            &area,
            &expected,
            &mut node,
            &ctx,
        )
        .unwrap();
        let count = node.accepted;
        node.commit_cancellable(&mut expected, &ctx.cancel).unwrap();
        let mut actual = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut reader = las::Reader::new(Cursor::new(FIXTURE)).unwrap();
        let mut node = compiler::cpu::NodeAggregate::new(107, 1, 1024 * 1024).unwrap();
        let accepted = decode_point_chunks_scaled(
            &mut reader,
            DecodeArea {
                frame: &area.frame,
                crs: SourceCrs::from_epsg(2992).unwrap(),
                rings: &area.rings,
                crops: &area.crops,
            },
            scale,
            &ctx.cancel,
            |points| node.ingest(&actual, points, &ctx.cancel),
        )
        .unwrap();
        assert_eq!(accepted, count);
        node.commit_cancellable(&mut actual, &ctx.cancel).unwrap();
        compare(&actual, &expected);
    }
    #[test]
    fn zip_members_are_bounded_and_match_direct_tile() {
        use std::io::Write;
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let ctx = context();
        let area = fixture_area(&ctx);
        let spec = AssetSpec::new("https://fixture.invalid/a.zip");
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file("nested/tile.laz", zip::write::SimpleFileOptions::default())
            .unwrap();
        writer.write_all(FIXTURE).unwrap();
        let archive = writer.finish().unwrap().into_inner();
        let mut direct = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut zipped = surface_pairs_for_crops(&area.crops, 10.0).unwrap();
        let mut a = SurfaceBuildReport::default();
        let mut b = SurfaceBuildReport::default();
        build_direct_tile(FIXTURE.to_vec(), &spec, &area, &ctx, &mut direct, &mut a).unwrap();
        build_archive(archive, &spec, &area, &ctx, &mut zipped, &mut b).unwrap();
        assert_eq!(a, b);
        compare(&direct, &zipped);
        let mut bad = zip::ZipWriter::new(Cursor::new(Vec::new()));
        bad.start_file("tile.zlas", zip::write::SimpleFileOptions::default())
            .unwrap();
        bad.write_all(b"unsupported").unwrap();
        let error = build_archive(
            bad.finish().unwrap().into_inner(),
            &spec,
            &area,
            &ctx,
            &mut zipped,
            &mut b,
        )
        .unwrap_err();
        assert!(error.detail.contains("zLAS"));
        let mut bomb = vec![0u8; 22];
        bomb[..4].copy_from_slice(b"PK\x05\x06");
        bomb[8..10].copy_from_slice(&65u16.to_le_bytes());
        bomb[10..12].copy_from_slice(&65u16.to_le_bytes());
        assert_eq!(
            validate_archive(&bomb).unwrap_err().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
}
