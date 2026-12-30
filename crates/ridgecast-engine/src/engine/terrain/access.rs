//! Worker-only geographic terrain requests and pinned views.

use super::*;
use std::collections::{HashMap, VecDeque};

const DEFAULT_PREPARED_BYTES: usize = 64 * 1024 * 1024;
const MAX_SOURCE_REQUESTS: usize = 8192;
const MAX_BATCH_DEPTH: u8 = 40;

/// Availability is explicit even when the configured constant supplies a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerrainSampleStatus {
    Ready,
    Fallback,
    NoData,
}

#[derive(Debug, Clone)]
pub struct TerrainSample {
    pub elevation_m: Option<f64>,
    pub source: ElevationSource,
    pub status: TerrainSampleStatus,
}

#[derive(Debug, Clone)]
pub struct TerrainProfilePoint {
    pub point: GeoPoint,
    pub distance_m: f64,
    pub sample: TerrainSample,
}

#[derive(Clone)]
enum SourceData {
    Tile(Arc<TerrainTile>),
    Local(Arc<crate::engine::local_raster::LocalRaster>),
    Legacy(Arc<Vec<i16>>),
}

#[derive(Clone)]
struct SourceRaster {
    bounds: RasterBounds,
    domain: RasterBounds,
    source: ElevationSource,
    offset_m: f64,
    data: SourceData,
}

enum OpenedData {
    Tiled(Arc<TerrainTile>),
    Tile(std::sync::Weak<TerrainTile>),
    Legacy(std::sync::Weak<Vec<i16>>),
}

struct OpenedRaster {
    bounds: RasterBounds,
    domain: RasterBounds,
    source: ElevationSource,
    offset_m: f64,
    data: OpenedData,
    stamp: Option<fetcher::FileStamp>,
}

impl OpenedRaster {
    fn new(raster: &SourceRaster, stamp: Option<fetcher::FileStamp>) -> Self {
        let data = match &raster.data {
            SourceData::Tile(tile) if matches!(tile.storage, TerrainStorage::Tiled(_)) => {
                OpenedData::Tiled(tile.clone())
            }
            SourceData::Tile(tile) => OpenedData::Tile(Arc::downgrade(tile)),
            SourceData::Legacy(data) => OpenedData::Legacy(Arc::downgrade(data)),
            SourceData::Local(_) => unreachable!("local rasters use the captured local store"),
        };
        Self {
            bounds: raster.bounds,
            domain: raster.domain,
            source: raster.source,
            offset_m: raster.offset_m,
            data,
            stamp,
        }
    }
    fn restore(&self) -> Option<SourceRaster> {
        let data = match &self.data {
            OpenedData::Tiled(tile) => SourceData::Tile(tile.clone()),
            OpenedData::Tile(tile) => SourceData::Tile(tile.upgrade()?),
            OpenedData::Legacy(data) => SourceData::Legacy(data.upgrade()?),
        };
        Some(SourceRaster {
            bounds: self.bounds,
            domain: self.domain,
            source: self.source,
            offset_m: self.offset_m,
            data,
        })
    }
}

struct PreparedSource {
    raster: SourceRaster,
    blocks: Option<geotiff::PreparedBlocks>,
    complete: bool,
}

/// A geographic view retaining its captured rasters and all required block leases.
/// Sampling never acquires another source or reads outside the prepared footprint.
pub struct PreparedTerrain {
    footprint: Arc<TerrainFootprint>,
    clips: Vec<RasterBounds>,
    sources: Vec<PreparedSource>,
    fallback_m: f64,
    pinned_bytes: usize,
    _lease_token: Arc<()>,
}

impl PreparedTerrain {
    /// Unique payload bytes retained by this view, including dense fallback rasters.
    pub fn pinned_bytes(&self) -> usize {
        self.pinned_bytes
    }

    pub fn footprint(&self) -> &TerrainFootprint {
        &self.footprint
    }

    pub fn sample(&self, point: GeoPoint) -> Result<TerrainSample, TerrainReadError> {
        let point = GeoPoint {
            lat: point.lat,
            lon: if point.lon == 180.0 {
                -180.0
            } else {
                point.lon
            },
        };
        let alias = GeoPoint {
            lat: point.lat,
            lon: if point.lon == -180.0 {
                180.0
            } else {
                point.lon
            },
        };
        if !self.footprint.contains_point(point)
            || !self
                .clips
                .iter()
                .any(|b| b.contains(point.lat, point.lon) || b.contains(alias.lat, alias.lon))
        {
            return Err(TerrainReadError::InvalidRequest(
                "point is outside the prepared terrain view".into(),
            ));
        }
        for prepared in &self.sources {
            let raster = &prepared.raster;
            let Some(point) = [point, alias].into_iter().find(|p| {
                raster.bounds.contains(p.lat, p.lon)
                    && (raster.source == ElevationSource::LocalDem
                        || domain_contains(raster.domain, *p))
            }) else {
                continue;
            };
            let value = match &raster.data {
                SourceData::Tile(tile) => match &prepared.blocks {
                    Some(blocks) => {
                        tile.sample_with_prepared_blocks(point.lat, point.lon, blocks)?
                    }
                    None => tile.sample_result(point.lat, point.lon)?,
                },
                SourceData::Local(local) => local
                    .elevation(point.lat, point.lon)
                    .map(|z| z - local.source.vertical_offset_m),
                SourceData::Legacy(data) => Some(
                    legacy_hgt::LegacyHgtProvider::interpolate_legacy_hgt_elevation(
                        data, point.lat, point.lon,
                    ),
                ),
            };
            if let Some(z) = value.filter(|z| z.is_finite()) {
                return Ok(TerrainSample {
                    elevation_m: Some(z + raster.offset_m),
                    source: raster.source,
                    status: TerrainSampleStatus::Ready,
                });
            }
        }
        Ok(TerrainSample {
            elevation_m: self.fallback_m.is_finite().then_some(self.fallback_m),
            source: ElevationSource::Fallback,
            status: if self.fallback_m.is_finite() {
                TerrainSampleStatus::Fallback
            } else {
                TerrainSampleStatus::NoData
            },
        })
    }
}

/// A captured request that produces geographically scoped, bounded pinned views.
/// Drop a returned view before asking for the next batch to bound active pins.
pub struct TerrainBatchRequest {
    manager: TerrainManager,
    footprint: Arc<TerrainFootprint>,
    max_bytes: usize,
    pending: VecDeque<(RasterBounds, u8)>,
    opened: HashMap<(ElevationSource, i32, i32), Option<OpenedRaster>>,
    outstanding: std::sync::Weak<()>,
}

fn worker_active(active: &impl Fn() -> bool) -> Result<(), TerrainReadError> {
    if is_main_thread() {
        return Err(TerrainReadError::UnsupportedThread);
    }
    if !active() || !crate::engine::download_tracker::current_task_active() {
        return Err(TerrainReadError::Canceled);
    }
    Ok(())
}

