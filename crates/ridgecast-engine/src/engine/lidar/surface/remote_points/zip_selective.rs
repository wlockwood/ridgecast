//! Select LAS/LAZ members of large remote archives without downloading the county archive.
use super::*;

const MAX_MEMBERS: u64 = 2048;
const MAX_DIRECTORY: u64 = 8 * 1024 * 1024;
const MAX_PREFIX: u64 = memory::NATIVE_METADATA_BYTES / 2;
const DIRECTORY_WORK: u64 = 32 * 1024 * 1024;

#[derive(Clone, Debug, serde::Serialize)]
pub(super) struct SelectedMember {
    pub offset: u64,
    pub size: u64,
    pub index: usize,
    pub name: String,
    pub uncompressed_size: u64,
    pub crc32: u32,
    pub compression: u16,
    pub metadata_digest: [u8; 32],
    pub epsg: Option<u32>,
    pub vertical_scale_m: Option<f64>,
    pub bounds: [f64; 4],
}
#[derive(Debug)]
pub(super) struct ZipPlan {
    pub asset: RemoteAsset,
    pub identity: String,
    pub length: u64,
    pub members: Vec<SelectedMember>,
    digest: [u8; 32],
    retained: u64,
}
impl ZipPlan {
    pub fn retained_bytes(&self) -> u64 {
        self.retained
    }
    pub fn integrity_digest(&self) -> [u8; 32] {
        self.digest
    }
}

