//! Category directory layout and usage snapshots.

use super::policy::CacheCategory;
use std::path::{Path, PathBuf};

/// Where each category's files live, and which directory names identify them.
///
/// Category roots can coincide: a user-selected cache root puts map tiles and
/// terrain in the same folder (see `CacheLayout::resolve`). Naming the provider
/// directories each category writes keeps the sets disjoint, so usage is never
/// double counted and a terrain cap can never delete a map tile.
///
/// A name is matched against every directory on the way down, not against one
/// fixed position under the root. Layouts have moved: a custom root once held
/// `3dep/` directly beneath it and at another point held `terrain/3dep/`, and a
/// scan anchored to either one measured none of the other's bytes and could
/// evict none of them. On one real cache that left 26 GB of elevation tiles
/// outside every cap -- one directory deeper than the scan looked -- while the
/// settings window cheerfully reported the cache as small.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CacheDirectories {
    pub(super) roots: [Vec<PathBuf>; CacheCategory::COUNT],
}

/// Per-provider subdirectory names, mirroring `map::tiles::MapManager::new`.
///
/// These hold a content-addressed HTTP cache written by Walkers, which we
/// cannot hook on read, so map tiles rank by write time rather than by use.
/// Removing a cached body is still safe: the reader treats an unreadable entry
/// as a miss and re-downloads the tile.
const MAP_TILE_SUBDIRECTORIES: [&str; 5] = [
    "map_tiles",
    "road",
    "topographic",
    "satellite",
    "water_vector",
];
/// Mirrors the terrain providers' `cache_dir.join(..)` calls. `terrain` itself
/// is listed because a custom root also accumulated loose `.hgt` tiles directly
/// inside it, beneath no provider directory at all.
const TERRAIN_SUBDIRECTORIES: [&str; 7] = [
    "terrain",
    "3dep",
    "3dep13",
    "3dep13_overview",
    "gedtm30",
    "glo30",
    "legacy_hgt",
];
/// Derived LiDAR products, named individually so the raw point-cloud store next
/// to them stays a category of its own.
const LIDAR_SURFACE_SUBDIRECTORIES: [&str; 2] = ["catalog", "surfaces"];
/// Mirrors `engine::lidar::cache::Store::Tiles`.
const POINT_CLOUD_SUBDIRECTORIES: [&str; 1] = ["tiles"];

/// Directory names that mark a category, or an empty slice when the category
/// owns everything beneath its root.
fn subdirectories(category: CacheCategory) -> &'static [&'static str] {
    match category {
        CacheCategory::MapTiles => &MAP_TILE_SUBDIRECTORIES,
        CacheCategory::Terrain => &TERRAIN_SUBDIRECTORIES,
        // Land cover has no per-provider split: the whole directory is
        // downloaded NLCD tiles. Population is WorldPop country rasters.
        CacheCategory::LandCover
        | CacheCategory::Population
        | CacheCategory::Coverage
        | CacheCategory::Links => &[],
        // The LiDAR stores share one root but are budgeted apart, so each names
        // the subdirectories it owns; see `engine::lidar::cache`.
        CacheCategory::LidarSurfaces => &LIDAR_SURFACE_SUBDIRECTORIES,
        CacheCategory::PointClouds => &POINT_CLOUD_SUBDIRECTORIES,
    }
}

impl CacheDirectories {
    /// Builds the layout from the five configured roots. Surfaces and point clouds share the
    /// `lidar` root (split by subdirectory name). Coverage and links are not configurable: they
    /// live in `coverage` and `links` folders next to the `lidar` root.
    pub fn from_roots(
        map_tiles: &Path,
        terrain: &Path,
        land_cover: &Path,
        population: &Path,
        lidar: &Path,
    ) -> Self {
        Self {
            roots: [
                vec![map_tiles.to_path_buf()],
                vec![terrain.to_path_buf()],
                vec![land_cover.to_path_buf()],
                vec![population.to_path_buf()],
                vec![lidar.to_path_buf()],
                vec![lidar.to_path_buf()],
                vec![lidar.parent().unwrap_or(lidar).join("coverage")],
                vec![lidar.parent().unwrap_or(lidar).join("links")],
            ],
        }
    }

    pub fn of(&self, category: CacheCategory) -> &[PathBuf] {
        &self.roots[category.index()]
    }

    /// The outermost roots, each listed once: everything a sweep must walk,
    /// and nothing twice.
    ///
    /// Roots both coincide and nest under a custom cache directory -- map tiles
    /// and terrain take the root itself, while land cover and population sit in
    /// folders inside it. Walking each root separately visited those folders
    /// twice and counted every byte in them twice; population read as 7.5 GB
    /// when it held 3.7 GB. A file is classified from its path, so the
    /// enclosing walk already covers the ones it contains.
    pub(super) fn distinct_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in self.roots.iter().flatten() {
            if roots.iter().any(|kept| root.starts_with(kept)) {
                continue;
            }
            roots.retain(|kept| !kept.starts_with(root));
            roots.push(root.clone());
        }
        roots
    }

    /// The category `path` belongs to, or `None` when nothing claims it.
    ///
    /// `None` is not a bug to be papered over: a cache root can hold data this
    /// module has no business deleting -- the amateur license database, saved
    /// node sources -- so unclaimed bytes are measured and reported but never
    /// swept. Guessing would eventually delete something expensive that no
    /// download can bring back.
    pub(super) fn category_of(&self, path: &Path) -> Option<CacheCategory> {
        // Named directories are considered before whole-root claims. A category
        // that owns everything under its root would otherwise swallow a more
        // specific one whenever the two roots coincide, which is exactly what a
        // custom cache directory arranges.
        for named in [true, false] {
            for category in CacheCategory::ALL {
                let names = subdirectories(category);
                if names.is_empty() == named {
                    continue;
                }
                for root in self.of(category) {
                    let Ok(relative) = path.strip_prefix(root) else {
                        continue;
                    };
                    if names.is_empty() {
                        return Some(category);
                    }
                    // The file's own name is not a directory, so it cannot
                    // claim the file for a category.
                    let directories = relative.components().count().saturating_sub(1);
                    if relative
                        .components()
                        .take(directories)
                        .filter_map(|component| component.as_os_str().to_str())
                        .any(|name| names.contains(&name))
                    {
                        return Some(category);
                    }
                }
            }
        }
        None
    }

    pub(super) fn is_empty(&self) -> bool {
        self.roots.iter().all(|dirs| dirs.is_empty())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CategoryUsage {
    pub bytes: u64,
    pub files: usize,
}

/// The last measured on-disk usage. Published by the maintenance thread and
/// read by the settings window; never computed on the UI thread.
#[derive(Clone, Copy, Debug, Default)]
pub struct CacheUsage {
    pub(super) categories: [CategoryUsage; CacheCategory::COUNT],
    /// Files inside a cache root that no category claims.
    ///
    /// Reported so the figure in the settings window matches what the folder
    /// actually weighs. Never evicted: see `CacheDirectories::category_of`.
    pub unclaimed: CategoryUsage,
    /// Unix seconds at which the measurement was taken.
    pub measured_at_secs: u64,
}

impl CacheUsage {
    pub fn of(&self, category: CacheCategory) -> CategoryUsage {
        self.categories[category.index()]
    }

    pub fn total_bytes(&self) -> u64 {
        self.categories.iter().map(|usage| usage.bytes).sum()
    }

    pub fn total_files(&self) -> usize {
        self.categories.iter().map(|usage| usage.files).sum()
    }
}
