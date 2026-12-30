//! Immutable numeric-raster transport selections shared by all link requests.
use super::*;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use tiff::decoder::ChunkType;

const BLOCK_BYTES: u64 = 8 * 1024;
const MAX_BLOCKS_PER_OBJECT: usize = 32_768;
const MAX_DEPENDENCIES: usize = 65_536;
const MAX_RETAINED_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct RasterDependency {
    pub id: String,
    pub compressed_bytes: Option<u64>,
}
#[derive(Clone, Debug, serde::Serialize)]
struct Range {
    offset: u64,
    size: u64,
}
struct Span {
    first: usize,
    end: usize,
    range: Range,
}
/// Keep dependency accounting at 8 KiB while transporting complete selected
/// canonical windows together. Sparse selections retain their small reads.
fn transfer_spans(ranges: &[Range], length: u64) -> Vec<Span> {
    const WINDOW: u64 = 1024 * 1024;
    let mut spans = Vec::new();
    let mut index = 0;
    while index < ranges.len() {
        let range = &ranges[index];
        let last = (range.offset + WINDOW).min(length);
        let needed = (last - range.offset).div_ceil(BLOCK_BYTES) as usize;
        if range.offset.is_multiple_of(WINDOW)
            && needed > 1
            && index + needed <= ranges.len()
            && ranges[index..index + needed]
                .iter()
                .enumerate()
                .all(|(n, range)| range.offset == ranges[index].offset + n as u64 * BLOCK_BYTES)
            && ranges[index + needed - 1].offset + ranges[index + needed - 1].size == last
        {
            spans.push(Span {
                first: index,
                end: index + needed,
                range: Range {
                    offset: range.offset,
                    size: last - range.offset,
                },
            });
            index += needed;
        } else {
            spans.push(Span {
                first: index,
                end: index + 1,
                range: range.clone(),
            });
            index += 1;
        }
    }
    spans
}
#[derive(Clone, Debug, serde::Serialize)]
struct FrozenInput {
    spec: AssetSpec,
    identity: String,
    length: u64,
    archive: bool,
    ranges: Vec<Range>,
    geo: Option<GeoReference>,
    snapshot: Option<FrozenSnapshot>,
}
#[derive(Clone, Debug, serde::Serialize)]
struct FrozenSnapshot {
    path: std::path::PathBuf,
    sha256: String,
    #[serde(skip)]
    _lease: Arc<crate::engine::disk_cache::CacheLease>,
}

#[derive(Debug, serde::Serialize)]
struct FrozenPair {
    surface: FrozenInput,
    ground: Option<FrozenInput>,
    /// Services that export a window provide data for this output grid only.
    grid: Option<Grid>,
}

#[derive(Debug)]
struct FrozenAsset {
    asset: RemoteAsset,
    inputs: Vec<FrozenPair>,
    failure: Option<SurfaceError>,
}
#[derive(Debug)]
pub(crate) struct FrozenRasterPlan {
    assets: Vec<FrozenAsset>,
    dependencies: Vec<RasterDependency>,
    locations: BTreeMap<String, (usize, usize, bool, usize)>,
    area_digest: [u8; 32],
    integrity: [u8; 32],
    generation: u64,
    retained: u64,
}
impl PartialEq for FrozenRasterPlan {
    fn eq(&self, other: &Self) -> bool {
        self.integrity == other.integrity
    }
}
impl Eq for FrozenRasterPlan {}
fn area_digest(area: &RequestGeometry, resolution: f64) -> [u8; 32] {
    crate::engine::coverage_cache::stable_digest(&(
        area.frame.origin_lat,
        area.frame.origin_lon,
        area.frame.bearing_rad,
        &area.rings,
        &area.crops,
        resolution,
    ))
}
fn dependency_id(input: &FrozenInput, range: &Range) -> String {
    format!("range:{}|{}+{}", input.identity, range.offset, range.size)
}
impl FrozenRasterPlan {
    pub(crate) fn dependencies(&self) -> &[RasterDependency] {
        &self.dependencies
    }
    pub(crate) fn integrity_digest(&self) -> [u8; 32] {
        self.integrity
    }
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.retained
    }
    pub(crate) fn planning_failures(&self) -> usize {
        self.assets
            .iter()
            .filter(|asset| asset.failure.is_some())
            .count()
    }
    pub(crate) fn has_planning_failure_outside_outage(&self) -> bool {
        self.assets.iter().any(|asset| {
            asset
                .failure
                .as_ref()
                .is_some_and(|error| error.code != SurfaceErrorCode::ProviderUnavailable)
        })
    }
    fn input(&self, asset: usize, crop: usize, ground: bool) -> Option<&FrozenInput> {
        let pair = self.assets.get(asset)?.inputs.get(crop)?;
        if ground {
            pair.ground.as_ref()
        } else {
            Some(&pair.surface)
        }
    }
    pub(crate) fn dependency_cached(&self, id: &str) -> bool {
        let Some(&(asset, crop, ground, index)) = self.locations.get(id) else {
            return false;
        };
        let Some(input) = self.input(asset, crop, ground) else {
            return false;
        };
        if input.snapshot.is_some() {
            return read_snapshot(input, None).is_ok();
        }
        input.ranges.get(index).is_some_and(|range| {
            io::range_cached_small(&input.identity, input.length, range.offset, range.size)
        })
    }
    fn check(&self, ctx: &ReadContext) -> SurfaceResult<()> {
        ctx.check()?;
        if self.generation != ctx.generation {
            return Err(SurfaceError::canceled());
        }
        Ok(())
    }
}

/// Records the header/directory bytes actually consumed by the TIFF parser.
struct HeaderReader {
    inner: io::HttpRangeReader,
    position: u64,
    blocks: BTreeSet<u64>,
}
impl Read for HeaderReader {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let count = self.inner.read(bytes)?;
        if count > 0 {
            let end = self.position + count as u64;
            let mut start = self.position / BLOCK_BYTES * BLOCK_BYTES;
            while start < end {
                self.blocks.insert(start);
                if self.blocks.len() > MAX_BLOCKS_PER_OBJECT {
                    return Err(std::io::Error::other(oversized(
                        "numeric TIFF header ranges exceed their budget",
                    )));
                }
                start += BLOCK_BYTES;
            }
            self.position = end;
        }
        Ok(count)
    }
}
impl Seek for HeaderReader {
    fn seek(&mut self, from: SeekFrom) -> std::io::Result<u64> {
        self.position = self.inner.seek(from)?;
        Ok(self.position)
    }
}
fn add_range(blocks: &mut BTreeSet<u64>, offset: u64, size: u64, length: u64) -> SurfaceResult<()> {
    let end = offset
        .checked_add(size)
        .filter(|end| *end <= length)
        .ok_or_else(|| invalid("numeric TIFF chunk extends beyond its immutable object"))?;
    let mut start = offset / BLOCK_BYTES * BLOCK_BYTES;
    while start < end {
        blocks.insert(start);
        if blocks.len() > MAX_BLOCKS_PER_OBJECT {
            return Err(oversized(
                "selected numeric TIFF exceeds its encoded-range budget",
            ));
        }
        start += BLOCK_BYTES;
    }
    Ok(())
}