impl TerrainManager {
    /// Prepare intersecting blocks plus bilinear support. Large requests can use
    /// `terrain_batches` instead of exceeding this method's 64 MiB pin allowance.
    pub fn prepare_circle(
        &self,
        center: GeoPoint,
        radius_m: f64,
        active: &impl Fn() -> bool,
    ) -> Result<PreparedTerrain, TerrainReadError> {
        self.prepare_terrain(
            TerrainFootprint::Circle { center, radius_m },
            DEFAULT_PREPARED_BYTES,
            active,
        )
    }

    /// Prepare intersecting blocks plus bilinear support across a rectangular bounding box.
    pub fn prepare_bounds(
        &self,
        bounds: RasterBounds,
        active: &impl Fn() -> bool,
    ) -> Result<PreparedTerrain, TerrainReadError> {
        self.prepare_terrain(
            TerrainFootprint::Bounds(bounds),
            DEFAULT_PREPARED_BYTES,
            active,
        )
    }

    /// Prepare a physical band around a polyline; width is measured on each side.
    pub fn prepare_corridor(
        &self,
        path: &[GeoPoint],
        half_width_m: f64,
        active: &impl Fn() -> bool,
    ) -> Result<PreparedTerrain, TerrainReadError> {
        self.prepare_terrain(
            TerrainFootprint::Corridor {
                path: path.to_vec(),
                half_width_m,
            },
            DEFAULT_PREPARED_BYTES,
            active,
        )
    }

    pub fn prepare_terrain(
        &self,
        footprint: TerrainFootprint,
        max_bytes: usize,
        active: &impl Fn() -> bool,
    ) -> Result<PreparedTerrain, TerrainReadError> {
        let mut request = self.terrain_batches(footprint, max_bytes, active)?;
        let clips = acquisition_bounds(&request.footprint);
        request.prepare_clips(clips, active)
    }

    pub fn terrain_batches(
        &self,
        footprint: TerrainFootprint,
        max_bytes: usize,
        active: &impl Fn() -> bool,
    ) -> Result<TerrainBatchRequest, TerrainReadError> {
        worker_active(active)?;
        footprint.validate()?;
        // New requests validate disk generations before borrowing decoded
        // allocations; an existing prepared view keeps its immutable generation.
        TerrainBatchRequest::from_captured(self.fork_for_link_cache(), footprint, max_bytes, active)
    }

    /// Return an entire sampled profile. Width is unnecessary: the requested
    /// positions determine their exact interpolation-support blocks.
    pub fn sample_profile(
        &self,
        path: &[GeoPoint],
        sampling: ProfileSampling,
        active: &impl Fn() -> bool,
    ) -> Result<Vec<TerrainProfilePoint>, TerrainReadError> {
        self.profile_session(active)?
            .sample_profile(path, sampling, active)
    }

    /// Capture a worker session for several profiles in one calculation. Opened
    /// sources retain their file generation until the session is dropped. Start
    /// a fresh session for each calculation and retain the usual before/after
    /// source fingerprint checks when publishing persistent results.
    pub fn profile_session(
        &self,
        active: &impl Fn() -> bool,
    ) -> Result<TerrainBatchRequest, TerrainReadError> {
        worker_active(active)?;
        Ok(TerrainBatchRequest {
            manager: self.fork_for_link_cache(),
            footprint: Arc::new(TerrainFootprint::Samples(Vec::new())),
            max_bytes: DEFAULT_PREPARED_BYTES,
            pending: VecDeque::new(),
            opened: HashMap::new(),
            outstanding: std::sync::Weak::new(),
        })
    }
}

impl TerrainBatchRequest {
    /// Sample a single point using this session's captured sources. A batch view
    /// must be dropped first, as with `next_batch`.
    pub fn sample_point(
        &mut self,
        point: GeoPoint,
        active: &impl Fn() -> bool,
    ) -> Result<TerrainSample, TerrainReadError> {
        worker_active(active)?;
        if self.outstanding.upgrade().is_some() {
            return Err(TerrainReadError::Pending);
        }
        let footprint = TerrainFootprint::Samples(vec![point]);
        footprint.validate()?;
        let clips = acquisition_bounds(&footprint);
        self.footprint = Arc::new(footprint);
        self.pending = clips.iter().map(|&b| (b, 0)).collect();
        let mut sampled = None;
        let whole = self.prepare_clips(clips, active);
        if let Ok(view) = whole {
            sampled = Some(view.sample(point)?);
        } else {
            if let Err(e) = whole
                && !matches!(e, TerrainReadError::LimitExceeded(_))
            {
                self.pending.clear();
                return Err(e);
            }
            while let Some(view) = self.next_batch(active)? {
                if sampled.is_none()
                    && view.clips.iter().any(|b| {
                        b.contains(point.lat, point.lon)
                            || (point.lon.abs() == 180.0 && b.contains(point.lat, -point.lon))
                    })
                {
                    sampled = Some(view.sample(point)?);
                }
            }
        }
        self.pending.clear();
        sampled.ok_or_else(|| TerrainReadError::Io("point position was not prepared".into()))
    }

    /// Sample another path using this session's captured sources. A batch view
    /// must be dropped first, as with `next_batch`.
    pub fn sample_profile(
        &mut self,
        path: &[GeoPoint],
        sampling: ProfileSampling,
        active: &impl Fn() -> bool,
    ) -> Result<Vec<TerrainProfilePoint>, TerrainReadError> {
        worker_active(active)?;
        if self.outstanding.upgrade().is_some() {
            return Err(TerrainReadError::Pending);
        }
        let samples = requests::sample_path_with_cancel(path, sampling, active)?;
        let mut output = Vec::with_capacity(samples.len());
        // Small groups avoid retaining a long path's complete terrain working set.
        for group in samples.chunks(256) {
            worker_active(active)?;
            let footprint = TerrainFootprint::Samples(group.iter().map(|(p, _)| *p).collect());
            self.footprint = Arc::new(footprint);
            self.pending = acquisition_bounds(&self.footprint)
                .into_iter()
                .map(|b| (b, 0))
                .collect();
            let mut pending: Vec<_> = group.iter().map(|_| None).collect();
            let whole = self.prepare_clips(acquisition_bounds(&self.footprint), active);
            if let Ok(view) = whole {
                for (i, (point, _)) in group.iter().enumerate() {
                    pending[i] = Some(view.sample(*point)?);
                }
            } else {
                if let Err(e) = whole
                    && !matches!(e, TerrainReadError::LimitExceeded(_))
                {
                    return Err(e);
                }
                while let Some(view) = self.next_batch(active)? {
                    for (i, (point, _)) in group.iter().enumerate() {
                        if pending[i].is_none()
                            && view.clips.iter().any(|b| {
                                b.contains(point.lat, point.lon)
                                    || (point.lon.abs() == 180.0
                                        && b.contains(point.lat, -point.lon))
                            })
                        {
                            pending[i] = Some(view.sample(*point)?);
                        }
                    }
                }
            }
            for ((point, distance_m), sample) in group.iter().zip(pending) {
                output.push(TerrainProfilePoint {
                    point: *point,
                    distance_m: *distance_m,
                    sample: sample.ok_or_else(|| {
                        TerrainReadError::Io("profile position was not prepared".into())
                    })?,
                });
            }
        }
        self.pending.clear();
        Ok(output)
    }
}

