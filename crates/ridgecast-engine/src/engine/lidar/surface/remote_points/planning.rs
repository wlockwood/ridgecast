//! Frozen point payload selections and transport dependencies, separate from raster building.
use super::*;

const BLOCK_BYTES: u64 = 1024 * 1024;

#[derive(Clone, Debug, serde::Serialize)]
pub(crate) struct PointDependency {
    pub id: String,
    pub compressed_bytes: Option<u64>,
}
#[derive(Debug)]
enum PlannedAsset {
    Ept {
        plan: PlannedTiles,
    },
    Copc {
        asset: RemoteAsset,
        metadata: Box<Metadata>,
        selected: Vec<Entry>,
        identity: String,
        length: u64,
    },
    Las {
        asset: RemoteAsset,
        identity: String,
        length: u64,
    },
    Zip {
        plan: zip_selective::ZipPlan,
    },
    CsvPair {
        asset: RemoteAsset,
        objects: [FrozenObject; 2],
    },
    Failed {
        error: SurfaceError,
    },
}
#[derive(Debug)]
struct FrozenObject {
    identity: String,
    length: u64,
}
#[derive(Debug)]
pub(crate) struct PointPlan {
    assets: Vec<PlannedAsset>,
    dependencies: Vec<PointDependency>,
    locations: HashMap<String, (usize, usize)>,
    area_digest: [u8; 32],
    integrity: [u8; 32],
    retained: u64,
    generation: u64,
}
impl PartialEq for PointPlan {
    fn eq(&self, other: &Self) -> bool {
        self.integrity == other.integrity
    }
}
impl Eq for PointPlan {}
fn area_digest(area: &geometry::RequestGeometry, resolution: f64) -> [u8; 32] {
    crate::engine::coverage_cache::stable_digest(&(
        area.frame.origin_lat,
        area.frame.origin_lon,
        area.frame.bearing_rad,
        &area.rings,
        &area.crops,
        resolution,
    ))
}
fn ept_id(plan: &PlannedTiles, key: &str) -> String {
    format!("ept:{}|{key}", plan.base_url)
}
fn range_id(identity: &str, offset: u64, size: u64) -> String {
    format!("range:{identity}|{offset}+{size}")
}
impl PointPlan {
    pub(crate) fn dependencies(&self) -> &[PointDependency] {
        &self.dependencies
    }
    pub(crate) fn retained_bytes(&self) -> u64 {
        self.retained
    }
    pub(crate) fn integrity_digest(&self) -> [u8; 32] {
        self.integrity
    }
    pub(crate) fn planning_failures(&self) -> usize {
        self.assets
            .iter()
            .filter(|asset| matches!(asset, PlannedAsset::Failed { .. }))
            .count()
    }
    pub(crate) fn has_planning_failure_outside_outage(&self) -> bool {
        self.assets.iter().any(|asset| matches!(asset, PlannedAsset::Failed { error } if error.code != SurfaceErrorCode::ProviderUnavailable))
    }
    pub(crate) fn dependency_cached(&self, id: &str) -> bool {
        let Some(&(asset, item)) = self.locations.get(id) else {
            return false;
        };
        match self.assets.get(asset) {
            Some(PlannedAsset::Ept { plan }) => plan
                .tiles
                .get(item)
                .and_then(|tile| crate::engine::lidar::cache::tile_path(&plan.base_url, &tile.key))
                .and_then(|path| std::fs::metadata(path).ok())
                .is_some_and(|meta| {
                    meta.len() > 0
                        && meta.len() <= crate::engine::lidar::cache::MAX_TILE_BYTES as u64
                }),
            Some(PlannedAsset::Copc {
                selected,
                identity,
                length,
                ..
            }) => selected
                .get(item)
                .is_some_and(|entry| io::range_cached(identity, *length, entry.offset, entry.size)),
            Some(PlannedAsset::Zip { plan }) => plan.members.get(item).is_some_and(|member| {
                io::range_cached(&plan.identity, plan.length, member.offset, member.size)
            }),
            Some(PlannedAsset::Las {
                identity, length, ..
            }) => io::range_cached(identity, *length, 0, *length),
            Some(PlannedAsset::CsvPair { objects, .. }) => {
                objects.get(item).is_some_and(|object| {
                    io::range_cached(&object.identity, object.length, 0, object.length)
                })
            }
            _ => false,
        }
    }
    fn check(&self, ctx: &ReadContext) -> SurfaceResult<()> {
        ctx.check()?;
        if self.generation != ctx.generation {
            return Err(SurfaceError::canceled());
        }
        Ok(())
    }
}

