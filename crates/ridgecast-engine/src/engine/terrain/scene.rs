//! Worker-only terrain sampling for the main map's 3D mesh.

use super::*;
use crate::engine::local_raster::{LocalRaster, RasterRole};
use std::collections::HashMap;

const MAX_DEPENDENCIES_PER_SOURCE: usize = 32;
const MAX_RETAINED_RASTER_BYTES: usize = 96 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SceneElevation {
    Measured(f64),
    AssumedOcean(f64),
    Pending,
    Unavailable,
}

type Dependencies<T> = HashMap<(i32, i32), fetcher::TileFetchResult<T>>;

pub struct SceneTerrainSampler<'a> {
    manager: &'a TerrainManager,
    config: Arc<TerrainManagerConfig>,
    local: Vec<(Arc<LocalRaster>, f64)>,
    spacing_m: f64,
    retained_bytes: usize,
    pending: bool,
    last_from_glo: bool,
    dynamic: Dependencies<TerrainTile>,
    static_3dep: Dependencies<TerrainTile>,
    gedtm30: Dependencies<TerrainTile>,
    glo30: Dependencies<TerrainTile>,
    legacy: Dependencies<Vec<i16>>,
    block: geotiff::ProfileBlock,
}

impl TerrainManager {
    pub fn watch_scene_terrain(wake: &Arc<dyn Fn() + Send + Sync>) {
        fetcher::subscribe_scene(wake);
    }

    pub fn scene_sampler(&self, spacing_m: f64) -> SceneTerrainSampler<'_> {
        let config = self.config_snapshot();
        let local = config
            .local_dem_sources
            .iter()
            .filter(|source| source.enabled && source.role == RasterRole::BareEarthDem)
            .filter_map(|source| {
                self.inner
                    .local
                    .get(source)
                    .map(|raster| (raster, source.vertical_offset_m))
            })
            .collect();
        SceneTerrainSampler {
            manager: self,
            config,
            local,
            spacing_m,
            retained_bytes: 0,
            pending: false,
            last_from_glo: false,
            dynamic: HashMap::new(),
            static_3dep: HashMap::new(),
            gedtm30: HashMap::new(),
            glo30: HashMap::new(),
            legacy: HashMap::new(),
            block: geotiff::ProfileBlock::default(),
        }
    }
}

fn dependency<'a, T>(
    dependencies: &'a mut Dependencies<T>,
    retained_bytes: &mut usize,
    key: (i32, i32),
    load: impl FnOnce() -> fetcher::TileFetchResult<T>,
    bytes: impl FnOnce(&T) -> usize,
) -> Option<&'a fetcher::TileFetchResult<T>> {
    use std::collections::hash_map::Entry;

    let has_capacity = dependencies.len() < MAX_DEPENDENCIES_PER_SOURCE
        && *retained_bytes < MAX_RETAINED_RASTER_BYTES;
    match dependencies.entry(key) {
        Entry::Occupied(entry) => Some(entry.into_mut()),
        Entry::Vacant(entry) if has_capacity => {
            let mut result = load();
            if let fetcher::TileFetchResult::Ready(tile) = &result {
                let total = retained_bytes.saturating_add(bytes(tile));
                if total > MAX_RETAINED_RASTER_BYTES {
                    result = fetcher::TileFetchResult::Failed;
                } else {
                    *retained_bytes = total;
                }
            }
            Some(entry.insert(result))
        }
        Entry::Vacant(_) => None,
    }
}

fn geo_tiff_sample(
    dependency: Option<&fetcher::TileFetchResult<TerrainTile>>,
    block: &mut geotiff::ProfileBlock,
    [lat, lon]: [f64; 2],
    offset: f64,
    pending: &mut bool,
) -> Option<SceneElevation> {
    match dependency? {
        fetcher::TileFetchResult::Ready(tile) if !matches!(&tile.storage, TerrainStorage::Tiled(raster) if !raster.scene_blocks_fit()) => {
            tile.sample_with_profile_block(lat, lon, Some(block))
                .ok()
                .flatten()
                .map(|height| SceneElevation::Measured(height + offset))
        }
        fetcher::TileFetchResult::Pending => {
            *pending = true;
            None
        }
        _ => None,
    }
}