impl TerrainBatchRequest {
    fn from_captured(
        manager: TerrainManager,
        footprint: TerrainFootprint,
        max_bytes: usize,
        active: &impl Fn() -> bool,
    ) -> Result<Self, TerrainReadError> {
        worker_active(active)?;
        footprint.validate()?;
        if max_bytes == 0 {
            return Err(TerrainReadError::InvalidRequest(
                "terrain pin allowance must be positive".into(),
            ));
        }
        let pending = acquisition_bounds(&footprint)
            .into_iter()
            .map(|b| (b, 0))
            .collect();
        Ok(Self {
            manager,
            footprint: Arc::new(footprint),
            max_bytes,
            pending,
            opened: HashMap::new(),
            outstanding: std::sync::Weak::new(),
        })
    }

    pub fn next_batch(
        &mut self,
        active: &impl Fn() -> bool,
    ) -> Result<Option<PreparedTerrain>, TerrainReadError> {
        worker_active(active)?;
        if self.pending.is_empty() {
            return Ok(None);
        }
        if self.outstanding.upgrade().is_some() {
            return Err(TerrainReadError::Pending);
        }
        while let Some((bounds, depth)) = self.pending.pop_front() {
            match self.prepare_clips(vec![bounds], active) {
                Ok(view) => {
                    self.outstanding = Arc::downgrade(&view._lease_token);
                    return Ok(Some(view));
                }
                Err(TerrainReadError::LimitExceeded(_)) if depth < MAX_BATCH_DEPTH => {
                    let (a, b) = split_bounds(bounds)?;
                    self.pending.push_front((b, depth + 1));
                    self.pending.push_front((a, depth + 1));
                }
                Err(e) => {
                    self.pending.push_front((bounds, depth));
                    return Err(e);
                }
            }
        }
        Ok(None)
    }

    fn prepare_clips(
        &mut self,
        clips: Vec<RasterBounds>,
        active: &impl Fn() -> bool,
    ) -> Result<PreparedTerrain, TerrainReadError> {
        worker_active(active)?;
        let clips = normalize_clips(clips);
        let config = self.manager.config_snapshot();
        let mut view = PreparedTerrain {
            footprint: self.footprint.clone(),
            clips: clips.clone(),
            sources: Vec::new(),
            fallback_m: config.fallback_elevation_m,
            pinned_bytes: 0,
            _lease_token: Arc::new(()),
        };
        if config.local_dem_first {
            self.prepare_local(&mut view, &config, active)?;
        }
        for source in [
            ElevationSource::Us3dep,
            ElevationSource::Us3depS3,
            ElevationSource::Gedtm30,
            ElevationSource::Glo30,
            ElevationSource::LegacyHgt,
        ] {
            worker_active(active)?;
            if !coverage_source_enabled(source, &config) {
                continue;
            }
            let degree = if source == ElevationSource::Us3dep {
                us3dep::Us3depProvider::effective_tile_degrees(config.three_dep_target_resolution_m)
            } else {
                1.0
            };
            let mut keys = std::collections::BTreeSet::new();
            for clip in &clips {
                worker_active(active)?;
                let x0 = (clip.west / degree).floor() as i32;
                let x1 = (clip.east / degree).floor() as i32;
                let last_latitude_key = (90.0 / degree).ceil() as i32 - 1;
                let y0 = ((clip.south / degree).floor() as i32).min(last_latitude_key);
                let y1 = ((clip.north / degree).floor() as i32).min(last_latitude_key);
                let count = (i64::from(x1) - i64::from(x0) + 1)
                    .saturating_mul(i64::from(y1) - i64::from(y0) + 1);
                if count > MAX_SOURCE_REQUESTS as i64 {
                    return Err(TerrainReadError::LimitExceeded(
                        "terrain request has too many source files; use smaller batches".into(),
                    ));
                }
                for x in x0..=x1 {
                    worker_active(active)?;
                    for y in y0..=y1 {
                        if x as f64 * degree >= 180.0 || y as f64 * degree >= 90.0 {
                            continue;
                        }
                        keys.insert((x, y));
                        if keys.len() > MAX_SOURCE_REQUESTS {
                            return Err(TerrainReadError::LimitExceeded(
                                "terrain request has too many source files".into(),
                            ));
                        }
                    }
                }
            }
            for key in keys {
                worker_active(active)?;
                let nominal = if source == ElevationSource::Us3dep {
                    self.manager
                        .inner
                        .us3dep
                        .three_dep_bounds_for_key(key, &config)
                } else {
                    coverage_unit_bounds(key)
                };
                if matches!(source, ElevationSource::Us3dep | ElevationSource::Us3depS3)
                    && !coverage_3dep_regions()
                        .iter()
                        .any(|&b| coverage_bounds_intersection(nominal, b).is_some())
                {
                    continue;
                }
                let relevant: Vec<_> = clips
                    .iter()
                    .filter_map(|&b| intersection_inclusive(nominal, b))
                    .collect();
                if relevant.is_empty()
                    || relevant.iter().all(|b| {
                        view.sources
                            .iter()
                            .any(|s| s.complete && source_covers(&s.raster, *b))
                    })
                {
                    continue;
                }
                let cache_key = (source, key.0, key.1);
                let path = self.source_path(source, key, &config);
                let raster = if let Some(record) = self.opened.get(&cache_key) {
                    match record {
                        None => None,
                        Some(record) => {
                            if let Some(raster) = record.restore() {
                                Some(raster)
                            } else {
                                if record.stamp != fetcher::FileStamp::of(&path) {
                                    return Err(TerrainReadError::Io(
                                        "terrain source changed between prepared batches".into(),
                                    ));
                                }
                                self.open_source(source, key, &config)?
                            }
                        }
                    }
                } else {
                    let raster = self.open_source(source, key, &config)?;
                    if self.opened.len() >= MAX_SOURCE_REQUESTS {
                        return Err(TerrainReadError::LimitExceeded(
                            "terrain request exceeds its source metadata allowance".into(),
                        ));
                    }
                    self.opened.insert(
                        cache_key,
                        raster
                            .as_ref()
                            .map(|r| OpenedRaster::new(r, fetcher::FileStamp::of(&path))),
                    );
                    raster
                };
                if let Some(raster) = raster {
                    self.prepare_source(raster, &mut view, active)?;
                }
            }
        }
        if !config.local_dem_first {
            self.prepare_local(&mut view, &config, active)?;
        }
        worker_active(active)?;
        Ok(view)
    }

    fn prepare_local(
        &self,
        view: &mut PreparedTerrain,
        config: &TerrainManagerConfig,
        active: &impl Fn() -> bool,
    ) -> Result<(), TerrainReadError> {
        for source in config.local_dem_sources.iter().filter(|s| {
            s.enabled && s.role == crate::engine::local_raster::RasterRole::BareEarthDem
        }) {
            worker_active(active)?;
            if let Some(local) = self.manager.inner.local.get(source) {
                self.prepare_source(
                    SourceRaster {
                        bounds: local.source.bounds,
                        domain: local.source.bounds,
                        source: ElevationSource::LocalDem,
                        offset_m: source.vertical_offset_m,
                        data: SourceData::Local(local),
                    },
                    view,
                    active,
                )?;
            }
        }
        Ok(())
    }