/// Inspect both classic and ZIP64 allocation claims before ZipArchive sees them. ZIP64's
/// extended EOCD, not the legacy 16-bit count, is authoritative for large public archives.
fn directory<R: Read + Seek>(
    reader: &mut R,
    length: u64,
    ctx: &ReadContext,
) -> SurfaceResult<(u64, u64, u64)> {
    ctx.check()?;
    if length < 22 {
        return Err(malformed("short remote ZIP"));
    }
    let count = length.min(65_557) as usize;
    let start = length - count as u64;
    let mut tail = try_filled_vec(count, 0u8)?;
    read_at(reader, start, &mut tail, length)?;
    let index = (0..tail.len() - 21)
        .rev()
        .find(|&index| {
            tail[index..].starts_with(b"PK\x05\x06")
                && u16le(&tail, index + 20)
                    .is_ok_and(|len| index + 22 + usize::from(len) == tail.len())
        })
        .ok_or_else(|| malformed("ZIP end-of-directory record is missing"))?;
    let eocd = start + index as u64;
    let end = &tail[index..];
    if u16le(end, 4)? != 0 || u16le(end, 6)? != 0 || u16le(end, 8)? != u16le(end, 10)? {
        return Err(malformed("multi-disk point archives are unsupported"));
    }
    let mut members = u64::from(u16le(end, 10)?);
    let mut size = u64::from(u32le(end, 12)?);
    let mut offset = u64::from(u32le(end, 16)?);
    let mut containing_end = eocd;
    if eocd >= 20 {
        let mut locator = [0; 20];
        read_at(reader, eocd - 20, &mut locator, length)?;
        if locator.starts_with(b"PK\x06\x07") {
            if u32le(&locator, 4)? != 0 || u32le(&locator, 16)? != 1 {
                return Err(malformed("multi-disk ZIP64 point archive"));
            }
            let location = u64le(&locator, 8)?;
            let mut record = [0; 56];
            read_at(reader, location, &mut record, eocd - 20)?;
            if !record.starts_with(b"PK\x06\x06")
                || u64le(&record, 4)? != 44
                || u32le(&record, 16)? != 0
                || u32le(&record, 20)? != 0
                || u64le(&record, 24)? != u64le(&record, 32)?
            {
                return Err(malformed("unsupported ZIP64 metadata extent"));
            }
            members = u64le(&record, 32)?;
            size = u64le(&record, 40)?;
            offset = u64le(&record, 48)?;
            containing_end = location;
        } else if members == u64::from(u16::MAX)
            || size == u64::from(u32::MAX)
            || offset == u64::from(u32::MAX)
        {
            return Err(malformed("ZIP64 locator is missing"));
        }
    }
    if members == 0 || members > MAX_MEMBERS || size > MAX_DIRECTORY {
        return Err(memory::too_large(
            "remote ZIP exceeds bounded member/directory allowance",
        ));
    }
    endpoint(offset, size, containing_end)?;
    memory::admit_bytes(DIRECTORY_WORK)?;
    Ok((offset, size, members))
}
fn prefix<R: Read>(input: &mut R, size: u64, ctx: &ReadContext) -> SurfaceResult<Vec<u8>> {
    if size < 227 {
        return Err(malformed("short LAS member in point archive"));
    }
    let mut header = [0; 227];
    input.read_exact(&mut header).map_err(io_error)?;
    if !header.starts_with(b"LASF") {
        return Err(malformed("archive LAS/LAZ member has no LASF signature"));
    }
    let offset = u64::from(u32le(&header, 96)?);
    if offset < 227 || offset < u64::from(u16le(&header, 94)?) || offset > size {
        return Err(malformed("invalid archived LAS point-data offset"));
    }
    if offset > MAX_PREFIX {
        return Err(memory::too_large(
            "archived LAS header/VLR prefix exceeds allowance",
        ));
    }
    memory::admit_bytes(memory::add(DIRECTORY_WORK, offset.saturating_mul(2))?)?;
    let mut bytes = try_filled_vec(offset as usize, 0u8)?;
    bytes[..227].copy_from_slice(&header);
    for chunk in bytes[227..].chunks_mut(memory::ENCODED_IO_BYTES as usize) {
        ctx.check()?;
        input.read_exact(chunk).map_err(io_error)?;
    }
    Ok(bytes)
}
fn header_metadata(bytes: &mut [u8], size: u64, ctx: &ReadContext) -> SurfaceResult<Metadata> {
    // EVLRs may follow all point records inside a deflated member. An index needs XY only;
    // never inflate its point payload just to seek an EVLR. Full decoding rechecks all metadata.
    if bytes.get(24) == Some(&1)
        && bytes.get(25).is_some_and(|minor| *minor >= 4)
        && bytes.len() >= 247
    {
        bytes[235..247].fill(0);
    }
    metadata(&mut Cursor::new(bytes), size, ctx)
}
fn scan(
    asset: &RemoteAsset,
    ctx: &ReadContext,
    mut visit: impl FnMut(SelectedMember) -> SurfaceResult<()>,
) -> SurfaceResult<(String, u64)> {
    ctx.check()?;
    let mut reader = io::HttpRangeReader::open(&asset.surface, ctx)?;
    let length = reader.len();
    let identity = reader.identity();
    let (central, _, count) = directory(&mut reader, length, ctx)?;
    let mut archive = zip::ZipArchive::new(reader).map_err(malformed)?;
    if archive.len() as u64 != count {
        return Err(malformed(
            "ZIP directory contains duplicated or inconsistent members",
        ));
    }
    let mut seen = false;
    for index in 0..archive.len() {
        ctx.check()?;
        let name = archive
            .name_for_index(index)
            .ok_or_else(|| malformed("missing ZIP directory member"))?
            .to_owned();
        if name.len() > 1024 {
            return Err(malformed("remote ZIP member name exceeds allowance"));
        }
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".zlas") {
            return Err(malformed("remote ZIP contains unsupported zLAS data"));
        }
        if !lower.ends_with(".las") && !lower.ends_with(".laz") {
            continue;
        }
        let mut member = archive.by_index(index).map_err(malformed)?;
        if member.is_dir() {
            continue;
        }
        seen = true;
        if member.encrypted() {
            return Err(malformed("encrypted point archives are unsupported"));
        }
        let compression = match member.compression() {
            zip::CompressionMethod::Stored => 0,
            zip::CompressionMethod::Deflated => 8,
            _ => return Err(malformed("unsupported point ZIP compression method")),
        };
        let offset = member
            .data_start()
            .ok_or_else(|| malformed("archived LAS data offset is missing"))?;
        let size = member.compressed_size();
        let uncompressed_size = member.size();
        let crc32 = member.crc32();
        endpoint(offset, size, central)?;
        let mut bytes = prefix(&mut member, uncompressed_size, ctx)?;
        let metadata_digest = sha2::Sha256::digest(&bytes).into();
        let metadata = header_metadata(&mut bytes, uncompressed_size, ctx)?;
        let transform = metadata.horizontal(&asset.surface)?;
        let bounds = metadata.header.bounds();
        let bounds = geographic_envelope(
            &transform,
            [bounds.min.x, bounds.max.x, bounds.min.y, bounds.max.y],
            ctx,
        )?;
        visit(SelectedMember {
            offset,
            size,
            index,
            name,
            uncompressed_size,
            crc32,
            compression,
            metadata_digest,
            epsg: metadata.epsg,
            vertical_scale_m: metadata.vertical_scale,
            bounds,
        })?;
    }
    if !seen {
        return Err(malformed(
            "remote ZIP has no supported LAS/LAZ point members",
        ));
    }
    Ok((identity, length))
}
pub(super) fn plan(
    asset: &RemoteAsset,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
) -> SurfaceResult<ZipPlan> {
    let bounds = crate::engine::lidar::remote::area_bounds(area);
    let mut members = Vec::new();
    let (identity, length) = scan(asset, ctx, |member| {
        let longitude = if bounds.west > bounds.east {
            member.bounds[0] <= bounds.east || member.bounds[2] >= bounds.west
        } else {
            member.bounds[0] <= bounds.east && member.bounds[2] >= bounds.west
        };
        if longitude && member.bounds[1] <= bounds.north && member.bounds[3] >= bounds.south {
            if member.uncompressed_size > MAX_TILE_BYTES as u64
                || member.size > MAX_TILE_BYTES as u64
            {
                return Err(memory::too_large(
                    "selected archived LAS tile exceeds bounded member size",
                ));
            }
            members
                .try_reserve(1)
                .map_err(|error| memory::too_large(error.to_string()))?;
            members.push(member);
        }
        Ok(())
    })?;
    members.sort_by_key(|member| member.offset);
    for pair in members.windows(2) {
        if pair[0].offset + pair[0].size > pair[1].offset {
            return Err(malformed("selected ZIP member payloads overlap"));
        }
    }
    let digest = crate::engine::coverage_cache::stable_digest(&(&identity, length, &members));
    fn spec_bytes(spec: &AssetSpec) -> usize {
        spec.url.capacity()
            + spec.token_url.as_ref().map_or(0, String::capacity)
            + spec.vertical_datum.as_ref().map_or(0, String::capacity)
            + spec.mirrors.as_ref().map_or(0, |mirrors| {
                mirrors.capacity()
                    * std::mem::size_of::<crate::engine::geodata_sources::MirrorEndpoint>()
                    + mirrors
                        .iter()
                        .map(|mirror| mirror.label.capacity() + mirror.url_template.capacity())
                        .sum::<usize>()
            })
    }
    let retained = std::mem::size_of::<ZipPlan>() as u64
        + identity.capacity() as u64
        + asset.id.capacity() as u64
        + asset.acquisition_id.capacity() as u64
        + (spec_bytes(&asset.surface) + asset.ground.as_ref().map_or(0, spec_bytes)) as u64
        + members.capacity() as u64 * std::mem::size_of::<SelectedMember>() as u64
        + members
            .iter()
            .map(|member| member.name.capacity() as u64)
            .sum::<u64>();
    memory::admit_bytes(retained)?;
    Ok(ZipPlan {
        asset: asset.clone(),
        identity,
        length,
        members,
        digest,
        retained,
    })
}
pub(super) fn asset_bounds(asset: &RemoteAsset, ctx: &ReadContext) -> SurfaceResult<[f64; 4]> {
    let mut bounds = [180.0_f64, 90.0_f64, -180.0_f64, -90.0_f64];
    scan(asset, ctx, |member| {
        bounds[0] = bounds[0].min(member.bounds[0]);
        bounds[1] = bounds[1].min(member.bounds[1]);
        bounds[2] = bounds[2].max(member.bounds[2]);
        bounds[3] = bounds[3].max(member.bounds[3]);
        Ok(())
    })?;
    Ok(bounds)
}
pub(super) fn ingest(
    plan: &ZipPlan,
    area: &geometry::RequestGeometry,
    ctx: &ReadContext,
    pairs: &mut [SurfacePair],
    report: &mut SurfaceBuildReport,
) -> SurfaceResult<()> {
    ctx.check()?;
    let mut reader = io::HttpRangeReader::open(&plan.asset.surface, ctx)?;
    if reader.len() != plan.length || reader.identity() != plan.identity {
        return Err(malformed("point ZIP entity changed since selection"));
    }
    let (central, _, count) = directory(&mut reader, plan.length, ctx)?;
    let mut archive = zip::ZipArchive::new(reader).map_err(malformed)?;
    if archive.len() as u64 != count {
        return Err(malformed("frozen ZIP directory member count changed"));
    }
    for selected in &plan.members {
        ctx.check()?;
        let result: SurfaceResult<()> = (|| {
            let mut member = archive.by_index(selected.index).map_err(malformed)?;
            if member.name() != selected.name
                || member.data_start() != Some(selected.offset)
                || member.compressed_size() != selected.size
                || member.size() != selected.uncompressed_size
                || member.crc32() != selected.crc32
                || !matches!(
                    (member.compression(), selected.compression),
                    (zip::CompressionMethod::Stored, 0) | (zip::CompressionMethod::Deflated, 8)
                )
            {
                return Err(malformed("frozen archived LAS member metadata changed"));
            }
            endpoint(selected.offset, selected.size, central)?;
            memory::admit_bytes(memory::add(
                selected.uncompressed_size,
                memory::native_decode_bytes() + DIRECTORY_WORK,
            )?)?;
            let mut bytes = try_filled_vec(selected.uncompressed_size as usize, 0u8)?;
            for chunk in bytes.chunks_mut(memory::ENCODED_IO_BYTES as usize) {
                ctx.check()?;
                member.read_exact(chunk).map_err(io_error)?;
            }
            let mut extra = [0];
            if member.read(&mut extra).map_err(io_error)? != 0 {
                return Err(malformed("archived LAS exceeds declared member length"));
            }
            ctx.check()?;
            if bytes.len() < 100 {
                return Err(malformed("short frozen LAS member"));
            }
            let header_end = u32le(&bytes, 96)? as usize;
            let header = bytes
                .get(..header_end)
                .ok_or_else(|| malformed("frozen LAS metadata prefix exceeds member"))?;
            if <[u8; 32]>::from(sha2::Sha256::digest(header)) != selected.metadata_digest {
                return Err(malformed("frozen archived LAS header metadata changed"));
            }
            memory::with_available(
                memory::available().saturating_sub(bytes.capacity() as u64 + DIRECTORY_WORK),
                || build_direct_tile(bytes, &plan.asset.surface, area, ctx, pairs, report),
            )
        })();
        if let Err(error) = result {
            if fatal(&error) {
                return Err(error);
            }
            record_failure(
                report,
                format!("0-{}-0-0", selected.index),
                union_of(&area.crops),
                FailureStage::Decode,
                error,
                pairs,
                ctx,
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: std::sync::Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::current_download_generation(),
            bounds: crate::engine::lidar::net::world_bounds(),
        }
    }
    #[test]
    fn zip64_member_counts_are_checked_before_native_directory_allocation() {
        let mut bytes = vec![0; 98];
        bytes[..4].copy_from_slice(b"PK\x06\x06");
        bytes[4..12].copy_from_slice(&44u64.to_le_bytes());
        bytes[24..32].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[32..40].copy_from_slice(&u64::MAX.to_le_bytes());
        bytes[56..60].copy_from_slice(b"PK\x06\x07");
        bytes[72..76].copy_from_slice(&1u32.to_le_bytes());
        bytes[76..80].copy_from_slice(b"PK\x05\x06");
        bytes[84..86].copy_from_slice(&1u16.to_le_bytes());
        bytes[86..88].copy_from_slice(&1u16.to_le_bytes());
        assert_eq!(
            directory(&mut Cursor::new(bytes), 98, &context())
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        let mut classic = vec![0; 22];
        classic[..4].copy_from_slice(b"PK\x05\x06");
        classic[8..10].copy_from_slice(&2049u16.to_le_bytes());
        classic[10..12].copy_from_slice(&2049u16.to_le_bytes());
        assert_eq!(
            directory(&mut Cursor::new(classic), 22, &context())
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceTooLarge
        );
    }
    #[test]
    fn member_header_claims_and_cancellation_are_bounded_before_payload_reads() {
        let mut header = vec![0; 227];
        header[..4].copy_from_slice(b"LASF");
        header[94..96].copy_from_slice(&375u16.to_le_bytes());
        header[96..100].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut reader = Cursor::new(header);
        assert_eq!(
            prefix(&mut reader, u64::MAX, &context()).unwrap_err().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        assert_eq!(reader.position(), 227);
        let ctx = context();
        ctx.cancel.store(true, Ordering::Release);
        let mut empty = Cursor::new(Vec::<u8>::new());
        assert_eq!(
            directory(&mut empty, 0, &ctx).unwrap_err().code,
            SurfaceErrorCode::Canceled
        );
        assert_eq!(empty.position(), 0);
    }
}
