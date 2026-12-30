//! WorldPop Population Data Manager
//!
//! Downloads, caches, and queries WorldPop 2020 country-level population
//! UN-adjusted constrained rasters (GeoTIFF, ~100 m resolution). Raster headers
//! are loaded on workers and pixel chunks are decoded on demand into an LRU.
//!
//! ## Data Source
//! WorldPop UN-adjusted Constrained Population Counts 2020 — ~3 arc-second (~100 m)
//! resolution, WGS 84, float32 (people per pixel). CC-BY-4.0.
//! <https://source.coop/wfp/wp-pop-icunadj>

use crate::engine::geodata_sources::{
    PopulationSource, PopulationSourceLayout, default_population_sources,
};
use crate::engine::terrain::RasterBounds;
use directories::ProjectDirs;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

mod countries;
mod delivery;
mod tile;

pub use countries::{COUNTRY_BOUNDS, CountryDef, country_code_for_point, country_codes_for_bounds};
pub use delivery::build_worldpop_url;
pub(crate) use delivery::{build_github_archive_part_url, population_source_tiff_url};
pub use tile::PopulationTile;

#[cfg(test)]
use delivery::{
    build_flat_worldpop_url, content_range_total, discard_partial, entry_name_is_contained,
    extract_population_archive, locate_extracted_tiff, partial_source_path, population_deliveries,
    read_partial_source, resumable_partial_bytes, write_partial_source,
};

/// Configured sources plus the list actually used for downloads. `RIDGECAST_WORLDPOP_MIRROR`
/// replaces the download list with a single mirror. `identity` digests the download list and
/// scopes loaded tiles and failure markers, so changing sources never reuses stale state.
#[derive(Clone)]
struct PopulationSourceSnapshot {
    sources: Vec<PopulationSource>,
    download_sources: Vec<PopulationSource>,
    identity: [u8; 32],
}

impl PopulationSourceSnapshot {
    fn new(sources: Vec<PopulationSource>) -> Self {
        let sources: Vec<_> = sources
            .into_iter()
            .map(PopulationSource::migrate_legacy_worldpop)
            .collect();
        let download_sources = if let Ok(base_url) = std::env::var("RIDGECAST_WORLDPOP_MIRROR") {
            vec![PopulationSource::new(
                "RIDGECAST_WORLDPOP_MIRROR",
                base_url,
                PopulationSourceLayout::WorldPopDirectory,
                false,
            )]
        } else {
            sources.clone()
        };
        let identity = crate::engine::coverage_cache::stable_digest(&download_sources);
        Self {
            sources,
            download_sources,
            identity,
        }
    }
}

struct PopulationTileEntry {
    source_identity: [u8; 32],
    tile: Arc<PopulationTile>,
}

impl std::ops::Deref for PopulationTileEntry {
    type Target = PopulationTile;
    fn deref(&self) -> &Self::Target {
        &self.tile
    }
}

/// Retry deadlines for failed files, scoped to the source configuration and tile.
type FailedPopulationTiles = Arc<RwLock<lru::LruCache<([u8; 32], String), Instant>>>;

/// Manages downloading, caching, and querying of WorldPop population rasters.
///
/// Query methods use only tiles already in memory and never download; `fetch_tile_for_country`
/// downloads and must run on a worker. `data_revision` increases whenever the loaded set or
/// sources change, so dependents can invalidate cached results.
pub struct PopulationManager {
    cache_dir: PathBuf,
    sources: RwLock<PopulationSourceSnapshot>,
    tiles: Arc<RwLock<Vec<PopulationTileEntry>>>,
    data_revision: Arc<AtomicUsize>,
    in_flight_downloads: Arc<std::sync::Mutex<HashSet<String>>>,
    failed_tiles: FailedPopulationTiles,
}

impl PopulationManager {
    pub(crate) fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    pub(crate) fn country_path(&self, iso3: &str) -> PathBuf {
        self.cache_dir.join(format!(
            "{}_ppp_2020_UNadj_constrained.tif",
            iso3.to_ascii_lowercase()
        ))
    }

    /// Freeze the effective source list and share transfer claims, without
    /// inheriting an open TIFF decoder or cached chunks.
    pub(crate) fn fresh_reader(&self) -> Self {
        let mut reader = self.fork_for_site_scan();
        reader.tiles = Default::default();
        reader.data_revision = Default::default();
        reader
    }

    /// Publish the freshly reopened file for subsequent service studies.
    /// Existing study snapshots keep their original tile allocations.
    pub(crate) fn prepare_country(&self, iso3: &str) {
        let reader = self.fresh_reader();
        let Some(tile) = reader.fetch_tile_for_country(iso3) else {
            return;
        };
        let source_identity = reader.source_identity();
        if !crate::engine::download_tracker::current_task_active()
            || source_identity != self.source_identity()
        {
            return;
        }
        let mut tiles = self.tiles.write().unwrap_or_else(|e| e.into_inner());
        tiles.retain(|entry| entry.source_identity != source_identity || entry.id != tile.id);
        tiles.push(PopulationTileEntry {
            source_identity,
            tile,
        });
        self.data_revision.fetch_add(1, Ordering::Release);
    }