    fn open_source(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &Arc<TerrainManagerConfig>,
    ) -> Result<Option<SourceRaster>, TerrainReadError> {
        if source == ElevationSource::LegacyHgt {
            return Ok(self
                .manager
                .inner
                .legacy_hgt
                .get_tile(key.1 as f64 + 0.5, key.0 as f64 + 0.5, config, true)
                .map(|data| SourceRaster {
                    bounds: coverage_unit_bounds(key),
                    domain: coverage_unit_bounds(key),
                    source,
                    offset_m: 0.0,
                    data: SourceData::Legacy(data),
                }));
        }
        let result = match source {
            ElevationSource::Us3dep => self
                .manager
                .inner
                .us3dep
                .load_tile_by_key_snapshot(key, config, true),
            ElevationSource::Us3depS3 => self.manager.inner.us3dep_s3.load_tile_by_key(key, true),
            ElevationSource::Gedtm30 => self.manager.inner.gedtm30.load_tile_by_key(key, true),
            ElevationSource::Glo30 => self.manager.inner.glo30.load_tile_by_key(key, true),
            _ => return Ok(None),
        };
        let tile = match result {
            TileFetchResult::Ready(tile) => tile,
            TileFetchResult::NoData
                if source == ElevationSource::Glo30
                    && config.assume_missing_glo30_tiles_are_ocean =>
            {
                Arc::new(TerrainTile::from_dense(
                    coverage_unit_bounds(key),
                    1,
                    1,
                    vec![0.0],
                ))
            }
            TileFetchResult::NoData => return Ok(None),
            TileFetchResult::Pending => return Err(TerrainReadError::Pending),
            TileFetchResult::Failed
                if source == ElevationSource::Gedtm30
                    && crate::engine::download_tracker::current_task_active() =>
            {
                // A failed experimental ground source must not prevent the
                // configured lower-priority terrain sources from filling the
                // footprint. Cancellation remains an explicit stop.
                return Ok(None);
            }
            TileFetchResult::Failed => {
                return Err(TerrainReadError::Io(format!(
                    "{} source file is unavailable at {},{}",
                    source.label(),
                    key.1,
                    key.0
                )));
            }
        };
        let offset_m = match source {
            ElevationSource::Us3dep | ElevationSource::Us3depS3 => {
                config.three_dep_vertical_offset_m
            }
            ElevationSource::Glo30 => config.glo30_vertical_offset_m,
            ElevationSource::Gedtm30 => config.gedtm30_vertical_offset_m,
            _ => 0.0,
        };
        let domain = if source == ElevationSource::Us3dep {
            self.manager
                .inner
                .us3dep
                .three_dep_bounds_for_key(key, config)
        } else {
            coverage_unit_bounds(key)
        };
        Ok(Some(SourceRaster {
            bounds: tile.bounds,
            domain,
            source,
            offset_m,
            data: SourceData::Tile(tile),
        }))
    }

    fn source_path(
        &self,
        source: ElevationSource,
        key: (i32, i32),
        config: &TerrainManagerConfig,
    ) -> std::path::PathBuf {
        match source {
            ElevationSource::Us3dep => self.manager.inner.us3dep.tile_path(
                self.manager
                    .inner
                    .us3dep
                    .three_dep_bounds_for_key(key, config),
            ),
            ElevationSource::Us3depS3 => self.manager.inner.us3dep_s3.tile_path(key),
            ElevationSource::Gedtm30 => self.manager.inner.gedtm30.tile_path(key),
            ElevationSource::Glo30 => self.manager.inner.glo30.tile_path(key),
            ElevationSource::LegacyHgt => self.manager.inner.legacy_hgt.hgt_path((key.1, key.0)),
            _ => self.manager.cache_dir().to_path_buf(),
        }
    }

    fn prepare_source(
        &self,
        raster: SourceRaster,
        view: &mut PreparedTerrain,
        active: &impl Fn() -> bool,
    ) -> Result<(), TerrainReadError> {
        if !view
            .clips
            .iter()
            .any(|&b| intersection_inclusive(raster.bounds, b).is_some())
        {
            return Ok(());
        }
        if !raster.offset_m.is_finite() {
            return Err(TerrainReadError::InvalidRequest(
                "terrain vertical offset must be finite".into(),
            ));
        }
        let (tile, width, height) = match &raster.data {
            SourceData::Tile(t) => (Some(t), t.width, t.height),
            SourceData::Local(l) => (Some(&l.tile), l.tile.width, l.tile.height),
            SourceData::Legacy(data) => {
                let bytes = data.len() * std::mem::size_of::<i16>();
                check_bytes(view.pinned_bytes, bytes, self.max_bytes)?;
                view.pinned_bytes += bytes;
                view.sources.push(PreparedSource {
                    raster,
                    blocks: None,
                    complete: true,
                });
                return Ok(());
            }
        };
        let tile = tile.ok_or_else(|| TerrainReadError::Io("missing terrain raster".into()))?;
        let (bw, bh) = match &tile.storage {
            TerrainStorage::Tiled(t) => t.block_dimensions(),
            TerrainStorage::Dense(_) => (width.max(1), height.max(1)),
        };
        let mut indices = self.footprint.block_indices_with_cancel(
            raster.bounds,
            width,
            height,
            bw,
            bh,
            active,
        )?;
        indices.retain(|&idx| {
            view.clips
                .iter()
                .any(|&clip| block_intersects_clip(raster.bounds, width, height, bw, bh, idx, clip))
        });
        if indices.is_empty() {
            return Ok(());
        }
        let (blocks, bytes, complete) = match &tile.storage {
            TerrainStorage::Dense(data) => {
                let bytes = data.len() * std::mem::size_of::<f32>();
                check_bytes(view.pinned_bytes, bytes, self.max_bytes)?;
                (None, bytes, data.iter().all(|v| v.is_finite()))
            }
            TerrainStorage::Tiled(t) => {
                let across = width.div_ceil(bw);
                let estimate = indices
                    .iter()
                    .try_fold(0usize, |sum, &i| {
                        sum.checked_add(
                            (width - i % across * bw).min(bw)
                                * (height - i / across * bh).min(bh)
                                * 4,
                        )
                    })
                    .ok_or_else(|| {
                        TerrainReadError::LimitExceeded("terrain size overflow".into())
                    })?;
                check_bytes(
                    view.pinned_bytes,
                    estimate.saturating_add(t.metadata_bytes()),
                    self.max_bytes,
                )?;
                let lease = t.prepare_blocks(&indices, active)?;
                let complete = lease.all_finite();
                let bytes = lease.bytes().saturating_add(t.metadata_bytes());
                (Some(lease), bytes, complete)
            }
        };
        check_bytes(view.pinned_bytes, bytes, self.max_bytes)?;
        view.pinned_bytes += bytes;
        view.sources.push(PreparedSource {
            raster,
            blocks,
            complete,
        });
        Ok(())
    }
}