/// Reads bounded descriptors/hierarchy pages, never point chunks. Selections retain both
/// additive ancestors and intersecting leaves; entity identity binds every later range read.
pub(crate) fn plan_assets(
    assets: &[RemoteAsset],
    area: &geometry::RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<PointPlan> {
    ctx.check()?;
    geometry::validate_extraction(&area.frame, &area.rings, &area.crops, resolution)?;
    if assets.len() > MAX_NODES {
        return Err(memory::too_large(
            "point asset selection exceeds bounded allowance",
        ));
    }
    if assets.first().is_some_and(|first| {
        assets
            .iter()
            .any(|asset| asset.acquisition_id != first.acquisition_id)
    }) {
        return Err(malformed("point plan mixes acquisitions"));
    }
    let mut planned = Vec::new();
    let mut dependencies = Vec::new();
    let mut retained = 0u64;
    let mut unique = HashSet::new();
    let mut selection_fingerprints = Vec::new();
    let batch = crate::engine::lidar::net::current_transfer_batch();
    let mut unavailable = 0;
    if let Some(batch) = &batch {
        batch.set_work("source files planned", 0, 0, assets.len());
    }
    for (index, asset) in assets.iter().enumerate() {
        ctx.check()?;
        let outcome: SurfaceResult<PlannedAsset> = (|| match asset.kind {
            AssetKind::Ept => {
                let plan = ept_plan(&asset.surface, area, resolution, ctx)?;
                retained = memory::add(retained, plan.retained_bytes())?;
                for tile in &plan.tiles {
                    let id = ept_id(&plan, &tile.key);
                    if unique.insert(id.clone()) {
                        dependencies.push(PointDependency {
                            id,
                            compressed_bytes: None,
                        });
                    }
                }
                Ok(PlannedAsset::Ept { plan })
            }
            AssetKind::Copc | AssetKind::Las => {
                let mut reader = io::HttpRangeReader::open(&asset.surface, ctx)?;
                let length = reader.len();
                let identity = reader.identity();
                if asset.kind == AssetKind::Las {
                    let mut signature = [0u8; 4];
                    reader.read_exact(&mut signature).map_err(io_error)?;
                    if signature.starts_with(b"PK") {
                        drop(reader);
                        let plan = zip_selective::plan(asset, area, ctx)?;
                        for member in &plan.members {
                            let id = range_id(&plan.identity, member.offset, member.size);
                            if unique.insert(id.clone()) {
                                dependencies.push(PointDependency {
                                    id,
                                    compressed_bytes: Some(member.size),
                                });
                            }
                        }
                        return Ok(PlannedAsset::Zip { plan });
                    }
                    if length > MAX_TILE_BYTES as u64 {
                        return Err(memory::too_large(
                            "selected LAS/ZIP tile exceeds encoded-byte limit",
                        ));
                    }
                    let id = range_id(&identity, 0, length);
                    if unique.insert(id.clone()) {
                        dependencies.push(PointDependency {
                            id,
                            compressed_bytes: Some(length),
                        });
                    }
                    return Ok(PlannedAsset::Las {
                        asset: asset.clone(),
                        identity,
                        length,
                    });
                }
                let metadata = metadata(&mut reader, length, ctx)?;
                let info = metadata
                    .copc
                    .ok_or_else(|| malformed("COPC has no info VLR"))?;
                zip_layout(
                    metadata
                        .zip
                        .as_deref()
                        .ok_or_else(|| malformed("COPC has no LASzip metadata"))?,
                    &metadata.header,
                )?;
                let (transform, _) = metadata.projection(&asset.surface)?;
                let bounds = source_request_bounds(area, &transform, ctx)?;
                let depth = depth_for_resolution(&info, &transform, area, resolution)?;
                let selected = select(
                    &mut reader,
                    length,
                    &info,
                    bounds,
                    depth,
                    metadata.point_offset,
                    ctx,
                )?;
                retained = memory::add(
                    retained,
                    memory::add(
                        memory::add(metadata.retained, std::mem::size_of::<Metadata>() as u64)?,
                        memory::mul(selected.capacity(), std::mem::size_of::<Entry>())?,
                    )?,
                )?;
                for entry in &selected {
                    let id = range_id(&identity, entry.offset, entry.size);
                    if unique.insert(id.clone()) {
                        dependencies.push(PointDependency {
                            id,
                            compressed_bytes: Some(entry.size),
                        });
                    }
                }
                Ok(PlannedAsset::Copc {
                    asset: asset.clone(),
                    metadata: Box::new(metadata),
                    selected,
                    identity,
                    length,
                })
            }
            AssetKind::CsvPair => {
                csv_pair::validate(asset)?;
                let open = |spec: &AssetSpec| -> SurfaceResult<FrozenObject> {
                    let reader = io::HttpRangeReader::open(spec, ctx)?;
                    if reader.len() > MAX_TILE_BYTES as u64 {
                        return Err(memory::too_large("XYZ ZIP exceeds bounded asset size"));
                    }
                    Ok(FrozenObject {
                        identity: reader.identity(),
                        length: reader.len(),
                    })
                };
                let objects = [
                    open(&asset.surface)?,
                    open(
                        asset
                            .ground
                            .as_ref()
                            .ok_or_else(|| malformed("XYZ CSV ground product is missing"))?,
                    )?,
                ];
                for object in &objects {
                    let id = range_id(&object.identity, 0, object.length);
                    if unique.insert(id.clone()) {
                        dependencies.push(PointDependency {
                            id,
                            compressed_bytes: Some(object.length),
                        });
                    }
                }
                Ok(PlannedAsset::CsvPair {
                    asset: asset.clone(),
                    objects,
                })
            }
            _ => Err(malformed("point plan contains a non-point asset")),
        })();
        let next = match outcome {
            Ok(next) => next,
            Err(error) if fatal(&error) => return Err(error),
            Err(error) => {
                unavailable += 1;
                PlannedAsset::Failed { error }
            }
        };
        selection_fingerprints.push(match &next {
            PlannedAsset::Ept { plan, .. } => plan.detail.dependency_digest,
            PlannedAsset::Copc {
                identity,
                length,
                selected,
                ..
            } => crate::engine::coverage_cache::stable_digest(&(
                identity,
                length,
                selected
                    .iter()
                    .map(|entry| {
                        (
                            entry.key.depth,
                            entry.key.x,
                            entry.key.y,
                            entry.key.z,
                            entry.offset,
                            entry.size,
                            entry.count,
                        )
                    })
                    .collect::<Vec<_>>(),
            )),
            PlannedAsset::Las {
                identity, length, ..
            } => crate::engine::coverage_cache::stable_digest(&(identity, length)),
            PlannedAsset::Zip { plan } => plan.integrity_digest(),
            PlannedAsset::CsvPair { objects, .. } => crate::engine::coverage_cache::stable_digest(
                &objects
                    .iter()
                    .map(|object| (&object.identity, object.length))
                    .collect::<Vec<_>>(),
            ),
            PlannedAsset::Failed { error } => crate::engine::coverage_cache::stable_digest(error),
        });
        planned.push(next);
        if dependencies.len() > MAX_NODES {
            return Err(memory::too_large(
                "point plan exceeds selected payload budget",
            ));
        }
        memory::admit_bytes(retained)?;
        if let Some(batch) = &batch {
            batch.set_work(
                "source files planned",
                index + 1 - unavailable,
                unavailable,
                assets.len(),
            );
        }
    }
    retained = memory::add(
        retained,
        memory::mul(planned.capacity(), std::mem::size_of::<PlannedAsset>())?,
    )?;
    for asset in &planned {
        retained = memory::add(
            retained,
            match asset {
                PlannedAsset::Copc {
                    asset, identity, ..
                }
                | PlannedAsset::Las {
                    asset, identity, ..
                } => asset_bytes(asset) + identity.capacity() as u64,
                PlannedAsset::Zip { plan } => plan.retained_bytes(),
                PlannedAsset::Failed { error } => error.detail.capacity() as u64,
                PlannedAsset::CsvPair { asset, objects } => {
                    asset_bytes(asset)
                        + objects
                            .iter()
                            .map(|object| object.identity.capacity() as u64)
                            .sum::<u64>()
                }
                PlannedAsset::Ept { .. } => 0,
            },
        )?;
    }
    retained = memory::add(
        retained,
        memory::mul(
            dependencies.capacity(),
            std::mem::size_of::<PointDependency>(),
        )?,
    )?;
    retained = memory::add(
        retained,
        dependencies
            .iter()
            .map(|dependency| dependency.id.capacity() as u64 + 64)
            .sum(),
    )?;
    memory::admit_bytes(retained)?;
    let mut locations = HashMap::new();
    locations
        .try_reserve(dependencies.len())
        .map_err(|error| memory::too_large(error.to_string()))?;
    for (index, asset) in planned.iter().enumerate() {
        match asset {
            PlannedAsset::Ept { plan } => {
                for (item, tile) in plan.tiles.iter().enumerate() {
                    locations
                        .entry(ept_id(plan, &tile.key))
                        .or_insert((index, item));
                }
            }
            PlannedAsset::Copc {
                selected, identity, ..
            } => {
                for (item, entry) in selected.iter().enumerate() {
                    locations
                        .entry(range_id(identity, entry.offset, entry.size))
                        .or_insert((index, item));
                }
            }
            PlannedAsset::Las {
                identity, length, ..
            } => {
                locations
                    .entry(range_id(identity, 0, *length))
                    .or_insert((index, 0));
            }
            PlannedAsset::Zip { plan } => {
                for (item, member) in plan.members.iter().enumerate() {
                    locations
                        .entry(range_id(&plan.identity, member.offset, member.size))
                        .or_insert((index, item));
                }
            }
            PlannedAsset::CsvPair { objects, .. } => {
                for (item, object) in objects.iter().enumerate() {
                    locations
                        .entry(range_id(&object.identity, 0, object.length))
                        .or_insert((index, item));
                }
            }
            _ => {}
        }
    }
    retained = memory::add(retained, memory::mul(locations.capacity(), 128)?)?;
    retained = memory::add(
        retained,
        locations.keys().map(|key| key.capacity() as u64).sum(),
    )?;
    memory::admit_bytes(retained)?;
    let area_digest = area_digest(area, resolution);
    let mut semantic_assets = assets.to_vec();
    for asset in &mut semantic_assets {
        asset.surface.mirrors = None;
        asset.surface.token_url = None;
        if let Some(ground) = &mut asset.ground {
            ground.mirrors = None;
            ground.token_url = None;
        }
    }
    let integrity = crate::engine::coverage_cache::stable_digest(&(
        area_digest,
        semantic_assets,
        &dependencies,
        selection_fingerprints,
    ));
    Ok(PointPlan {
        assets: planned,
        dependencies,
        locations,
        area_digest,
        integrity,
        retained,
        generation: ctx.generation,
    })
}
fn asset_bytes(asset: &RemoteAsset) -> u64 {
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
    (asset.id.capacity()
        + asset.acquisition_id.capacity()
        + spec_bytes(&asset.surface)
        + asset.ground.as_ref().map_or(0, spec_bytes)) as u64
}
fn reopen(
    asset: &RemoteAsset,
    identity: &str,
    length: u64,
    ctx: &ReadContext,
) -> SurfaceResult<io::HttpRangeReader> {
    reopen_spec(&asset.surface, identity, length, ctx)
}
fn reopen_spec(
    spec: &AssetSpec,
    identity: &str,
    length: u64,
    ctx: &ReadContext,
) -> SurfaceResult<io::HttpRangeReader> {
    let reader = io::HttpRangeReader::open(spec, ctx)?;
    if reader.identity() != identity || reader.len() != length {
        return Err(malformed(
            "point source entity changed since selection; replan this acquisition",
        ));
    }
    Ok(reader)
}
fn read_whole(reader: &mut io::HttpRangeReader, ctx: &ReadContext) -> SurfaceResult<Vec<u8>> {
    let size = usize::try_from(reader.len())
        .map_err(|_| memory::too_large("point tile length overflow"))?;
    if size > MAX_TILE_BYTES {
        return Err(memory::too_large(
            "point tile exceeds encoded-byte allowance",
        ));
    }
    memory::admit_bytes(size as u64 + memory::native_decode_bytes())?;
    let mut bytes = try_filled_vec(size, 0u8)?;
    reader.seek(SeekFrom::Start(0)).map_err(io_error)?;
    for chunk in bytes.chunks_mut(BLOCK_BYTES as usize) {
        ctx.check()?;
        reader.read_exact(chunk).map_err(io_error)?;
    }
    Ok(bytes)
}
pub(crate) fn build_planned(
    plan: &PointPlan,
    area: &geometry::RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<SurfaceBuild> {
    plan.check(ctx)?;
    if plan.area_digest != area_digest(area, resolution) {
        return Err(malformed(
            "frozen point selection does not match requested geometry or resolution",
        ));
    }
    runtime::with_build_reservation(&ctx.cancel, || {
        let build = runtime::install(&ctx.cancel, || {
            let working = memory::WorkingSet::for_crops(&area.crops, resolution)?.admit()?;
            memory::admit_bytes(memory::add(
                memory::add(working.peak, plan.retained)?,
                REMOTE_IO_BYTES,
            )?)?;
            let mut pairs = surface_pairs_for_crops(&area.crops, resolution)?;
            let mut report = SurfaceBuildReport::default();
            if area.crops.is_empty() {
                return Ok(SurfaceBuild { pairs, report });
            }
            for (index, asset) in plan.assets.iter().enumerate() {
                plan.check(ctx)?;
                let available = memory::available()
                    .saturating_sub(working.persistent + plan.retained + REMOTE_IO_BYTES);
                let result = match asset {
                    PlannedAsset::Ept { plan: ept, .. } => memory::with_available(
                        memory::available().saturating_sub(plan.retained),
                        || {
                            ingest_surfaces_from_plan(ept, &ctx.cancel, ctx.generation, &mut pairs)
                                .and_then(|other| merge_report(&mut report, other))
                        },
                    ),
                    PlannedAsset::Failed { error } => Err(error.clone()),
                    PlannedAsset::Copc {
                        asset,
                        metadata,
                        selected,
                        identity,
                        length,
                    } => memory::with_available(available, || {
                        let mut reader = reopen(asset, identity, *length, ctx)?;
                        ingest_copc_selection(
                            &mut reader,
                            metadata,
                            selected,
                            &asset.surface,
                            area,
                            ctx,
                            &mut pairs,
                            &mut report,
                        )
                    }),
                    PlannedAsset::Las {
                        asset,
                        identity,
                        length,
                    } => memory::with_available(available, || {
                        let mut reader = reopen(asset, identity, *length, ctx)?;
                        let bytes = read_whole(&mut reader, ctx)?;
                        memory::with_available(
                            memory::available().saturating_sub(bytes.capacity() as u64),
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
                    }),
                    PlannedAsset::Zip { plan: zip } => memory::with_available(available, || {
                        zip_selective::ingest(zip, area, ctx, &mut pairs, &mut report)
                    }),
                    PlannedAsset::CsvPair { asset, objects } => {
                        csv_pair::prepare(&mut pairs, ctx)?;
                        let ground = asset
                            .ground
                            .as_ref()
                            .ok_or_else(|| malformed("frozen XYZ ground archive is missing"))?;
                        for (item, (object, spec)) in
                            objects.iter().zip([&asset.surface, ground]).enumerate()
                        {
                            let result = memory::with_available(available, || {
                                let mut reader =
                                    reopen_spec(spec, &object.identity, object.length, ctx)?;
                                let bytes = read_whole(&mut reader, ctx)?;
                                drop(reader);
                                memory::with_available(
                                    memory::available().saturating_sub(bytes.capacity() as u64),
                                    || {
                                        csv_pair::build_object(
                                            bytes,
                                            spec,
                                            item == 1,
                                            area,
                                            ctx,
                                            &mut pairs,
                                            &mut report,
                                        )
                                    },
                                )
                            });
                            if let Err(error) = result {
                                if fatal(&error) {
                                    return Err(error);
                                }
                                record_failure(
                                    &mut report,
                                    format!("0-{index}-{item}-0"),
                                    union_of(&area.crops),
                                    FailureStage::Decode,
                                    error,
                                    &mut pairs,
                                    ctx,
                                )?;
                            }
                        }
                        Ok(())
                    }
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
            plan.check(ctx)?;
            Ok(SurfaceBuild { pairs, report })
        })?;
        runtime::finish_build(build, &ctx.cancel)
    })
}

/// Warm canonical 1 MiB cache blocks that cover a selected frozen range. Decode can reuse
/// these blocks for its smaller reads; no uncompressed point buffer is created here.
fn warm_range(
    reader: &mut io::HttpRangeReader,
    offset: u64,
    size: u64,
    ctx: &ReadContext,
) -> SurfaceResult<()> {
    ctx.check()?;
    memory::admit_bytes(REMOTE_IO_BYTES + BLOCK_BYTES)?;
    endpoint(offset, size, reader.len())?;
    reader.retain_point_blocks(offset, size)?;
    if !io::range_cached(&reader.identity(), reader.len(), offset, size) {
        return Err(SurfaceError::new(
            super::super::super::SurfaceErrorCode::CacheSerializationFailed,
            "Point payload was downloaded but could not be retained in the point-cloud cache; check available space and its cache budget",
        ));
    }
    Ok(())
}
#[cfg(test)]
pub(crate) fn prefetch(
    plan: &PointPlan,
    ctx: &ReadContext,
    on_ready: impl FnMut(&str),
) -> SurfaceResult<usize> {
    let wanted = plan
        .dependencies
        .iter()
        .map(|dependency| dependency.id.clone())
        .collect();
    prefetch_selected(plan, &wanted, ctx, on_ready)
}
#[cfg(test)]
pub(crate) fn prefetch_selected(
    plan: &PointPlan,
    wanted: &HashSet<String>,
    ctx: &ReadContext,
    mut on_ready: impl FnMut(&str),
) -> SurfaceResult<usize> {
    prefetch_selected_progress(plan, wanted, ctx, |id, error| {
        if error.is_none() {
            on_ready(id);
        }
    })
}
pub(crate) fn prefetch_selected_progress(
    plan: &PointPlan,
    wanted: &HashSet<String>,
    ctx: &ReadContext,
    mut on_event: impl FnMut(&str, Option<SurfaceError>),
) -> SurfaceResult<usize> {
    plan.check(ctx)?;
    let mut ready = 0;
    let mut report = |id: &str, error: Option<SurfaceError>| {
        if error.is_none() {
            ready += 1;
        }
        on_event(id, error);
    };
    for (index, asset) in plan.assets.iter().enumerate() {
        if let PlannedAsset::Ept { plan: ept } = asset {
            let keys: Vec<_> = ept
                .tiles
                .iter()
                .enumerate()
                .filter(|(item, tile)| {
                    let id = ept_id(ept, &tile.key);
                    wanted.contains(&id) && plan.locations.get(&id) == Some(&(index, *item))
                })
                .map(|(_, tile)| tile.key.clone())
                .collect();
            warm_planned_tiles_progress(ept, &keys, &ctx.cancel, Some(ctx.generation), |event| {
                match event {
                    super::super::TileFetchProgress::Ready(key) => report(&ept_id(ept, &key), None),
                    super::super::TileFetchProgress::Unavailable(error) => report("", Some(error)),
                    super::super::TileFetchProgress::Idle => {}
                }
            })?;
        }
    }
    let jobs: Vec<_> = plan
        .assets
        .iter()
        .enumerate()
        .filter(|(_, asset)| {
            !matches!(
                asset,
                PlannedAsset::Ept { .. } | PlannedAsset::Failed { .. }
            )
        })
        .collect();
    crate::engine::lidar::remote::queue::drain(
        jobs.len(),
        REMOTE_IO_BYTES + BLOCK_BYTES,
        |job, abort, emit| {
            let (index, asset) = jobs[job];
            // Reuse one validated reader and its retained block for all
            // requested ranges of an object. Other files drain independently.
            let mut fetch =
                |spec: &AssetSpec,
                 identity: &str,
                 length: u64,
                 ranges: &mut dyn Iterator<Item = (usize, u64, u64)>| {
                    let mut reader = None;
                    for (item, offset, size) in ranges {
                        if abort.load(Ordering::Acquire) {
                            break;
                        }
                        ctx.check()?;
                        let id = range_id(identity, offset, size);
                        if !wanted.contains(&id) || plan.locations.get(&id) != Some(&(index, item))
                        {
                            continue;
                        }
                        let result = match reader
                            .get_or_insert_with(|| reopen_spec(spec, identity, length, ctx))
                        {
                            Ok(reader) if !io::range_cached(identity, length, offset, size) => {
                                warm_range(reader, offset, size, ctx)
                            }
                            Ok(_) => Ok(()),
                            Err(error) => Err(error.clone()),
                        };
                        match result {
                            Err(error) if fatal(&error) => return Err(error),
                            result => emit((id, result.err())),
                        }
                    }
                    Ok(())
                };
            match asset {
                PlannedAsset::Copc {
                    asset,
                    selected,
                    identity,
                    length,
                    ..
                } => fetch(
                    &asset.surface,
                    identity,
                    *length,
                    &mut selected
                        .iter()
                        .enumerate()
                        .map(|(item, entry)| (item, entry.offset, entry.size)),
                ),
                PlannedAsset::Las {
                    asset,
                    identity,
                    length,
                } => fetch(
                    &asset.surface,
                    identity,
                    *length,
                    &mut std::iter::once((0, 0, *length)),
                ),
                PlannedAsset::Zip { plan } => fetch(
                    &plan.asset.surface,
                    &plan.identity,
                    plan.length,
                    &mut plan
                        .members
                        .iter()
                        .enumerate()
                        .map(|(item, member)| (item, member.offset, member.size)),
                ),
                PlannedAsset::CsvPair { asset, objects } => {
                    let ground = asset
                        .ground
                        .as_ref()
                        .ok_or_else(|| malformed("frozen XYZ ground archive is missing"))?;
                    for (item, (object, spec)) in
                        objects.iter().zip([&asset.surface, ground]).enumerate()
                    {
                        fetch(
                            spec,
                            &object.identity,
                            object.length,
                            &mut std::iter::once((item, 0, object.length)),
                        )?;
                    }
                    Ok(())
                }
                PlannedAsset::Ept { .. } | PlannedAsset::Failed { .. } => Ok(()),
            }
        },
        |(id, error)| report(&id, error),
    )?;
    plan.check(ctx)?;
    Ok(ready)
}