fn plan_input(
    spec: &AssetSpec,
    area: &RequestGeometry,
    grids: &[Grid],
    ctx: &ReadContext,
    whole_tiff: bool,
) -> SurfaceResult<FrozenInput> {
    ctx.check()?;
    let mut reader = match io::HttpRangeReader::open(spec, ctx) {
        Ok(reader) => reader,
        Err(error) => {
            if matches!(
                error.code,
                SurfaceErrorCode::Canceled | SurfaceErrorCode::SurfaceTooLarge
            ) {
                return Err(error);
            }
            let path = reqwest::Url::parse(&spec.url)
                .ok()
                .map(|url| url.path().to_ascii_lowercase())
                .unwrap_or_default();
            if whole_tiff
                || path.ends_with(".zip")
                || path
                    .rsplit('/')
                    .next()
                    .is_some_and(|part| part.contains("download"))
            {
                return snapshot_input(spec, whole_tiff, ctx);
            }
            return Err(error);
        }
    };
    let identity = reader.identity();
    let length = reader.len();
    reader.enable_raster_header_readahead();
    let mut magic = [0; 4];
    reader
        .read_exact(&mut magic)
        .map_err(|e| stream_error(e, "could not inspect planned numeric source"))?;
    reader
        .seek(SeekFrom::Start(0))
        .map_err(|e| stream_error(e, "could not rewind planned numeric source"))?;
    let archive = magic.starts_with(b"PK");
    let mut blocks;

    let geo = if archive {
        if length > MAX_ARCHIVE_BYTES as u64 {
            return Err(oversized(
                "selected numeric ZIP exceeds its encoded-byte limit",
            ));
        }
        blocks = BTreeSet::new();
        add_range(&mut blocks, 0, length, length)?;
        None
    } else {
        let mut tiff = NumericTiff::open(
            HeaderReader {
                inner: reader,
                position: 0,
                blocks: BTreeSet::new(),
            },
            spec,
        )?;
        let (offset_tag, size_tag) = match tiff.decoder.get_chunk_type() {
            ChunkType::Tile => (Tag::TileOffsets, Tag::TileByteCounts),
            ChunkType::Strip => (Tag::StripOffsets, Tag::StripByteCounts),
        };
        let offsets = tiff
            .decoder
            .get_tag_u64_vec(offset_tag)
            .map_err(tiff_error)?;
        let sizes = tiff.decoder.get_tag_u64_vec(size_tag).map_err(tiff_error)?;
        let across = tiff.geo.width.div_ceil(tiff.chunk_width);
        let count = u64::from(across) * u64::from(tiff.geo.height.div_ceil(tiff.chunk_height));
        if count != offsets.len() as u64 || offsets.len() != sizes.len() {
            return Err(invalid(
                "planned numeric TIFF has an inconsistent chunk directory",
            ));
        }
        let mut selected = BTreeSet::new();
        for grid in grids {
            for index in 0..grid.width * grid.height {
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
                let (x, y) = tiff.transform.to_source(lon, lat)?;
                if let Some((col, row)) = tiff.geo.pixel(x, y) {
                    let id = u64::from(row / tiff.chunk_height) * u64::from(across)
                        + u64::from(col / tiff.chunk_width);
                    selected.insert(id as usize);
                }
            }
        }
        blocks = std::mem::take(&mut tiff.decoder.inner().blocks);
        for id in selected {
            let size = sizes[id];
            if size == 0 || size > CHUNK_BYTES as u64 {
                return Err(oversized(
                    "planned numeric TIFF chunk exceeds its decoder budget",
                ));
            }
            add_range(&mut blocks, offsets[id], size, length)?;
        }
        Some(tiff.geo)
    };
    let ranges: Vec<_> = blocks
        .into_iter()
        .map(|offset| Range {
            offset,
            size: BLOCK_BYTES.min(length - offset),
        })
        .collect();
    let attempts = spec.mirrors.as_ref().map_or(1, |mirrors| {
        mirrors
            .iter()
            .filter(|mirror| mirror.enabled)
            .count()
            .max(1)
    });
    if transfer_spans(&ranges, length)
        .len()
        .saturating_mul(attempts)
        > 4095
    {
        return Err(oversized(
            "sparse numeric raster ranges exceed the bounded HTTP request allowance",
        ));
    }
    Ok(FrozenInput {
        spec: spec.clone(),
        identity,
        length,
        archive,
        ranges,
        geo,
        snapshot: None,
    })
}

fn snapshot_directory() -> SurfaceResult<std::path::PathBuf> {
    cache::Store::Tiles
        .path()
        .map(|path| path.join("numeric-inputs"))
        .ok_or_else(|| invalid("LiDAR source-data cache is not configured"))
}
fn snapshot_index(spec: &AssetSpec) -> SurfaceResult<std::path::PathBuf> {
    let canonical = io::canonical_url(&spec.url)?;
    Ok(snapshot_directory()?.join(format!(
        "url-{:x}.json",
        Sha256::digest(canonical.as_bytes())
    )))
}
fn cached_snapshot(
    spec: &AssetSpec,
    whole_tiff: bool,
    ctx: &ReadContext,
) -> SurfaceResult<FrozenInput> {
    let path = snapshot_index(spec)?;
    let file = std::fs::File::open(&path)
        .map_err(|_| invalid("frozen numeric input is not available offline"))?;
    let value: Value = serde_json::from_reader(file.take(4096))
        .map_err(|_| invalid("invalid frozen numeric input index"))?;
    let sha256 = value
        .get("sha256")
        .and_then(Value::as_str)
        .filter(|sha| sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| invalid("invalid frozen numeric input identity"))?
        .to_owned();
    let length = value
        .get("length")
        .and_then(Value::as_u64)
        .filter(|n| *n > 0 && *n <= MAX_ARCHIVE_BYTES as u64)
        .ok_or_else(|| invalid("invalid frozen numeric input length"))?;
    let path = snapshot_directory()?.join(format!("{sha256}.bin"));
    let lease = Arc::new(crate::engine::disk_cache::CacheLease::acquire(path.clone()));
    let mut input = FrozenInput {
        spec: spec.clone(),
        identity: format!("{}|sha256:{sha256}:{length}", io::canonical_url(&spec.url)?),
        length,
        archive: value
            .get("archive")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        ranges: vec![Range {
            offset: 0,
            size: length,
        }],
        geo: None,
        snapshot: Some(FrozenSnapshot {
            path,
            sha256,
            _lease: lease,
        }),
    };
    let bytes = read_snapshot(&input, Some(ctx))?;
    if !input.archive {
        if !whole_tiff {
            return Err(invalid("whole TIFF fallback is disabled for provider COGs"));
        }
        input.geo = Some(NumericTiff::open(Cursor::new(bytes), spec)?.geo);
    }
    Ok(input)
}
fn snapshot_input(
    spec: &AssetSpec,
    whole_tiff: bool,
    ctx: &ReadContext,
) -> SurfaceResult<FrozenInput> {
    ctx.check()?;
    if crate::engine::download_tracker::current_download_policy().cached_only
        || crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        || spec
            .mirrors
            .as_ref()
            .is_some_and(|mirrors| !mirrors.iter().any(|mirror| mirror.enabled))
    {
        return cached_snapshot(spec, whole_tiff, ctx);
    }
    ctx.check()?;
    let bytes = io::get(
        spec,
        if whole_tiff {
            MAX_EXPORT_BYTES
        } else {
            MAX_ARCHIVE_BYTES
        },
        ctx,
    )?;
    let archive = bytes.starts_with(b"PK\x03\x04");
    if !archive && !whole_tiff {
        return Err(invalid(
            "whole-source TIFF fallback is disabled; archive delivery returned a different format",
        ));
    }
    let length = bytes.len() as u64;
    let sha256 = format!("{:x}", Sha256::digest(&bytes));
    let directory = snapshot_directory()?;
    let path = directory.join(format!("{sha256}.bin"));
    crate::engine::disk_cache::admit_category_storage(
        crate::engine::disk_cache::CacheCategory::PointClouds,
        length,
    )
    .map_err(|e| oversized(e.to_string()))?;
    let lease = Arc::new(crate::engine::disk_cache::CacheLease::acquire(path.clone()));
    cache::write_bytes_atomically(&path, &bytes)
        .map_err(|_| invalid("could not retain immutable numeric source snapshot"))?;
    let index =
        serde_json::to_vec(&serde_json::json!({"sha256":sha256,"length":length,"archive":archive}))
            .map_err(|_| invalid("could not encode numeric source snapshot index"))?;
    cache::write_bytes_atomically(&snapshot_index(spec)?, &index)
        .map_err(|_| invalid("could not retain numeric source snapshot index"))?;
    crate::engine::disk_cache::note_bytes_written(bytes.len() + index.len());
    let geo = if archive {
        None
    } else {
        Some(NumericTiff::open(Cursor::new(bytes), spec)?.geo)
    };
    ctx.check()?;
    Ok(FrozenInput {
        spec: spec.clone(),
        identity: format!("{}|sha256:{sha256}:{length}", io::canonical_url(&spec.url)?),
        length,
        archive,
        ranges: vec![Range {
            offset: 0,
            size: length,
        }],
        geo,
        snapshot: Some(FrozenSnapshot {
            path,
            sha256,
            _lease: lease,
        }),
    })
}
fn read_snapshot(input: &FrozenInput, ctx: Option<&ReadContext>) -> SurfaceResult<Vec<u8>> {
    let snapshot = input
        .snapshot
        .as_ref()
        .ok_or_else(|| invalid("numeric source snapshot is missing"))?;
    if input.length == 0 || input.length > MAX_ARCHIVE_BYTES as u64 {
        return Err(oversized("numeric input snapshot exceeds its byte limit"));
    }
    let mut file = std::fs::File::open(&snapshot.path)
        .map_err(|_| invalid("immutable numeric source snapshot was removed"))?;
    if file
        .metadata()
        .map_err(|_| invalid("numeric snapshot metadata failed"))?
        .len()
        != input.length
    {
        return Err(invalid("numeric source snapshot length changed"));
    }
    let mut bytes = vec![0; input.length as usize];
    let mut hash = Sha256::new();
    for chunk in bytes.chunks_mut(64 * 1024) {
        if let Some(ctx) = ctx {
            ctx.check()?;
        }
        file.read_exact(chunk)
            .map_err(|_| invalid("numeric source snapshot read failed"))?;
        hash.update(chunk);
    }
    if format!("{:x}", hash.finalize()) != snapshot.sha256 {
        return Err(invalid("numeric source snapshot content changed"));
    }
    crate::engine::disk_cache::touch(&snapshot.path);
    Ok(bytes)
}