fn check_bytes(current: usize, added: usize, max: usize) -> Result<(), TerrainReadError> {
    if current.checked_add(added).is_none_or(|n| n > max) {
        return Err(TerrainReadError::LimitExceeded(
            "terrain view exceeds its pinned-byte allowance".into(),
        ));
    }
    Ok(())
}

fn contains_bounds(outer: RasterBounds, inner: RasterBounds) -> bool {
    outer.west <= inner.west
        && outer.east >= inner.east
        && outer.south <= inner.south
        && outer.north >= inner.north
}

fn source_covers(raster: &SourceRaster, region: RasterBounds) -> bool {
    contains_bounds(raster.bounds, region)
        && (raster.source == ElevationSource::LocalDem
            || (domain_contains(
                raster.domain,
                GeoPoint {
                    lat: region.south,
                    lon: region.west,
                },
            ) && domain_contains(
                raster.domain,
                GeoPoint {
                    lat: region.north,
                    lon: region.east,
                },
            )))
}

fn acquisition_bounds(footprint: &TerrainFootprint) -> Vec<RasterBounds> {
    let point_bounds = |point: GeoPoint| RasterBounds {
        west: point.lon,
        east: point.lon,
        south: point.lat,
        north: point.lat,
    };
    let bounds = match footprint {
        TerrainFootprint::Samples(points) => {
            points.iter().map(|&point| point_bounds(point)).collect()
        }
        TerrainFootprint::Circle { center, radius_m } if *radius_m == 0.0 => {
            vec![point_bounds(*center)]
        }
        TerrainFootprint::Corridor { path, half_width_m }
            if path.len() == 1 && *half_width_m == 0.0 =>
        {
            vec![point_bounds(path[0])]
        }
        _ => footprint.bounds(),
    };
    normalize_clips(bounds)
}

fn normalize_clips(clips: Vec<RasterBounds>) -> Vec<RasterBounds> {
    let mut result = Vec::with_capacity(clips.len());
    for mut clip in clips {
        // Equality treats signed zero alike; canonicalize it so sorting groups
        // every equal rectangle together for deduplication.
        for edge in [
            &mut clip.south,
            &mut clip.west,
            &mut clip.north,
            &mut clip.east,
        ] {
            if *edge == 0.0 {
                *edge = 0.0;
            }
        }
        if clip.west == 180.0 && clip.east == 180.0 {
            clip.west = -180.0;
            clip.east = -180.0;
        }
        result.push(clip);
        if clip.east == 180.0 && clip.west < 180.0 {
            let alias = RasterBounds {
                west: -180.0,
                east: -180.0,
                ..clip
            };
            result.push(alias);
        }
    }
    result.sort_unstable_by(|a, b| {
        a.south
            .total_cmp(&b.south)
            .then(a.west.total_cmp(&b.west))
            .then(a.north.total_cmp(&b.north))
            .then(a.east.total_cmp(&b.east))
    });
    result.dedup();
    result
}

fn domain_contains(bounds: RasterBounds, point: GeoPoint) -> bool {
    point.lon >= bounds.west
        && (point.lon < bounds.east || (point.lon == 180.0 && bounds.east == 180.0))
        && point.lat >= bounds.south
        && (point.lat < bounds.north || (point.lat == 90.0 && bounds.north == 90.0))
}

fn intersection_inclusive(a: RasterBounds, b: RasterBounds) -> Option<RasterBounds> {
    let result = RasterBounds {
        west: a.west.max(b.west),
        east: a.east.min(b.east),
        south: a.south.max(b.south),
        north: a.north.min(b.north),
    };
    (result.west <= result.east && result.south <= result.north).then_some(result)
}

fn block_intersects_clip(
    bounds: RasterBounds,
    width: usize,
    height: usize,
    bw: usize,
    bh: usize,
    index: usize,
    clip: RasterBounds,
) -> bool {
    let across = width.div_ceil(bw);
    let cx = index % across;
    let cy = index / across;
    let dx = bounds.width_degrees() / width as f64;
    let dy = bounds.height_degrees() / height as f64;
    let block = RasterBounds {
        west: bounds.west + (cx * bw).saturating_sub(1) as f64 * dx,
        east: bounds.west + ((cx + 1) * bw + 1).min(width) as f64 * dx,
        north: bounds.north - (cy * bh).saturating_sub(1) as f64 * dy,
        south: bounds.north - ((cy + 1) * bh + 1).min(height) as f64 * dy,
    };
    intersection_inclusive(block, clip).is_some()
}