impl SceneTerrainSampler<'_> {
    pub fn has_pending(&self) -> bool {
        self.pending
    }

    /// Scattered network sites can span many more rasters than a terrain tile.
    /// Release the previous batch before it crowds out the next antenna sample.
    /// Keep the captured configuration and any pending retry across batches.
    pub fn sample_site(&mut self, lat: f64, lon: f64) -> SceneElevation {
        if self.retained_bytes >= MAX_RETAINED_RASTER_BYTES / 2
            || [
                self.dynamic.len(),
                self.static_3dep.len(),
                self.gedtm30.len(),
                self.glo30.len(),
                self.legacy.len(),
            ]
            .into_iter()
            .any(|count| count >= MAX_DEPENDENCIES_PER_SOURCE)
        {
            self.dynamic.clear();
            self.static_3dep.clear();
            self.gedtm30.clear();
            self.glo30.clear();
            self.legacy.clear();
            self.block = geotiff::ProfileBlock::default();
            self.retained_bytes = 0;
        }
        self.sample(lat, lon)
    }

    /// GLO-30 already contains buildings and canopy. Avoid adding a
    /// modeled footprint height again on top of those elevations.
    pub(crate) fn last_from_glo(&self) -> bool {
        self.last_from_glo
    }
    pub fn sample(&mut self, lat: f64, lon: f64) -> SceneElevation {
        self.last_from_glo = false;
        use fetcher::TileFetchResult;

        let local = || {
            self.local.iter().find_map(|(raster, offset)| {
                raster
                    .elevation(lat, lon)
                    .map(|height| height - raster.source.vertical_offset_m + offset)
            })
        };
        if self.config.local_dem_first
            && let Some(height) = local()
        {
            return SceneElevation::Measured(height);
        }

        let providers = &self.manager.inner;
        let degree = (lon.floor() as i32, lat.floor() as i32);
        let in_3dep = us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon);
        let mut pending = false;
        let mut tiff = |result: Option<&TileFetchResult<TerrainTile>>, offset| {
            geo_tiff_sample(result, &mut self.block, [lat, lon], offset, &mut pending)
        };

        // Give degree-wide rasters priority for regional meshes. Dynamic tiles
        // remain a bounded fallback for areas where they are the only source.
        let dynamic = || {
            if !self.config.enable_3dep || !in_3dep {
                return None;
            }
            let key = providers.us3dep.three_dep_key(lat, lon, &self.config);
            Some((key, self.config.three_dep_vertical_offset_m))
        };
        let measured = (self.spacing_m < 85.0)
            .then(dynamic)
            .flatten()
            .and_then(|(key, offset)| {
                tiff(
                    dependency(
                        &mut self.dynamic,
                        &mut self.retained_bytes,
                        key,
                        || {
                            providers
                                .us3dep
                                .scene_dependency(key, &self.config, self.spacing_m)
                        },
                        TerrainTile::mem_bytes,
                    ),
                    offset,
                )
            });
        let measured = measured.or_else(|| {
            if !self.config.enable_3dep_s3_mirror || !in_3dep {
                return None;
            }
            tiff(
                dependency(
                    &mut self.static_3dep,
                    &mut self.retained_bytes,
                    degree,
                    || providers.us3dep_s3.scene_dependency(degree, self.spacing_m),
                    TerrainTile::mem_bytes,
                ),
                self.config.three_dep_vertical_offset_m,
            )
        });
        let measured = measured.or_else(|| {
            if !self.config.enable_gedtm30 {
                return None;
            }
            tiff(
                dependency(
                    &mut self.gedtm30,
                    &mut self.retained_bytes,
                    degree,
                    || providers.gedtm30.scene_dependency(degree, self.spacing_m),
                    TerrainTile::mem_bytes,
                ),
                self.config.gedtm30_vertical_offset_m,
            )
        });
        let measured = measured.or_else(|| {
            if !self.config.enable_glo30 {
                return None;
            }
            let result = dependency(
                &mut self.glo30,
                &mut self.retained_bytes,
                degree,
                || providers.glo30.scene_dependency(degree, self.spacing_m),
                TerrainTile::mem_bytes,
            );
            if matches!(result, Some(TileFetchResult::NoData))
                && self.config.assume_missing_glo30_tiles_are_ocean
            {
                return Some(SceneElevation::AssumedOcean(
                    self.config.glo30_vertical_offset_m,
                ));
            }
            let value = tiff(result, self.config.glo30_vertical_offset_m);
            self.last_from_glo = matches!(value, Some(SceneElevation::Measured(_)));
            value
        });
        let measured = measured.or_else(|| {
            if self.spacing_m < 85.0 {
                return None;
            }
            let (key, offset) = dynamic()?;
            tiff(
                dependency(
                    &mut self.dynamic,
                    &mut self.retained_bytes,
                    key,
                    || {
                        providers
                            .us3dep
                            .scene_dependency(key, &self.config, self.spacing_m)
                    },
                    TerrainTile::mem_bytes,
                ),
                offset,
            )
        });
        let measured = measured.or_else(|| {
            if !self.config.enable_legacy_skadi_fallback {
                return None;
            }
            match dependency(
                &mut self.legacy,
                &mut self.retained_bytes,
                (degree.1, degree.0),
                || providers.legacy_hgt.scene_dependency((degree.1, degree.0)),
                |tile| tile.capacity() * size_of::<i16>(),
            )? {
                TileFetchResult::Ready(tile) => {
                    legacy_hgt::LegacyHgtProvider::sample_elevation(tile.as_slice(), lat, lon)
                        .map(SceneElevation::Measured)
                }
                TileFetchResult::Pending => {
                    pending = true;
                    None
                }
                _ => None,
            }
        });
        self.pending |= pending;
        measured
            .or_else(|| local().map(SceneElevation::Measured))
            .unwrap_or(if pending {
                SceneElevation::Pending
            } else {
                SceneElevation::Unavailable
            })
    }
}