    pub fn new(cache_dir_override: Option<PathBuf>) -> Self {
        Self::with_sources(cache_dir_override, default_population_sources())
    }

    pub fn with_sources(
        cache_dir_override: Option<PathBuf>,
        sources: Vec<PopulationSource>,
    ) -> Self {
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("population")
        });
        std::fs::create_dir_all(&cache_dir).unwrap_or_default();

        Self {
            cache_dir,
            sources: RwLock::new(PopulationSourceSnapshot::new(sources)),
            tiles: Arc::new(RwLock::new(Vec::new())),
            data_revision: Arc::new(AtomicUsize::new(0)),
            in_flight_downloads: Arc::new(std::sync::Mutex::new(HashSet::new())),
            failed_tiles: Arc::new(RwLock::new(lru::LruCache::new(
                std::num::NonZeroUsize::new(1024).unwrap(),
            ))),
        }
    }

    pub fn sources(&self) -> Vec<PopulationSource> {
        self.sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .sources
            .clone()
    }

    pub fn source_identity(&self) -> [u8; 32] {
        self.sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity
    }

    /// Freeze sources while sharing the managed catalog under its immutable source identity.
    pub fn fork_for_site_scan(&self) -> Self {
        Self {
            cache_dir: self.cache_dir.clone(),
            sources: RwLock::new(
                self.sources
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
            ),
            tiles: self.tiles.clone(),
            data_revision: self.data_revision.clone(),
            in_flight_downloads: self.in_flight_downloads.clone(),
            failed_tiles: self.failed_tiles.clone(),
        }
    }

    pub fn update_sources(&self, sources: Vec<PopulationSource>) {
        *self.sources.write().unwrap_or_else(|e| e.into_inner()) =
            PopulationSourceSnapshot::new(sources);
        self.data_revision.fetch_add(1, Ordering::Release);
    }

    fn loaded_tiles_for_source(&self, identity: [u8; 32]) -> Vec<Arc<PopulationTile>> {
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|entry| entry.source_identity == identity)
            .map(|entry| entry.tile.clone())
            .collect()
    }

    pub fn loaded_tiles(&self) -> Vec<Arc<PopulationTile>> {
        self.loaded_tiles_for_source(
            self.sources
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .identity,
        )
    }

    /// Takes the first usable sample at each center, including zero, from the supplied raster snapshot.
    pub fn coverage_hex_populations(
        tiles: &[Arc<PopulationTile>],
        centers: &[(f64, f64)],
        hex_resolution_m: f64,
    ) -> Vec<Option<f64>> {
        let mut populations = vec![None; centers.len()];
        let area = 2.598076211353316 * hex_resolution_m.powi(2);
        for tile in tiles {
            tile.sample_hex_populations(centers, area, &mut populations);
        }
        populations
    }

    pub fn data_revision(&self) -> usize {
        self.data_revision.load(Ordering::Acquire)
    }

    /// True while a population raster is being downloaded or decoded.
    pub fn is_loading_data(&self) -> bool {
        !self
            .in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    /// True once at least one population raster is ready for point queries.
    pub fn has_loaded_data(&self) -> bool {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|entry| entry.source_identity == identity)
    }

    /// Metadata only: never decodes raster pixels or starts I/O on the UI thread.
    pub fn loaded_raster_bounds(&self) -> Vec<(String, RasterBounds)> {
        self.loaded_tiles()
            .iter()
            .map(|tile| {
                (
                    tile.iso3.clone(),
                    RasterBounds {
                        west: tile.min_lon,
                        south: tile.min_lat,
                        east: tile.max_lon,
                        north: tile.max_lat,
                    },
                )
            })
            .collect()
    }

    /// Worker-only synchronous disk restore for explicit task readiness; never downloads.
    /// Returns whether the country's tile is loaded afterwards.
    pub fn load_cached_country(&self, iso3: &str) -> bool {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        let country = iso3.to_ascii_lowercase();
        let id = format!("worldpop_{country}_2020_UNadj_constrained");
        if self
            .loaded_tiles_for_source(identity)
            .iter()
            .any(|t| t.id == id)
        {
            return true;
        }
        let path = self.country_path(&country);
        let Some(tile) = Self::load_tile_from_disk(&path, &iso3.to_ascii_uppercase(), &id) else {
            return false;
        };
        if let Ok(mut tiles) = self.tiles.write() {
            if !tiles
                .iter()
                .any(|t| t.source_identity == identity && t.id == id)
            {
                tiles.push(PopulationTileEntry {
                    source_identity: identity,
                    tile: Arc::new(tile),
                });
                self.data_revision.fetch_add(1, Ordering::Release);
            }
            true
        } else {
            false
        }
    }
    /// Preload any previously-downloaded population rasters from the cache directory.
    /// Spawns a rayon task and returns immediately; never downloads.
    pub fn preload_cached_tiles(self: &Arc<Self>) {
        let mgr = Arc::new(self.fork_for_site_scan());
        let identity = mgr
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        rayon::spawn(move || {
            if let Ok(entries) = std::fs::read_dir(&mgr.cache_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("tif") {
                        let file_stem = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if !file_stem.ends_with("_ppp_2020_UNadj_constrained") {
                            continue;
                        }
                        let iso3 = file_stem
                            .strip_suffix("_ppp_2020_UNadj_constrained")
                            .unwrap_or(&file_stem)
                            .to_ascii_uppercase();
                        let tile_id = format!(
                            "worldpop_{}_2020_UNadj_constrained",
                            iso3.to_ascii_lowercase()
                        );

                        {
                            let tiles = mgr.loaded_tiles_for_source(identity);
                            if tiles.iter().any(|t| t.id == tile_id) {
                                continue;
                            }
                        }

                        if let Some(tile) = Self::load_tile_from_disk(&path, &iso3, &tile_id) {
                            eprintln!("[Population] Background loaded {} into memory.", tile.id);
                            let mut tiles = mgr.tiles.write().unwrap_or_else(|e| e.into_inner());
                            if !tiles
                                .iter()
                                .any(|t| t.source_identity == identity && t.id == tile.id)
                            {
                                tiles.push(PopulationTileEntry {
                                    source_identity: identity,
                                    tile: Arc::new(tile),
                                });
                                mgr.data_revision.fetch_add(1, Ordering::Release);
                            }
                        }
                    }
                }
            }
        });
    }

    /// Returns a tile already decoded in memory without touching disk or
    /// starting a download. Safe for the UI thread.
    pub fn loaded_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<PopulationTile>> {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|entry| entry.source_identity == identity && entry.tile.contains(lat, lon))
            .map(|entry| entry.tile.clone())
    }

    /// Worker-only cached sampling without downloads. An overlapping NoData
    /// country rectangle must not hide a valid sample from another raster.
    pub fn population_density_at_point(&self, lat: f64, lon: f64) -> Option<f64> {
        let tiles = self.loaded_tiles();
        tiles
            .iter()
            .find_map(|tile| tile.population_density_at_point(lat, lon))
    }

    /// Calculate population density in people per km² within a circle around (lat, lon)
    /// if a cached or loaded tile covers the point. Returns `None` if no tile is loaded.
    pub fn population_density_in_circle(&self, lat: f64, lon: f64, radius_m: f64) -> Option<f64> {
        self.population_density_in_circle_cancellable(lat, lon, radius_m, &|| false)
    }

    pub(crate) fn population_density_in_circle_cancellable(
        &self,
        lat: f64,
        lon: f64,
        radius_m: f64,
        canceled: &dyn Fn() -> bool,
    ) -> Option<f64> {
        // Countries crossing the antimeridian can have nearly global COG
        // rectangles. NoData in one such raster must not hide another country.
        // Release the metadata lock before chunk reads so preloading can publish
        // tiles without making UI metadata queries wait behind file decoding.
        let tiles = self.loaded_tiles();
        tiles
            .iter()
            .take_while(|_| !canceled())
            .filter(|tile| tile.contains(lat, lon))
            .find_map(|tile| {
                tile.population_density_in_circle_cancellable(lat, lon, radius_m, canceled)
            })
    }

    /// Sum the population across all hex-cell centers, defaulting to 50 m hex resolution.
    pub fn sum_population_from_centers(&self, centers: &[(f64, f64)]) -> f64 {
        self.sum_population_from_centers_with_resolution(centers, 50.0)
    }

    /// Sum the population across all hex-cell centers, scaling each cell by the ratio
    /// of the hex area to the raster pixel area so estimates remain invariant to hex resolution.
    pub fn sum_population_from_centers_with_resolution(
        &self,
        centers: &[(f64, f64)],
        hex_resolution_m: f64,
    ) -> f64 {
        let tiles = self.loaded_tiles();
        let mut total: f64 = 0.0;
        for tile in tiles.iter() {
            total += tile.sum_centers_scaled(centers, Some(hex_resolution_m));
        }
        total
    }

    /// Sum the population across area-weighted geographic samples (such as ray propagation points).
    pub fn sum_population_from_area_weighted_samples(&self, samples: &[(f64, f64, f64)]) -> f64 {
        let tiles = self.loaded_tiles();
        let mut total: f64 = 0.0;
        for tile in tiles.iter() {
            total += tile.sum_area_weighted_samples(samples);
        }
        total
    }

    /// Check if any tile covers this point (without downloading).
    pub fn has_data_for_point(&self, lat: f64, lon: f64) -> bool {
        self.loaded_tile_for_point(lat, lon).is_some()
    }

    /// Clear a failed-tile marker so the user can retry.
    pub fn clear_failed(&self, tile_id: &str) {
        let identity = self
            .sources
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .identity;
        self.failed_tiles
            .write()
            .unwrap()
            .pop(&(identity, tile_id.to_owned()));
    }
}

#[cfg(test)]
mod city_tests;

#[cfg(test)]
mod tests;