fn split_bounds(bounds: RasterBounds) -> Result<(RasterBounds, RasterBounds), TerrainReadError> {
    let mut a = bounds;
    let mut b = bounds;
    if bounds.width_degrees() > bounds.height_degrees() {
        let mid = (bounds.west + bounds.east) * 0.5;
        if mid == bounds.west || mid == bounds.east {
            return Err(TerrainReadError::LimitExceeded(
                "a native terrain block exceeds the pin allowance".into(),
            ));
        }
        a.east = mid;
        b.west = mid;
    } else {
        let mid = (bounds.south + bounds.north) * 0.5;
        if mid == bounds.south || mid == bounds.north {
            return Err(TerrainReadError::LimitExceeded(
                "a native terrain block exceeds the pin allowance".into(),
            ));
        }
        a.north = mid;
        b.south = mid;
    }
    Ok((a, b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalized_clips_are_sorted_unique_with_antimeridian_aliases() {
        let bounds = |west, east| RasterBounds {
            west,
            east,
            south: 0.0,
            north: 1.0,
        };
        assert_eq!(
            normalize_clips(vec![
                bounds(170.0, 180.0),
                bounds(0.0, 1.0),
                RasterBounds {
                    south: -0.0,
                    ..bounds(0.0, 1.0)
                },
                bounds(180.0, 180.0),
                bounds(170.0, 180.0),
            ]),
            vec![
                bounds(-180.0, -180.0),
                bounds(0.0, 1.0),
                bounds(170.0, 180.0)
            ]
        );
    }

    #[test]
    fn profile_session_retains_generation_and_fresh_session_reads_replacement() {
        let (dir, manager) = tiled_fixture();
        let point = GeoPoint {
            lat: 43.75,
            lon: -78.75,
        };
        let mut session = manager.profile_session(&|| true).unwrap();
        let first = session
            .sample_profile(&[point], ProfileSampling::Count(1), &|| true)
            .unwrap();
        assert_eq!(first[0].sample.elevation_m, Some(254.0));
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = path.with_extension("replace.tmp");
        std::fs::write(
            &replacement,
            geotiff::tests::encode_predictor3_tiled_lzw_f32(
                256,
                256,
                32,
                32,
                &vec![999.0; 256 * 256],
            ),
        )
        .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(modified + Duration::from_secs(2))
            .unwrap();
        std::fs::rename(replacement, path).unwrap();
        assert!(matches!(
            session.sample_profile(&[point], ProfileSampling::Count(1), &|| false),
            Err(TerrainReadError::Canceled)
        ));
        let retained = session
            .sample_profile(&[point], ProfileSampling::Count(1), &|| true)
            .unwrap();
        assert_eq!(retained[0].sample.elevation_m, Some(254.0));
        let fresh = manager
            .sample_profile(&[point], ProfileSampling::Count(1), &|| true)
            .unwrap();
        assert_eq!(fresh[0].sample.elevation_m, Some(999.0));
    }

    #[test]
    fn sample_point_reuses_session_and_respects_cancellation() {
        let (_dir, manager) = tiled_fixture();
        let point = GeoPoint {
            lat: 43.75,
            lon: -78.75,
        };
        let mut session = manager.profile_session(&|| true).unwrap();
        let first = session.sample_point(point, &|| true).unwrap();
        assert_eq!(first.elevation_m, Some(254.0));
        assert_eq!(session.opened.len(), 1);
        let second = session.sample_point(point, &|| true).unwrap();
        assert_eq!(second.elevation_m, Some(254.0));
        assert_eq!(session.opened.len(), 1);
        assert!(matches!(
            session.sample_point(point, &|| false),
            Err(TerrainReadError::Canceled)
        ));
    }

    fn fixture() -> (tempfile::TempDir, TerrainManager) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("glo30")).unwrap();
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(
                2,
                2,
                &[100.0, 200.0, 300.0, 400.0],
            )
            .unwrap();
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        (dir, manager)
    }

    #[test]
    fn unavailable_gedtm_falls_back_to_cached_global_surface() {
        let (_dir, manager) = fixture();
        let mut config = manager.config();
        config.enable_gedtm30 = true;
        manager.update_config(config);
        crate::engine::download_tracker::with_cached_downloads_only(|| {
            let center = GeoPoint {
                lat: 43.5,
                lon: -78.5,
            };
            let view = manager.prepare_circle(center, 100.0, &|| true).unwrap();
            let sample = view.sample(center).unwrap();
            assert_eq!(sample.source, ElevationSource::Glo30);
            assert_eq!(sample.elevation_m, Some(250.0));
        });
    }

    #[test]
    fn prepared_circle_keeps_source_pixels_after_disk_replacement() {
        let (dir, manager) = fixture();
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let view = manager.prepare_circle(center, 100.0, &|| true).unwrap();
        std::fs::remove_file(
            dir.path()
                .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"),
        )
        .unwrap();
        let sample = view.sample(center).unwrap();
        assert_eq!(sample.elevation_m, Some(250.0));
        assert_eq!(sample.source, ElevationSource::Glo30);
        assert!(
            view.sample(GeoPoint {
                lat: 43.8,
                lon: -78.5
            })
            .is_err()
        );
    }

    #[test]
    fn fresh_request_observes_replaced_file_while_previous_view_keeps_its_generation() {
        let (dir, manager) = fixture();
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[100.0; 4])
            .unwrap();
        let point = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let old = manager.prepare_circle(point, 100.0, &|| true).unwrap();
        assert_eq!(old.sample(point).unwrap().elevation_m, Some(100.0));
        let old_modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        let replacement = path.with_extension("replace.tmp");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&replacement).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[200.0; 4])
            .unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&replacement)
            .unwrap()
            .set_modified(old_modified + Duration::from_secs(2))
            .unwrap();
        std::fs::rename(replacement, path).unwrap();
        let fresh = manager.prepare_circle(point, 100.0, &|| true).unwrap();
        assert_eq!(fresh.sample(point).unwrap().elevation_m, Some(200.0));
        assert_eq!(old.sample(point).unwrap().elevation_m, Some(100.0));
    }

    #[test]
    fn profile_returns_ordered_distance_and_source_without_physical_width() {
        let (_dir, manager) = fixture();
        let path = [
            GeoPoint {
                lat: 43.75,
                lon: -78.75,
            },
            GeoPoint {
                lat: 43.25,
                lon: -78.25,
            },
        ];
        let profile = manager
            .sample_profile(&path, ProfileSampling::Count(3), &|| true)
            .unwrap();
        assert_eq!(profile.len(), 3);
        assert_eq!(profile[0].sample.elevation_m, Some(100.0));
        assert_eq!(profile[1].sample.elevation_m, Some(250.0));
        assert_eq!(profile[2].sample.elevation_m, Some(400.0));
        assert_eq!(profile[0].distance_m, 0.0);
        assert!(profile[2].distance_m > profile[1].distance_m);
        assert_eq!(profile[1].sample.source, ElevationSource::Glo30);
        assert!(matches!(
            manager.sample_profile(&path, ProfileSampling::Count(3), &|| false),
            Err(TerrainReadError::Canceled)
        ));
    }

    #[test]
    fn insufficient_budget_is_explicit_and_batches_do_not_pin_whole_request() {
        let (_dir, manager) = fixture();
        let footprint = TerrainFootprint::Circle {
            center: GeoPoint {
                lat: 43.5,
                lon: -78.5,
            },
            radius_m: 100.0,
        };
        assert!(matches!(
            manager.prepare_terrain(footprint.clone(), 1, &|| true),
            Err(TerrainReadError::LimitExceeded(_))
        ));
        let mut batches = manager.terrain_batches(footprint, 1024, &|| true).unwrap();
        let batch = batches.next_batch(&|| true).unwrap().unwrap();
        assert_eq!(
            batch
                .sample(GeoPoint {
                    lat: 43.5,
                    lon: -78.5
                })
                .unwrap()
                .elevation_m,
            Some(250.0)
        );
        assert!(batches.next_batch(&|| true).unwrap().is_none());
    }

    #[test]
    fn prepared_view_uses_provider_half_open_tile_ownership_at_degree_boundary() {
        let (dir, manager) = fixture();
        for (name, z) in [
            ("Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif", 111.0),
            ("Copernicus_DSM_COG_10_N43_00_W078_00_DEM.tif", 222.0),
        ] {
            tiff::encoder::TiffEncoder::new(
                std::fs::File::create(dir.path().join("glo30").join(name)).unwrap(),
            )
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[z; 4])
            .unwrap();
        }
        let view = manager
            .prepare_circle(
                GeoPoint {
                    lat: 43.5,
                    lon: -78.0,
                },
                10_000.0,
                &|| true,
            )
            .unwrap();
        assert_eq!(
            view.sample(GeoPoint {
                lat: 43.5,
                lon: -78.0
            })
            .unwrap()
            .elevation_m,
            Some(222.0)
        );
    }

    #[test]
    fn captured_batch_configuration_survives_manager_offset_change() {
        let (_dir, manager) = fixture();
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let mut request = manager
            .terrain_batches(
                TerrainFootprint::Circle {
                    center,
                    radius_m: 100.0,
                },
                1024,
                &|| true,
            )
            .unwrap();
        let mut changed = manager.config();
        changed.glo30_vertical_offset_m = 99.0;
        manager.update_config(changed);
        let view = request.next_batch(&|| true).unwrap().unwrap();
        assert_eq!(view.sample(center).unwrap().elevation_m, Some(250.0));
    }

    #[test]
    fn actual_nodata_hole_uses_lower_priority_source() {
        let (dir, _manager) = fixture();
        std::fs::create_dir_all(dir.path().join("3dep13")).unwrap();
        tiff::encoder::TiffEncoder::new(
            std::fs::File::create(dir.path().join("3dep13/USGS_13_n44w079.tif")).unwrap(),
        )
        .unwrap()
        .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[f32::NAN; 4])
        .unwrap();
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let view = manager.prepare_circle(center, 100.0, &|| true).unwrap();
        assert_eq!(view.sample(center).unwrap().elevation_m, Some(250.0));
        assert_eq!(view.sample(center).unwrap().source, ElevationSource::Glo30);
    }

    #[test]
    fn antimeridian_alias_samples_the_same_captured_source() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("glo30")).unwrap();
        for (name, z) in [
            ("Copernicus_DSM_COG_10_N00_00_W180_00_DEM.tif", 100.0),
            ("Copernicus_DSM_COG_10_N00_00_E179_00_DEM.tif", 200.0),
        ] {
            tiff::encoder::TiffEncoder::new(
                std::fs::File::create(dir.path().join("glo30").join(name)).unwrap(),
            )
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[z; 4])
            .unwrap();
        }
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        let view = manager
            .prepare_circle(
                GeoPoint {
                    lat: 0.5,
                    lon: 180.0,
                },
                100.0,
                &|| true,
            )
            .unwrap();
        assert_eq!(
            view.sample(GeoPoint {
                lat: 0.5,
                lon: 180.0
            })
            .unwrap()
            .elevation_m,
            Some(100.0)
        );
        assert_eq!(
            view.sample(GeoPoint {
                lat: 0.5,
                lon: -180.0
            })
            .unwrap()
            .elevation_m,
            Some(100.0)
        );
    }

    #[test]
    fn request_rejects_nonfinite_vertical_offset_instead_of_ready_nan() {
        let (_dir, manager) = fixture();
        let mut config = manager.config();
        config.glo30_vertical_offset_m = f64::NAN;
        manager.update_config(config);
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        assert!(matches!(
            manager.prepare_circle(center, 100.0, &|| true),
            Err(TerrainReadError::InvalidRequest(_))
        ));
    }

    fn tiled_fixture() -> (tempfile::TempDir, TerrainManager) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("glo30")).unwrap();
        let pixels: Vec<_> = (0..256)
            .flat_map(|y| (0..256).map(move |x| (3 * y + x) as f32))
            .collect();
        let bytes = geotiff::tests::encode_predictor3_tiled_lzw_f32(256, 256, 32, 32, &pixels);
        std::fs::write(
            dir.path()
                .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif"),
            bytes,
        )
        .unwrap();
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        (dir, manager)
    }

    #[test]
    fn actual_tiled_circle_pins_subset_surviving_trim_and_atomic_replacement() {
        let (dir, manager) = tiled_fixture();
        let center = GeoPoint {
            lat: 43.75,
            lon: -78.75,
        };
        let view = manager.prepare_circle(center, 500.0, &|| true).unwrap();
        assert!(view.pinned_bytes() < 256 * 256 * 4 / 2);
        let SourceData::Tile(tile) = &view.sources[0].raster.data else {
            panic!("expected raster")
        };
        let TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected TIFF blocks")
        };
        assert_eq!(view.sample(center).unwrap().elevation_m, Some(254.0));
        raster.trim_to_bytes(0);
        assert!(raster.cached_block_count() > 0);
        assert!(raster.cached_block_count() < 64);
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        let replacement = path.with_extension("replace.tmp");
        std::fs::write(
            &replacement,
            geotiff::tests::encode_predictor3_tiled_lzw_f32(
                256,
                256,
                32,
                32,
                &vec![999.0; 256 * 256],
            ),
        )
        .unwrap();
        std::fs::rename(replacement, path).unwrap();
        assert_eq!(view.sample(center).unwrap().elevation_m, Some(254.0));
    }

    #[test]
    fn prepared_interpolation_at_block_seam_does_not_reenter_the_cache() {
        let (_dir, manager) = tiled_fixture();
        let point = GeoPoint {
            lat: 43.75,
            lon: -78.75,
        };
        let view = manager.prepare_circle(point, 0.0, &|| true).unwrap();
        let SourceData::Tile(tile) = &view.sources[0].raster.data else {
            panic!("expected provider tile");
        };
        let TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected TIFF blocks");
        };
        let expected = tile.sample_result(point.lat, point.lon).unwrap();
        raster.with_cache_locked_for_test(|| {
            std::thread::scope(|scope| {
                scope
                    .spawn(|| {
                        register_main_thread();
                        let sample = view.sample(point).unwrap();
                        assert_eq!(sample.elevation_m, expected);
                        assert_eq!(sample.source, ElevationSource::Glo30);
                    })
                    .join()
                    .unwrap();
            });
        });
    }

    #[test]
    fn tiled_batches_cover_samples_with_bounded_pins_and_no_request_block_ownership() {
        let (_dir, manager) = tiled_fixture();
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let mut request = manager
            .terrain_batches(
                TerrainFootprint::Circle {
                    center,
                    radius_m: 25_000.0,
                },
                30_000,
                &|| true,
            )
            .unwrap();
        let points: Vec<_> = (0..=20)
            .map(|i| GeoPoint {
                lat: 43.5,
                lon: -78.65 + i as f64 * 0.015,
            })
            .collect();
        let mut covered = vec![false; points.len()];
        let mut count = 0;
        let mut last_weak = None;
        while let Some(view) = request.next_batch(&|| true).unwrap() {
            count += 1;
            assert!(count < 256, "batch subdivision must make progress");
            assert!(view.pinned_bytes() <= 30_000);
            for (index, &point) in points.iter().enumerate() {
                if let Ok(sample) = view.sample(point) {
                    assert_eq!(sample.source, ElevationSource::Glo30);
                    covered[index] = true;
                }
            }
            if let Some(source) = view.sources.first()
                && let SourceData::Tile(tile) = &source.raster.data
            {
                last_weak = Some(Arc::downgrade(tile));
            }
        }
        assert!(count > 1);
        assert!(covered.into_iter().all(|v| v));
        request.manager.inner.glo30.forget_tile(RasterBounds {
            west: -79.0,
            east: -78.0,
            south: 43.0,
            north: 44.0,
        });
        let tile = last_weak
            .unwrap()
            .upgrade()
            .expect("request keeps the stable TIFF identity");
        let TerrainStorage::Tiled(raster) = &tile.storage else {
            panic!("expected tiled source")
        };
        raster.trim_to_bytes(0);
        assert_eq!(
            raster.cached_block_count(),
            0,
            "request metadata must not pin decoded blocks"
        );
    }

    #[test]
    fn completed_dense_batch_does_not_leave_payload_pinned_by_request_metadata() {
        let (_dir, manager) = fixture();
        let mut request = manager
            .terrain_batches(
                TerrainFootprint::Circle {
                    center: GeoPoint {
                        lat: 43.5,
                        lon: -78.5,
                    },
                    radius_m: 100.0,
                },
                1024,
                &|| true,
            )
            .unwrap();
        let view = request.next_batch(&|| true).unwrap().unwrap();
        let SourceData::Tile(tile) = &view.sources[0].raster.data else {
            panic!("expected dense source")
        };
        let weak = Arc::downgrade(tile);
        request.manager.inner.glo30.forget_tile(RasterBounds {
            west: -79.0,
            east: -78.0,
            south: 43.0,
            north: 44.0,
        });
        drop(view);
        manager.inner.glo30.forget_tile(RasterBounds {
            west: -79.0,
            east: -78.0,
            south: 43.0,
            north: 44.0,
        });
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn next_batch_applies_backpressure_until_previous_view_is_dropped() {
        let (_dir, manager) = tiled_fixture();
        let mut request = manager
            .terrain_batches(
                TerrainFootprint::Circle {
                    center: GeoPoint {
                        lat: 43.5,
                        lon: -78.5,
                    },
                    radius_m: 25_000.0,
                },
                30_000,
                &|| true,
            )
            .unwrap();
        let first = request.next_batch(&|| true).unwrap().unwrap();
        assert!(matches!(
            request.next_batch(&|| true),
            Err(TerrainReadError::Pending)
        ));
        drop(first);
        assert!(request.next_batch(&|| true).unwrap().is_some());
    }

    #[test]
    fn interrupted_batch_can_retry_the_same_geographic_clip() {
        let (_dir, manager) = fixture();
        let center = GeoPoint {
            lat: 43.5,
            lon: -78.5,
        };
        let mut request = manager
            .terrain_batches(
                TerrainFootprint::Circle {
                    center,
                    radius_m: 100.0,
                },
                1024,
                &|| true,
            )
            .unwrap();
        let calls = std::cell::Cell::new(0);
        let active = || {
            let n = calls.get();
            calls.set(n + 1);
            n == 0
        };
        assert!(matches!(
            request.next_batch(&active),
            Err(TerrainReadError::Canceled)
        ));
        assert!(request.next_batch(&|| true).unwrap().is_some());
    }

    #[test]
    fn profile_exact_degree_endpoint_acquires_its_own_native_source() {
        let (dir, manager) = fixture();
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W078_00_DEM.tif");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[999.0; 4])
            .unwrap();
        let samples = manager
            .sample_profile(
                &[
                    GeoPoint {
                        lat: 43.5,
                        lon: -78.5,
                    },
                    GeoPoint {
                        lat: 43.5,
                        lon: -78.0,
                    },
                ],
                ProfileSampling::Count(2),
                &|| true,
            )
            .unwrap();
        assert_eq!(samples[1].sample.source, ElevationSource::Glo30);
        assert_eq!(samples[1].sample.elevation_m, Some(999.0));
    }

    #[test]
    fn zero_radius_antimeridian_and_north_pole_requests_acquire_valid_cells() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("glo30")).unwrap();
        for (name, z) in [
            ("Copernicus_DSM_COG_10_N00_00_W180_00_DEM.tif", 123.0),
            ("Copernicus_DSM_COG_10_N89_00_E000_00_DEM.tif", 456.0),
        ] {
            tiff::encoder::TiffEncoder::new(
                std::fs::File::create(dir.path().join("glo30").join(name)).unwrap(),
            )
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[z; 4])
            .unwrap();
        }
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                ..Default::default()
            },
        );
        for (point, z) in [
            (
                GeoPoint {
                    lat: 0.5,
                    lon: 180.0,
                },
                123.0,
            ),
            (
                GeoPoint {
                    lat: 90.0,
                    lon: 0.5,
                },
                456.0,
            ),
        ] {
            let profile = manager
                .sample_profile(&[point], ProfileSampling::Count(1), &|| true)
                .unwrap();
            assert_eq!(profile[0].sample.elevation_m, Some(z));
            let view = manager.prepare_circle(point, 0.0, &|| true).unwrap();
            assert_eq!(view.sample(point).unwrap().elevation_m, Some(z));
        }
    }

    #[test]
    fn whole_profile_rejects_source_replacement_between_sampling_groups() {
        let (dir, manager) = fixture();
        let changed = std::cell::Cell::new(false);
        let active = || {
            if !changed.get() && manager.inner.glo30.cached_bytes() > 0 {
                changed.set(true);
                let path = dir
                    .path()
                    .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
                let replacement = path.with_extension("replace.tmp");
                tiff::encoder::TiffEncoder::new(std::fs::File::create(&replacement).unwrap())
                    .unwrap()
                    .write_image::<tiff::encoder::colortype::Gray32Float>(2, 2, &[999.0; 4])
                    .unwrap();
                std::fs::rename(replacement, path).unwrap();
                manager.inner.glo30.forget_tile(RasterBounds {
                    west: -79.0,
                    east: -78.0,
                    south: 43.0,
                    north: 44.0,
                });
            }
            true
        };
        let result = manager.sample_profile(
            &[
                GeoPoint {
                    lat: 43.75,
                    lon: -78.75,
                },
                GeoPoint {
                    lat: 43.25,
                    lon: -78.25,
                },
            ],
            ProfileSampling::Count(513),
            &active,
        );
        assert!(changed.get());
        match result {
            Err(TerrainReadError::Io(_)) => {}
            Ok(profile) => {
                for (i, sample) in profile.iter().enumerate() {
                    let expected = 100.0 + 300.0 * i as f64 / 512.0;
                    assert!(
                        (sample.sample.elevation_m.unwrap() - expected).abs() < 1e-9,
                        "one profile must never mix source generations"
                    );
                }
            }
            Err(error) => panic!("unexpected profile error: {error}"),
        }
    }

    #[test]
    fn prepare_bounds_pins_blocks_and_matches_blocking_samples() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("glo30/Copernicus_DSM_COG_10_N43_00_W079_00_DEM.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        tiff::encoder::TiffEncoder::new(std::fs::File::create(&path).unwrap())
            .unwrap()
            .write_image::<tiff::encoder::colortype::Gray32Float>(
                2,
                2,
                &[100.0, 200.0, 300.0, 400.0],
            )
            .unwrap();
        let manager = TerrainManager::with_config_prepared(
            Some(dir.path().to_path_buf()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_gedtm30: false,
                enable_glo30: true,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        );
        let prepared = manager
            .prepare_bounds(
                RasterBounds {
                    west: -78.8,
                    south: 43.2,
                    east: -78.2,
                    north: 43.8,
                },
                &|| true,
            )
            .expect("prepare_bounds should succeed on cached GLO-30 tile");
        assert!(prepared.pinned_bytes() > 0);
        for (lat, lon) in [(43.25, -78.75), (43.5, -78.5), (43.75, -78.25)] {
            let expected = manager.get_elevation_sample_blocking(lat, lon);
            let actual = prepared
                .sample(GeoPoint { lat, lon })
                .expect("point inside bounds must sample");
            assert_eq!(actual.source, expected.source);
            assert_eq!(
                actual.elevation_m.unwrap().to_bits(),
                expected.elevation_m.to_bits()
            );
        }
    }
}