fn grids(area: &RequestGeometry, resolution: f64) -> SurfaceResult<Vec<Grid>> {
    crate::engine::lidar::geometry::validate_extraction(
        &area.frame,
        &area.rings,
        &area.crops,
        resolution,
    )?;
    let grids = area
        .crops
        .iter()
        .map(|&crop| Grid::for_crop(area, crop, resolution))
        .collect::<SurfaceResult<Vec<_>>>()?;
    let cells = grids
        .iter()
        .try_fold(0usize, |cells, grid| {
            cells.checked_add(grid.width * grid.height)
        })
        .ok_or_else(|| oversized("combined numeric crop cell count overflow"))?;
    if cells > MAX_CELLS {
        return Err(oversized(
            "combined numeric surface crops exceed four million cells",
        ));
    }
    crate::engine::lidar::surface::memory::admit_bytes(cells as u64 * 16 + 256 * 1024 * 1024)?;
    Ok(grids)
}

pub(crate) fn plan_assets(
    assets: &[RemoteAsset],
    area: &RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<FrozenRasterPlan> {
    ctx.check()?;
    if assets.len() > 4096 {
        return Err(oversized("too many numeric raster assets"));
    }
    if assets.first().is_some_and(|first| {
        assets
            .iter()
            .any(|asset| asset.acquisition_id != first.acquisition_id)
    }) {
        return Err(invalid("numeric raster plan mixes acquisitions"));
    }
    let grids = grids(area, resolution)?;
    let mut planned = Vec::new();
    let mut fingerprints = Vec::new();
    let mut retained_estimate = 0u64;
    for asset in assets {
        ctx.check()?;
        let result = (|| {
            if asset.acquisition_id.trim().is_empty() || asset.acquisition_id.len() > 1024 {
                return Err(invalid(
                    "numeric raster requires a frozen acquisition identity",
                ));
            }
            match asset.kind {
                AssetKind::HeightRaster => Ok((
                    vec![FrozenPair {
                        surface: plan_input(&asset.surface, area, &grids, ctx, false)?,
                        ground: None,
                        grid: None,
                    }],
                    None,
                )),
                AssetKind::RasterPair | AssetKind::AlignedRasterPair => {
                    let surface = plan_input(&asset.surface, area, &grids, ctx, false)?;
                    let ground = plan_input(paired_ground(asset)?, area, &grids, ctx, false)?;
                    if let (Some(surface), Some(ground)) = (&surface.geo, &ground.geo) {
                        if asset.kind == AssetKind::AlignedRasterPair {
                            surface.compatible_aligned(ground)?;
                        } else {
                            surface.compatible(ground)?;
                        }
                    }
                    Ok((
                        vec![FrozenPair {
                            surface,
                            ground: Some(ground),
                            grid: None,
                        }],
                        None,
                    ))
                }
                AssetKind::ArcGisPair => Ok((plan_exports(asset, area, &grids, ctx)?, None)),
                AssetKind::WcsPair => plan_england_wcs(asset, &grids, ctx),
                _ => Err(invalid("point assets cannot enter a numeric raster plan")),
            }
        })();
        let (inputs, failure) = match result {
            Ok(result) => result,
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
            Err(error) => (Vec::new(), Some(error)),
        };
        retained_estimate = retained_estimate.saturating_add(
            serde_json::to_vec(&(asset, &inputs))
                .map_err(|_| invalid("could not measure frozen raster metadata"))?
                .len() as u64
                * 2,
        );
        if retained_estimate > MAX_RETAINED_BYTES {
            return Err(oversized(
                "frozen raster metadata exceeds its retained-byte allowance",
            ));
        }
        crate::engine::lidar::surface::memory::admit_bytes(retained_estimate + 256 * 1024 * 1024)?;
        let mut semantic = asset.clone();
        semantic.surface.mirrors = None;
        semantic.surface.token_url = None;
        if let Some(ground) = &mut semantic.ground {
            ground.mirrors = None;
            ground.token_url = None;
        }
        let frozen: Vec<_> = inputs
            .iter()
            .map(|pair| {
                (
                    &pair.surface.identity,
                    pair.surface.length,
                    &pair.surface.ranges,
                    pair.ground
                        .as_ref()
                        .map(|ground| (&ground.identity, ground.length, &ground.ranges)),
                )
            })
            .collect();
        let fingerprint = (semantic, frozen, failure.as_ref().map(|e| &e.detail));
        fingerprints.push(if asset.kind == AssetKind::WcsPair {
            let output_grids = inputs.iter().map(|pair| &pair.grid).collect::<Vec<_>>();
            crate::engine::coverage_cache::stable_digest(&(fingerprint, output_grids))
        } else {
            crate::engine::coverage_cache::stable_digest(&fingerprint)
        });
        planned.push(FrozenAsset {
            asset: asset.clone(),
            inputs,
            failure,
        });
    }
    let mut locations = BTreeMap::new();
    let mut dependencies = Vec::new();
    for (asset, frozen) in planned.iter().enumerate() {
        for (crop, pair) in frozen.inputs.iter().enumerate() {
            for (ground, input) in [(false, Some(&pair.surface)), (true, pair.ground.as_ref())] {
                let Some(input) = input else { continue };
                for (index, range) in input.ranges.iter().enumerate() {
                    let id = dependency_id(input, range);
                    if locations.contains_key(&id) {
                        continue;
                    }
                    if locations.len() >= MAX_DEPENDENCIES {
                        return Err(oversized(
                            "numeric raster dependency count exceeds its budget",
                        ));
                    }
                    retained_estimate = retained_estimate.saturating_add(id.len() as u64 * 2 + 192);
                    if retained_estimate > MAX_RETAINED_BYTES {
                        return Err(oversized(
                            "numeric dependency metadata exceeds its retained-byte allowance",
                        ));
                    }
                    locations.insert(id.clone(), (asset, crop, ground, index));
                    dependencies.push(RasterDependency {
                        id,
                        compressed_bytes: Some(range.size),
                    });
                }
            }
        }
    }
    let retained = std::mem::size_of::<FrozenRasterPlan>() as u64
        + planned
            .iter()
            .map(|asset| {
                serde_json::to_vec(&asset.asset).map_or(0, |v| v.len()) as u64
                    + asset
                        .inputs
                        .iter()
                        .map(|pair| serde_json::to_vec(pair).map_or(0, |v| v.len()) as u64)
                        .sum::<u64>()
                    + asset
                        .failure
                        .as_ref()
                        .map_or(0, |error| error.detail.capacity() as u64)
            })
            .sum::<u64>()
            * 2
        + dependencies
            .iter()
            .map(|dependency| dependency.id.capacity() as u64 * 2 + 192)
            .sum::<u64>();
    crate::engine::lidar::surface::memory::admit_bytes(
        retained.saturating_mul(32) + 256 * 1024 * 1024,
    )?;
    let area_digest = area_digest(area, resolution);
    let integrity =
        crate::engine::coverage_cache::stable_digest(&(area_digest, fingerprints, &dependencies));
    Ok(FrozenRasterPlan {
        assets: planned,
        dependencies,
        locations,
        area_digest,
        integrity,
        generation: ctx.generation,
        retained,
    })
}

fn reopen(input: &FrozenInput, ctx: &ReadContext) -> SurfaceResult<io::HttpRangeReader> {
    let reader = io::HttpRangeReader::open(&input.spec, ctx)?;
    if reader.identity() != input.identity || reader.len() != input.length {
        return Err(invalid(
            "numeric raster entity changed since planning; replan this acquisition",
        ));
    }
    Ok(reader)
}
fn open_frozen(
    input: &FrozenInput,
    role: ArchiveRole,
    ctx: &ReadContext,
) -> SurfaceResult<NumericTiff<Box<dyn RasterRead>>> {
    if input.snapshot.is_some() {
        let bytes = read_snapshot(input, Some(ctx))?;
        let bytes = if input.archive {
            archive_tiff(bytes, role, ctx)?
        } else {
            bytes
        };
        return NumericTiff::open(
            Box::new(Cursor::new(bytes)) as Box<dyn RasterRead>,
            &input.spec,
        );
    }
    let mut reader = reopen(input, ctx)?;
    if input.archive {
        let mut bytes = vec![0; input.length as usize];
        for bytes in bytes.chunks_mut(BLOCK_BYTES as usize) {
            ctx.check()?;
            reader
                .read_exact(bytes)
                .map_err(|e| stream_error(e, "frozen numeric ZIP read failed"))?;
        }
        let selected = archive_tiff(bytes, role, ctx)?;
        NumericTiff::open(
            Box::new(Cursor::new(selected)) as Box<dyn RasterRead>,
            &input.spec,
        )
    } else {
        NumericTiff::open(Box::new(reader) as Box<dyn RasterRead>, &input.spec)
    }
}
pub(crate) fn build_planned(
    plan: &FrozenRasterPlan,
    asset: &RemoteAsset,
    area: &RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<Vec<SuppliedCrop>> {
    plan.check(ctx)?;
    if plan.area_digest != area_digest(area, resolution) {
        return Err(invalid(
            "numeric raster selection does not match requested geometry or resolution",
        ));
    }
    let frozen = plan
        .assets
        .iter()
        .find(|frozen| {
            frozen.asset.id == asset.id
                && frozen.asset.acquisition_id == asset.acquisition_id
                && frozen.asset.kind == asset.kind
                && frozen.asset.surface.url == asset.surface.url
                && frozen.asset.ground.as_ref().map(|ground| &ground.url)
                    == asset.ground.as_ref().map(|ground| &ground.url)
        })
        .ok_or_else(|| invalid("numeric raster asset is absent from the frozen plan"))?;
    if frozen.inputs.is_empty()
        && let Some(error) = &frozen.failure
    {
        return Err(error.clone());
    }
    let grids = grids(area, resolution)?;
    if frozen.inputs.iter().any(|pair| {
        pair.surface.archive || pair.ground.as_ref().is_some_and(|ground| ground.archive)
    }) {
        // Two selected TIFF members can remain cursor-backed while another
        // bounded archive is inflated. Admit that peak before reading either
        // member; ordinary range-backed COGs retain the 256 MiB workspace.
        let cells = grids
            .iter()
            .map(|grid| grid.width * grid.height)
            .sum::<usize>();
        crate::engine::lidar::surface::memory::admit_bytes(cells as u64 * 16 + 576 * 1024 * 1024)?;
    }
    let mut result = Vec::new();
    for pair in &frozen.inputs {
        let mut surface = open_frozen(
            &pair.surface,
            if asset.kind == AssetKind::HeightRaster {
                ArchiveRole::RelativeHeight
            } else {
                ArchiveRole::Surface
            },
            ctx,
        )?;
        let mut ground = pair
            .ground
            .as_ref()
            .map(|input| open_frozen(input, ArchiveRole::Ground, ctx))
            .transpose()?;
        if let Some(ground) = &ground {
            if asset.kind == AssetKind::AlignedRasterPair {
                surface.geo.compatible_aligned(&ground.geo)?;
            } else {
                surface.geo.compatible(&ground.geo)?;
            }
        }
        let identity = format!(
            "{}:{:x}:{:x}",
            asset.acquisition_id,
            Sha256::digest(pair.surface.identity.as_bytes()),
            Sha256::digest(
                pair.ground
                    .as_ref()
                    .map_or("relative", |input| input.identity.as_str())
                    .as_bytes()
            )
        );
        let selected = pair.grid.as_slice();
        let selected = if selected.is_empty() {
            &grids
        } else {
            selected
        };
        for grid in selected {
            let (height, ground_pixels) =
                sample_crop(&mut surface, ground.as_mut(), grid, area, ctx)?;
            result.push(finish_crop(
                grid,
                height,
                ground_pixels,
                &identity,
                surface.geo.datum.as_deref().unwrap_or("relative height"),
                ctx,
            )?);
        }
    }
    plan.check(ctx)?;
    Ok(result)
}

pub(crate) fn prefetch_selected_progress(
    plan: &FrozenRasterPlan,
    wanted: &HashSet<String>,
    ctx: &ReadContext,
    mut on_event: impl FnMut(&str, Option<SurfaceError>),
) -> SurfaceResult<usize> {
    plan.check(ctx)?;
    let mut count = 0;
    let mut seen = HashSet::new();
    for asset in &plan.assets {
        for pair in &asset.inputs {
            for input in [Some(&pair.surface), pair.ground.as_ref()]
                .into_iter()
                .flatten()
            {
                let ranges: Vec<_> = input
                    .ranges
                    .iter()
                    .filter(|range| {
                        let id = dependency_id(input, range);
                        wanted.contains(&id) && seen.insert(id)
                    })
                    .collect();
                if ranges.is_empty() {
                    continue;
                }
                if input.snapshot.is_some() {
                    let result = read_snapshot(input, Some(ctx));
                    for range in ranges {
                        match &result {
                            Ok(_) => {
                                count += 1;
                                on_event(&dependency_id(input, range), None);
                            }
                            Err(error) if crate::engine::lidar::report::fatal(error) => {
                                return Err(error.clone());
                            }
                            Err(error) => {
                                on_event(&dependency_id(input, range), Some(error.clone()))
                            }
                        }
                    }
                    continue;
                }
                let mut reader = match reopen(input, ctx) {
                    Ok(reader) => reader,
                    Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
                    Err(error) => {
                        for range in ranges {
                            on_event(&dependency_id(input, range), Some(error.clone()));
                        }
                        continue;
                    }
                };
                let mut scratch = vec![0; 1024 * 1024];
                let mut position = 0;
                let pending: HashSet<_> = ranges
                    .iter()
                    .map(|range| dependency_id(input, range))
                    .collect();
                for span in transfer_spans(&input.ranges, input.length) {
                    let events: Vec<_> = input.ranges[span.first..span.end]
                        .iter()
                        .filter(|range| pending.contains(&dependency_id(input, range)))
                        .collect();
                    if events.is_empty() {
                        continue;
                    }
                    plan.check(ctx)?;
                    let result = (|| {
                        if span.range.size > BLOCK_BYTES {
                            // Full selected windows share the canonical cache
                            // format used by point prefetch; no sparse bytes
                            // outside this selected span are fetched here.
                            reader.retain_point_blocks(span.range.offset, span.range.size)?;
                            return Ok(());
                        }
                        if position != span.range.offset {
                            reader
                                .seek(SeekFrom::Start(span.range.offset))
                                .map_err(|e| stream_error(e, "numeric prefetch seek failed"))?;
                        }
                        reader
                            .read_exact(&mut scratch[..span.range.size as usize])
                            .map_err(|e| stream_error(e, "numeric prefetch read failed"))?;
                        position = span.range.offset + span.range.size;
                        Ok(())
                    })();
                    if let Err(error) = &result
                        && crate::engine::lidar::report::fatal(error)
                    {
                        return Err(error.clone());
                    }
                    for range in events {
                        let id = dependency_id(input, range);
                        match &result {
                            Err(error) => on_event(&id, Some(error.clone())),
                            Ok(())
                                if !io::range_cached_small(
                                    &input.identity,
                                    input.length,
                                    range.offset,
                                    range.size,
                                ) =>
                            {
                                on_event(
                                    &id,
                                    Some(SurfaceError::new(
                                        SurfaceErrorCode::CacheSerializationFailed,
                                        "numeric raster dependency could not be retained; check the cache budget",
                                    )),
                                )
                            }
                            Ok(()) => {
                                count += 1;
                                on_event(&id, None);
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(count)
}

// The Environment Agency publishes these two 2022 national composites on the
// same British National Grid. Request small, metre-aligned numeric windows and
// freeze the returned TIFFs; a WCS URL alone is not an immutable dependency.
fn england_wcs_window(grid: &Grid, transform: &Transform) -> SurfaceResult<[i64; 4]> {
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for n in 0..=32 {
        let t = n as f64 / 32.;
        let lon = grid.bounds.west + (grid.bounds.east - grid.bounds.west) * t;
        let lat = grid.bounds.south + (grid.bounds.north - grid.bounds.south) * t;
        for (lon, lat) in [
            (lon, grid.bounds.south),
            (lon, grid.bounds.north),
            (grid.bounds.west, lat),
            (grid.bounds.east, lat),
        ] {
            let (x, y) = transform.to_source(lon, lat)?;
            bounds[0] = bounds[0].min(x);
            bounds[1] = bounds[1].min(y);
            bounds[2] = bounds[2].max(x);
            bounds[3] = bounds[3].max(y);
        }
    }
    let b = [
        (bounds[0].floor() as i64 - 2).max(80000),
        (bounds[1].floor() as i64 - 2).max(4000),
        (bounds[2].ceil() as i64 + 2).min(656000),
        (bounds[3].ceil() as i64 + 2).min(665000),
    ];
    if b[2] <= b[0] || b[3] <= b[1] {
        return Err(SurfaceError::new(
            SurfaceErrorCode::NoAcquisitionCoverage,
            "England WCS window is outside the service grid",
        ));
    }
    if (b[2] - b[0]).saturating_mul(b[3] - b[1]) > MAX_CELLS as i64 {
        return Err(oversized("England WCS window exceeds its cell limit"));
    }
    Ok(b)
}

/// Split at an existing output pixel edge so neither child resamples the grid.
fn split_england_wcs_grid(grid: &Grid) -> Option<[Grid; 2]> {
    let mut first = grid.clone();
    let mut second = grid.clone();
    if grid.width > 1 && grid.width >= grid.height {
        first.width = grid.width / 2;
        second.width -= first.width;
        let split = grid.bounds.west
            + (grid.bounds.east - grid.bounds.west) * first.width as f64 / grid.width as f64;
        first.bounds.east = split;
        second.bounds.west = split;
    } else if grid.height > 1 {
        first.height = grid.height / 2;
        second.height -= first.height;
        let split = grid.bounds.north
            - (grid.bounds.north - grid.bounds.south) * first.height as f64 / grid.height as f64;
        first.bounds.south = split;
        second.bounds.north = split;
    } else {
        return None;
    }
    Some([first, second])
}

fn plan_england_wcs(
    asset: &RemoteAsset,
    grids: &[Grid],
    ctx: &ReadContext,
) -> SurfaceResult<(Vec<FrozenPair>, Option<SurfaceError>)> {
    const MAX_WINDOWS: usize = 256;
    let ground = paired_ground(asset)?;
    let surface_url = "https://environment.data.gov.uk/geoservices/datasets/9ba4d5ac-d596-445a-9056-dae3ddec0178/wcs";
    let ground_url = "https://environment.data.gov.uk/geoservices/datasets/13787b9a-26a4-4775-8523-806d13af58fc/wcs";
    if asset.surface.url != surface_url
        || ground.url != ground_url
        || asset.surface.vertical_datum.is_none()
        || asset.surface.vertical_datum != ground.vertical_datum
        || asset.surface.vertical_scale_m != Some(1.)
        || ground.vertical_scale_m != Some(1.)
    {
        return Err(invalid(
            "England WCS pair does not match the verified national composites",
        ));
    }
    let transform = Transform::new(27700)?;
    let mut inputs = Vec::new();
    let mut failure = None;
    let mut pending: Vec<_> = grids.iter().rev().cloned().collect();
    let mut window_count = pending.len();
    while let Some(grid) = pending.pop() {
        ctx.check()?;
        let b = match england_wcs_window(&grid, &transform) {
            Ok(bounds) => bounds,
            Err(error) => {
                if error.code == SurfaceErrorCode::SurfaceTooLarge
                    && window_count < MAX_WINDOWS
                    && let Some([first, second]) = split_england_wcs_grid(&grid)
                {
                    window_count += 1;
                    pending.extend([second, first]);
                } else {
                    failure.get_or_insert_with(|| invalid(error.detail));
                }
                continue;
            }
        };
        let fetch = |source: &AssetSpec, coverage: &str| -> SurfaceResult<FrozenInput> {
            let mut url =
                reqwest::Url::parse(&source.url).map_err(|_| invalid("invalid WCS URL"))?;
            url.query_pairs_mut()
                .append_pair("service", "WCS")
                .append_pair("version", "2.0.1")
                .append_pair("request", "GetCoverage")
                .append_pair("coverageId", coverage)
                .append_pair("subset", &format!("E({},{})", b[0], b[2]))
                .append_pair("subset", &format!("N({},{})", b[1], b[3]))
                .append_pair("format", "image/tiff");
            let mut spec = source.clone();
            spec.url = url.to_string();
            let input = snapshot_input(&spec, true, ctx)?;
            let geo = input
                .geo
                .as_ref()
                .ok_or_else(|| invalid("WCS response is not a numeric TIFF"))?;
            let expected = [b[0] as f64, 1., 0., b[3] as f64, 0., -1.];
            if geo.epsg != 27700
                || geo.width as i64 != b[2] - b[0]
                || geo.height as i64 != b[3] - b[1]
                || geo
                    .affine
                    .iter()
                    .zip(expected)
                    .any(|(a, b)| (a - b).abs() > 0.001)
            {
                return Err(invalid("England WCS changed the requested numeric grid"));
            }
            Ok(input)
        };
        let pair = (|| {
            let surface = fetch(
                &asset.surface,
                "9ba4d5ac-d596-445a-9056-dae3ddec0178__Lidar_Composite_Elevation_LZ_DSM_1m",
            )?;
            let ground = fetch(
                ground,
                "13787b9a-26a4-4775-8523-806d13af58fc__Lidar_Composite_Elevation_DTM_1m",
            )?;
            if let (Some(surface), Some(ground)) = (&surface.geo, &ground.geo) {
                surface.compatible(ground)?;
            } else {
                return Err(invalid("England WCS pair lacks numeric georeferencing"));
            }
            Ok(FrozenPair {
                surface,
                ground: Some(ground),
                grid: Some(grid),
            })
        })();
        match pair {
            Ok(pair) => inputs.push(pair),
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error),
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    Ok((inputs, failure))
}

fn plan_exports(
    asset: &RemoteAsset,
    area: &RequestGeometry,
    grids: &[Grid],
    ctx: &ReadContext,
) -> SurfaceResult<Vec<FrozenPair>> {
    let ground = paired_ground(asset)?;
    let metadata = |spec: &AssetSpec| -> SurfaceResult<Value> {
        let mut url = service_url(spec, None)?;
        url.query_pairs_mut().append_pair("f", "json");
        io::get_json(url.as_str(), ctx)
    };
    let surface_metadata = metadata(&asset.surface)?;
    let ground_metadata = metadata(ground)?;
    compatible_services(&surface_metadata, &ground_metadata)?;
    let surface = inspect_service(&surface_metadata, &asset.surface)?;
    let ground = inspect_service(&ground_metadata, ground)?;
    if surface.vertical_datum.is_none()
        || surface.vertical_datum != ground.vertical_datum
        || surface.vertical_scale_m != ground.vertical_scale_m
    {
        return Err(invalid(
            "ImageServer DSM/DTM pair lacks compatible vertical references",
        ));
    }
    let mut inputs = Vec::new();
    for grid in grids {
        check_service_extent(&surface_metadata, grid)?;
        check_service_extent(&ground_metadata, grid)?;
        for metadata in [&surface_metadata, &ground_metadata] {
            if metadata
                .get("maxImageWidth")
                .and_then(Value::as_u64)
                .is_some_and(|n| grid.width as u64 > n)
                || metadata
                    .get("maxImageHeight")
                    .and_then(Value::as_u64)
                    .is_some_and(|n| grid.height as u64 > n)
            {
                return Err(oversized(
                    "numeric crop exceeds the ImageServer export dimensions",
                ));
            }
        }
        let export = |original: &AssetSpec, numeric: &AssetSpec| -> SurfaceResult<FrozenInput> {
            let mut url = reqwest::Url::parse(&export_url(original, grid)?)
                .map_err(|_| invalid("invalid ImageServer export URL"))?;
            let pairs: Vec<_> = url
                .query_pairs()
                .map(|(key, value)| {
                    let json = key == "f" && value == "image";
                    (
                        key.into_owned(),
                        if json {
                            "json".to_owned()
                        } else {
                            value.into_owned()
                        },
                    )
                })
                .collect();
            url.set_query(None);
            url.query_pairs_mut().extend_pairs(pairs);
            let response = io::get_json(url.as_str(), ctx)?;
            if response.get("error").is_some() {
                return Err(invalid("ImageServer numeric export failed"));
            }
            let href = response
                .get("href")
                .and_then(Value::as_str)
                .ok_or_else(|| invalid("ImageServer export has no immutable TIFF delivery URL"))?;
            let mut spec = numeric.clone();
            spec.url = href.to_owned();
            spec.token_url = None;
            spec.mirrors = None;
            let input = plan_input(&spec, area, std::slice::from_ref(grid), ctx, true)?;
            let geo = input
                .geo
                .as_ref()
                .ok_or_else(|| invalid("ImageServer export must be a numeric TIFF"))?;
            let expected = [
                grid.bounds.west,
                (grid.bounds.east - grid.bounds.west) / grid.width as f64,
                0.,
                grid.bounds.north,
                0.,
                -(grid.bounds.north - grid.bounds.south) / grid.height as f64,
            ];
            if geo.width as usize != grid.width
                || geo.height as usize != grid.height
                || geo.epsg != 4326
                || geo
                    .affine
                    .iter()
                    .zip(expected)
                    .any(|(a, b)| (a - b).abs() > 1e-10 * a.abs().max(b.abs()).max(1.))
            {
                return Err(invalid(
                    "ImageServer changed the requested numeric export grid",
                ));
            }
            Ok(input)
        };
        inputs.push(FrozenPair {
            surface: export(&asset.surface, &surface)?,
            ground: Some(export(
                asset.ground.as_ref().unwrap_or(&asset.surface),
                &ground,
            )?),
            grid: Some(grid.clone()),
        });
    }
    Ok(inputs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::lidar::{
        PairRequest, Terminal, catalog,
        geometry::{LocalFrame, RequestGeometry},
        plan,
    };
    use crate::engine::propagation::DsmSource;
    use std::{
        io::Write,
        net::{TcpListener, TcpStream},
        sync::atomic::{AtomicBool, AtomicUsize, Ordering},
        thread,
    };

    #[test]
    fn england_wcs_window_is_bounded_and_metre_aligned() {
        let transform = Transform::new(27700).unwrap();
        let grid = Grid {
            bounds: RasterBounds {
                west: -0.128,
                east: -0.1279,
                south: 51.503,
                north: 51.5031,
            },
            width: 10,
            height: 10,
        };
        let b = england_wcs_window(&grid, &transform).unwrap();
        assert!(b[0] > 500_000 && b[2] < 600_000);
        assert!(b[1] > 100_000 && b[3] < 200_000);
        assert!(b[2] > b[0] && b[3] > b[1]);
        let huge = Grid {
            bounds: RasterBounds {
                west: -4.,
                east: 1.,
                south: 50.,
                north: 54.,
            },
            width: 1,
            height: 1,
        };
        assert!(england_wcs_window(&huge, &transform).is_err());
    }

    #[test]
    fn england_wcs_splits_oversized_windows_on_output_pixel_edges() {
        let transform = Transform::new(27700).unwrap();
        let parent = Grid {
            bounds: RasterBounds {
                west: -0.15,
                east: -0.105,
                south: 51.49,
                north: 51.51,
            },
            width: 1501,
            height: 1000,
        };
        assert_eq!(
            england_wcs_window(&parent, &transform).unwrap_err().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        let [first, second] = split_england_wcs_grid(&parent).unwrap();
        assert!(england_wcs_window(&first, &transform).is_ok());
        assert!(england_wcs_window(&second, &transform).is_ok());
        let before = parent.centre(first.width - 1).0;
        let after = parent.centre(first.width).0;
        assert!((first.centre(first.width - 1).0 - before).abs() < 1e-12);
        assert!((second.centre(0).0 - after).abs() < 1e-12);
    }

    #[test]
    fn england_wcs_keeps_the_correct_crop_when_another_window_fails() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let area = RequestGeometry {
            frame: LocalFrame::centered(51.503, -0.128),
            rings: vec![vec![
                (-30., -10.),
                (30., -10.),
                (30., 10.),
                (-30., 10.),
                (-30., -10.),
            ]],
            crops: vec![(-30., -10., -10., 10.), (10., 30., -10., 10.)],
        };
        let ctx = context(&area);
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("uk-england-ea-lidar").unwrap();
        let mut found = crate::engine::lidar::remote::discovery::discover_in_catalog(
            source,
            &catalog,
            [-0.13, 51.50, -0.12, 51.51],
            &ctx,
        )
        .unwrap();
        let asset = &mut found.assets[0];
        let grid = Grid::for_crop(&area, area.crops[1], 2.).unwrap();
        let bounds = england_wcs_window(&grid, &Transform::new(27700).unwrap()).unwrap();
        // Both requests receive the right-hand window, so the left-hand one
        // fails its numeric registration check independently of transport.
        let server = Server::with_mode(england_window_tiff(bounds), Mode::Whole);
        let mirror = crate::engine::geodata_sources::MirrorEndpoint::new("fixture", &server.url);
        asset.surface.mirrors = Some(vec![mirror.clone()]);
        asset.ground.as_mut().unwrap().mirrors = Some(vec![mirror]);

        let plan = plan_assets(std::slice::from_ref(asset), &area, 2., &ctx).unwrap();
        assert_eq!(plan.planning_failures(), 1);
        assert_eq!(plan.dependencies().len(), 2);
        let crops = build_planned(&plan, asset, &area, 2., &ctx).unwrap();
        assert_eq!(crops.len(), 1);
        let (lat, lon) = area.frame.inverse(20., 0.);
        assert_eq!(crops[0].height.nearest(lat, lon), Some(0.));
        let (lat, lon) = area.frame.inverse(-20., 0.);
        assert_eq!(crops[0].height.nearest(lat, lon), None);
    }

    fn england_window_tiff(bounds: [i64; 4]) -> Vec<u8> {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut bytes = Cursor::new(Vec::new());
        let width = (bounds[2] - bounds[0]) as u32;
        let height = (bounds[3] - bounds[1]) as u32;
        {
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(width, height).unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[1., 1., 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::ModelTiepointTag,
                    &[0., 0., 0., bounds[0] as f64, bounds[3] as f64, 0.][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 5, 1024, 0, 1, 1, 1025, 0, 1, 1, 3072, 0, 1, 27700, 4099, 0, 1,
                        9001, 4096, 0, 1, 5701,
                    ][..],
                )
                .unwrap();
            image
                .write_data(&vec![8.; (width * height) as usize])
                .unwrap();
        }
        bytes.into_inner()
    }

    struct Server {
        url: String,
        changed: Arc<AtomicBool>,
        bytes: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        join: Option<thread::JoinHandle<()>>,
        requests: Arc<std::sync::Mutex<Vec<String>>>,
    }
    #[derive(Clone, Copy)]
    enum Mode {
        Range,
        Whole,
        Export,
    }
    impl Server {
        fn new(body: Vec<u8>) -> Self {
            Self::with_mode(body, Mode::Range)
        }
        fn with_mode(body: Vec<u8>, mode: Mode) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let address = listener.local_addr().unwrap();
            let changed = Arc::new(AtomicBool::new(false));
            let bytes = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
            let captured = requests.clone();
            let (server_changed, server_bytes, server_stop) =
                (changed.clone(), bytes.clone(), stop.clone());
            let join = thread::spawn(move || {
                while !server_stop.load(Ordering::Acquire) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        thread::sleep(std::time::Duration::from_millis(2));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    stream
                        .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                        .unwrap();
                    let mut request = Vec::new();
                    let mut chunk = [0; 1024];
                    while request.len() < 16 * 1024 && !request.ends_with(b"\r\n\r\n") {
                        match stream.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => request.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
                    captured.lock().unwrap().push(request.clone());
                    let range = request
                        .lines()
                        .find_map(|line| line.strip_prefix("range: bytes="));
                    if matches!(mode, Mode::Whole)
                        || (matches!(mode, Mode::Export) && range.is_none())
                    {
                        let response = if matches!(mode, Mode::Whole) {
                            body.clone()
                        } else if request
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .contains("/exportimage?")
                        {
                            serde_json::to_vec(
                                &serde_json::json!({"href":format!("http://{address}/source.tif")}),
                            )
                            .unwrap()
                        } else {
                            serde_json::to_vec(&serde_json::json!({"bandCount":1,"pixelType":"F32","serviceDataType":"esriImageServiceDataTypeElevation",
                                "spatialReference":{"wkid":4326,"vcsWkid":5703},"heightModelInfo":{"heightUnit":"meter"},"pixelSizeX":0.00001,"pixelSizeY":0.00001,
                                "extent":{"xmin":-123.,"xmax":-122.99,"ymin":47.99,"ymax":48.,"spatialReference":{"wkid":4326}}})).unwrap()
                        };
                        let headers = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            response.len()
                        );
                        let _ = stream.write_all(headers.as_bytes());
                        if stream.write_all(&response).is_ok() {
                            server_bytes.fetch_add(response.len(), Ordering::AcqRel);
                        }
                        continue;
                    }
                    let Some((start, end)) =
                        range.and_then(|v| v.split_once('-')).and_then(|(a, b)| {
                            Some((a.parse::<usize>().ok()?, b.trim().parse::<usize>().ok()?))
                        })
                    else {
                        continue;
                    };
                    let etag = if server_changed.load(Ordering::Acquire) {
                        "second"
                    } else {
                        "first"
                    };
                    let total = body.len();
                    let Some(body) = body.get(start..=end) else {
                        continue;
                    };
                    let length = body.len();
                    // The fixture source is fixed-size; only its immutable validator changes.
                    let headers = format!(
                        "HTTP/1.1 206 Partial Content\r\nContent-Length: {length}\r\nContent-Range: bytes {start}-{end}/{total}\r\nETag: \"{etag}\"\r\nConnection: close\r\n\r\n"
                    );
                    let _ = stream.write_all(headers.as_bytes());
                    if stream.write_all(body).is_ok() {
                        server_bytes.fetch_add(length, Ordering::AcqRel);
                    }
                }
            });
            Self {
                url: format!("http://{address}/source.tif"),
                changed,
                bytes,
                stop,
                join: Some(join),
                requests,
            }
        }
    }
    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(
                self.url
                    .trim_start_matches("http://")
                    .split('/')
                    .next()
                    .unwrap(),
            );
            if let Some(join) = self.join.take() {
                join.join().unwrap();
            }
        }
    }

    fn source() -> Vec<u8> {
        source_with_size(128, -123., 48.)
    }

    fn source_with_size(size: u32, west: f64, north: f64) -> Vec<u8> {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut cursor = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut cursor).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(size, size).unwrap();
            image.rows_per_strip(8).unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[0.00001, 0.00001, 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., west, north, 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 5, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 4099, 0, 1,
                        9001, 4096, 0, 1, 5703,
                    ][..],
                )
                .unwrap();
            image
                .write_data(&vec![8.; size as usize * size as usize])
                .unwrap();
        }
        cursor.into_inner()
    }
    fn geometry() -> RequestGeometry {
        RequestGeometry {
            frame: LocalFrame::centered(47.999355, -122.999355),
            rings: vec![vec![(-4., -4.), (4., -4.), (4., 4.), (-4., 4.), (-4., -4.)]],
            crops: vec![(-4., 4., -4., 4.)],
        }
    }
    fn context(area: &RequestGeometry) -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::super::area_bounds(area),
        }
    }
    fn asset(url: &str) -> RemoteAsset {
        RemoteAsset {
            id: "tile".into(),
            acquisition_id: "survey".into(),
            year: 2025,
            kind: AssetKind::HeightRaster,
            surface: AssetSpec::new(url),
            ground: None,
            bbox: None,
        }
    }

    #[test]
    #[ignore = "requires public Welsh Government LiDAR COGs and network access"]
    fn live_wales_lidar_pair_plans_and_reads_a_small_cardiff_crop() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(
            "../../../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        let source = catalog.source("uk-wales-lidar").unwrap();
        let area = RequestGeometry {
            frame: LocalFrame::centered(51.4816, -3.1791),
            rings: vec![vec![(-5., -5.), (5., -5.), (5., 5.), (-5., 5.), (-5., -5.)]],
            crops: vec![(-5., 5., -5., 5.)],
        };
        let ctx = context(&area);
        let found = crate::engine::lidar::remote::discovery::discover_in_catalog(
            source,
            &catalog,
            [-3.18, 51.48, -3.178, 51.483],
            &ctx,
        )
        .unwrap();
        assert_eq!(found.assets.len(), 1);
        let plan = plan_assets(&found.assets, &area, 2., &ctx).unwrap();
        assert_eq!(plan.planning_failures(), 0, "{:?}", plan.assets);
        let crops = build_planned(&plan, &found.assets[0], &area, 2., &ctx).unwrap();
        assert!(!crops.is_empty());
    }

    #[test]
    fn frozen_raster_plan_counts_cold_chunks_unions_links_and_restores_without_payload_downloads() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        // Metadata planning reads up to 1 MiB ahead. Place the sampled strips
        // in the middle of a larger TIFF so that a cold payload remains.
        let server = Server::new(source_with_size(1024, -123.00448, 48.00448));
        let area = geometry();
        let ctx = context(&area);
        let asset = asset(&server.url);
        let execution =
            Arc::new(plan_assets(std::slice::from_ref(&asset), &area, 1., &ctx).unwrap());
        assert_eq!(execution.planning_failures(), 0);
        assert!(
            execution
                .dependencies()
                .iter()
                .any(|dependency| !execution.dependency_cached(&dependency.id))
        );
        let terminal = |id: &str| Terminal {
            node_id: id.into(),
            name: id.into(),
            lat: area.frame.origin_lat,
            lon: area.frame.origin_lon,
            height_agl_m: 2.,
        };
        let request = PairRequest {
            label: "fixture".into(),
            distance_m: 0.,
            a: terminal("a"),
            b: terminal("b"),
            corridor_spans: Vec::new(),
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: Some("raster-fixture".into()),
            catalog_revision: Some([7; 32]),
            corridor_half_width_m: 10.,
            surface_context_m: 0.,
            dsm_resolution_m: 1.,
            surface_footprints_only: true,
            clutter_footprints: area.rings.clone(),
        };
        let selected = Arc::new(plan::RequestPlan {
            request,
            geometry: area.clone(),
            remote: Some(Arc::new(super::super::super::Discovery {
                assets: vec![asset.clone()],
                complete: true,
                notes: Vec::new(),
            })),
            remote_points: vec![None],
            remote_rasters: vec![Some(execution.clone())],
            coverage: catalog::CorridorCoverage {
                acquisitions: vec![catalog::Acquisition {
                    id: "survey".into(),
                    year: 2025,
                    ept_url: server.url.clone(),
                    source: DsmSource::Usgs3dep,
                    rings: Vec::new(),
                    polygons: Vec::new(),
                    point_count: None,
                }],
                covered_fraction: 1.,
                catalog_complete: true,
            },
            acquisitions: vec![Ok(None)],
        });
        let global = plan::plan_resolved(
            &[Some(selected.clone()), Some(selected.clone())],
            &ctx.cancel,
        )
        .unwrap();
        assert_eq!(global.total_tiles(), execution.dependencies().len());
        assert!(global.missing_tiles() > 0);
        assert_eq!(global.per_request[0], global.per_request[1]);
        assert!(global.estimated_point_cloud_bytes > 0);
        let missing_bytes = global.per_request[0]
            .missing
            .iter()
            .map(|id| {
                execution
                    .dependencies()
                    .iter()
                    .find(|dependency| &dependency.id == id)
                    .unwrap()
                    .compressed_bytes
                    .unwrap()
            })
            .sum::<u64>();
        assert_eq!(global.estimated_download_bytes(None), Some(missing_bytes));
        assert_eq!(
            global.estimated_download_bytes(Some(14 * 1024 * 1024)),
            Some(missing_bytes)
        );
        let mut updates = Vec::new();
        let fetched = plan::prefetch_for_download_generation(
            &global,
            &ctx.cancel,
            ctx.generation,
            |progress| updates.push((progress.done, progress.total, progress.arrived.clone())),
        )
        .unwrap();
        assert_eq!(fetched, global.missing_tiles());
        assert_eq!(updates.last().unwrap().0, global.missing_tiles());
        assert_eq!(
            global.per_request[0].fraction_ready(&updates.last().unwrap().2),
            1.
        );
        let before = server.bytes.load(Ordering::Acquire);
        let crops = crate::engine::download_tracker::with_cached_downloads_only(|| {
            build_planned(&execution, &asset, &area, 1., &ctx)
        })
        .unwrap();
        assert!(crops[0].height.tile.has_any_valid_data());
        assert_eq!(server.bytes.load(Ordering::Acquire), before);
        let warm = plan::plan_resolved(&[Some(selected)], &ctx.cancel).unwrap();
        assert_eq!(warm.missing_tiles(), 0);
        assert_eq!(warm.cached_fraction(), 1.);
        assert_eq!(warm.estimated_download_bytes(None), Some(0));
        server.changed.store(true, Ordering::Release);
        assert!(
            build_planned(&execution, &asset, &area, 1., &ctx)
                .err()
                .unwrap()
                .detail
                .contains("changed since planning")
        );
        let changed = plan_assets(std::slice::from_ref(&asset), &area, 1., &ctx).unwrap();
        assert_ne!(changed.integrity_digest(), execution.integrity_digest());
    }

    #[test]
    fn arcgis_plan_freezes_numeric_export_href_preserving_acquisition_and_grid() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let area = geometry();
        let ctx = context(&area);
        let grid = Grid::for_crop(&area, area.crops[0], 1.).unwrap();
        let body = encode_tiff(&grid, &vec![8.; grid.width * grid.height]).unwrap();
        let server = Server::with_mode(body, Mode::Export);
        let base = server.url.trim_end_matches("/source.tif");
        let mut asset = asset(&format!(
            "{base}/DSM/ImageServer?mosaicRule=%7B%22mosaicMethod%22%3A%22esriMosaicLockRaster%22%2C%22lockRasterIds%22%3A%5B42%5D%7D"
        ));
        asset.kind = AssetKind::ArcGisPair;
        asset.ground = Some(AssetSpec::new(format!(
            "{base}/DTM/ImageServer?mosaicRule=%7B%22mosaicMethod%22%3A%22esriMosaicLockRaster%22%2C%22lockRasterIds%22%3A%5B43%5D%7D"
        )));
        let plan = plan_assets(std::slice::from_ref(&asset), &area, 1., &ctx).unwrap();
        assert_eq!(
            plan.planning_failures(),
            0,
            "{plan:?}; requests={:?}",
            server.requests.lock().unwrap()
        );
        assert!(!plan.dependencies().is_empty());
        assert!(plan.assets[0].inputs[0].surface.identity.contains("etag:"));
        let requests = server.requests.lock().unwrap();
        let exports: Vec<_> = requests
            .iter()
            .filter(|request| request.contains("/exportimage?"))
            .collect();
        assert_eq!(exports.len(), 2);
        for request in exports {
            let path = request
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap();
            let url = reqwest::Url::parse(&format!("http://localhost{path}")).unwrap();
            let query: BTreeMap<_, _> = url.query_pairs().collect();
            assert_eq!(query.get("f").unwrap(), "json");
            assert_eq!(query.get("pixeltype").unwrap(), "f32");
            assert_eq!(query.get("format").unwrap(), "tiff");
            assert_eq!(query.get("imagesr").unwrap(), "4326");
            assert!(query.get("mosaicrule").unwrap().contains("lockrasterids"));
        }
        drop(requests);
        assert!(
            build_planned(&plan, &asset, &area, 1., &ctx).unwrap()[0]
                .ground
                .is_some()
        );
    }

    #[test]
    fn no_range_numeric_zip_is_frozen_by_content_leased_and_checked_on_reuse() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let mut archive = zip::ZipWriter::new(Cursor::new(Vec::new()));
        archive
            .start_file("selected_chm.tif", zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(&source()).unwrap();
        let archive = archive.finish().unwrap().into_inner();
        let server = Server::with_mode(archive, Mode::Whole);
        let asset = asset(&server.url.replace("source.tif", "download.zip"));
        let area = geometry();
        let ctx = context(&area);
        let plan = plan_assets(std::slice::from_ref(&asset), &area, 1., &ctx).unwrap();
        assert_eq!(plan.planning_failures(), 0, "{plan:?}");
        let input = &plan.assets[0].inputs[0].surface;
        let snapshot = input.snapshot.as_ref().unwrap();
        assert!(crate::engine::disk_cache::is_leased(&snapshot.path));
        assert!(plan.dependency_cached(&plan.dependencies[0].id));
        let before = server.bytes.load(Ordering::Acquire);
        let refusal =
            crate::engine::lidar::surface::memory::with_available(384 * 1024 * 1024, || {
                build_planned(&plan, &asset, &area, 1., &ctx)
            })
            .err()
            .unwrap();
        assert_eq!(refusal.code, SurfaceErrorCode::SurfaceTooLarge);
        assert_eq!(
            server.bytes.load(Ordering::Acquire),
            before,
            "archive admission must precede source reads"
        );
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            let warm = plan_assets(std::slice::from_ref(&asset), &area, 1., &ctx).unwrap();
            assert_eq!(warm.integrity_digest(), plan.integrity_digest());
            assert!(
                build_planned(&warm, &asset, &area, 1., &ctx).unwrap()[0]
                    .height
                    .tile
                    .has_any_valid_data()
            );
        });
        assert_eq!(server.bytes.load(Ordering::Acquire), before);
        let mut disabled = asset.clone();
        disabled.surface.mirrors = Some(Vec::new());
        let retained = plan_assets(std::slice::from_ref(&disabled), &area, 1., &ctx).unwrap();
        assert_eq!(retained.planning_failures(), 0, "{retained:?}");
        assert_eq!(retained.integrity_digest(), plan.integrity_digest());
        assert_eq!(server.bytes.load(Ordering::Acquire), before);
        std::fs::write(&snapshot.path, b"corrupted").unwrap();
        assert!(!plan.dependency_cached(&plan.dependencies[0].id));
        assert!(build_planned(&plan, &asset, &area, 1., &ctx).is_err());
    }

    #[test]
    fn contiguous_ranges_above_32_mib_fit_the_transport_request_budget() {
        let length = 64 * 1024 * 1024;
        let ranges: Vec<_> = (0..length)
            .step_by(BLOCK_BYTES as usize)
            .map(|offset| Range {
                offset,
                size: BLOCK_BYTES,
            })
            .collect();
        let spans = transfer_spans(&ranges, length);
        assert_eq!(spans.len(), 64);
        assert_eq!(
            spans.iter().map(|span| span.range.size).sum::<u64>(),
            length
        );
        let sparse: Vec<_> = (0..8192)
            .map(|index| Range {
                offset: index * BLOCK_BYTES * 2,
                size: BLOCK_BYTES,
            })
            .collect();
        assert_eq!(transfer_spans(&sparse, 128 * 1024 * 1024).len(), 8192);
    }
}
