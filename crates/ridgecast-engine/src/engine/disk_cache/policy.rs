//! Cache categories, budgets and byte formatting.

pub(super) const BYTES_PER_MB: u64 = 1024 * 1024;

/// Smallest cap a user (or an edited config file) may impose. Below this even
/// a single terrain tile would be evicted the moment it landed, turning the
/// cache into a download loop.
pub const MIN_LIMIT_MB: u64 = 64;
/// Upper bound, purely to keep a mistyped value from becoming meaningless.
pub const MAX_LIMIT_MB: u64 = 4 * 1024 * 1024;

/// Category of cached geodata. Each maps onto the directories one subsystem
/// downloads into, and each can carry its own cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum CacheCategory {
    MapTiles,
    Terrain,
    LandCover,
    Population,
    /// Resolved LiDAR catalogs and derived DSM/DTM surface tiles.
    LidarSurfaces,
    /// Raw LiDAR point-cloud tiles exactly as the provider served them.
    ///
    /// Tracked apart from the surfaces built out of them because the two behave
    /// nothing alike. Point clouds are the largest thing downloaded, are shared
    /// by every surface that overlaps them, and are the expensive item to
    /// re-fetch; surfaces are small, cheap to rebuild from cached clouds, and
    /// numerous. Capping them together would let a burst of surfaces evict the
    /// clouds that make the next surface cheap.
    PointClouds,
    /// Completed per-node propagation grids.
    Coverage,
    /// Completed network link solves, independent of coverage grids.
    Links,
}

impl CacheCategory {
    pub const ALL: [Self; 8] = [
        Self::MapTiles,
        Self::Terrain,
        Self::LandCover,
        Self::Population,
        Self::LidarSurfaces,
        Self::PointClouds,
        Self::Coverage,
        Self::Links,
    ];

    /// Length of every per-category array below. Derived from `ALL` so adding a
    /// category widens them all instead of panicking on the new index.
    pub const COUNT: usize = Self::ALL.len();

    pub fn label(self) -> &'static str {
        match self {
            Self::MapTiles => "Map tiles",
            Self::Terrain => "Terrain",
            Self::LandCover => "Land cover",
            Self::Population => "Population",
            Self::LidarSurfaces => "LiDAR surfaces",
            Self::PointClouds => "Point clouds",
            Self::Coverage => "Coverage",
            Self::Links => "Links",
        }
    }

    /// One line explaining what the category holds and what deleting it costs.
    pub fn description(self) -> &'static str {
        match self {
            Self::Links => {
                "Completed network link results. Recalculates when settings or source data change; clearing keeps saved networks intact."
            }
            Self::Coverage => {
                "Completed radio coverage grids. Recalculates when inputs change or cached results are removed."
            }
            Self::MapTiles => {
                "Base map imagery and regional water polygons. Re-downloads as you pan."
            }
            Self::Terrain => "Bare-earth elevation tiles used by every calculation.",
            Self::LandCover => {
                "NLCD land-cover tiles and registered categorical crop copies used for clutter classification."
            }
            Self::Population => "WorldPop rasters behind the coverage population readout.",
            Self::LidarSurfaces => {
                "Cropped DSM/DTM surfaces and resolved acquisition lists. Cheap to rebuild while the point clouds they came from are still cached."
            }
            Self::PointClouds => {
                "Raw LiDAR tiles as downloaded. The largest and slowest item to re-fetch, and shared by every surface covering the same ground."
            }
        }
    }

    /// Slot in the per-category arrays (`CacheUsage`, `CacheDirectories`, `Pending::clear`).
    /// Must stay in step with the order of `ALL`.
    pub(super) fn index(self) -> usize {
        match self {
            Self::MapTiles => 0,
            Self::Terrain => 1,
            Self::LandCover => 2,
            Self::Population => 3,
            Self::LidarSurfaces => 4,
            Self::PointClouds => 5,
            Self::Coverage => 6,
            Self::Links => 7,
        }
    }
}

/// User-selected disk caps, in megabytes. `None` means "no cap".
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct CacheBudgets {
    /// Legacy overall cap retained only to read existing configuration files.
    ///
    /// Eviction is category-local: a global cap would let one cache evict
    /// unrelated data from another category.
    #[serde(default)]
    pub total_limit_mb: Option<u64>,
    pub map_tiles_limit_mb: Option<u64>,
    pub terrain_limit_mb: Option<u64>,
    pub land_cover_limit_mb: Option<u64>,
    pub population_limit_mb: Option<u64>,
    pub lidar_surfaces_limit_mb: Option<u64>,
    /// Absent from configurations written before point clouds were cached, and
    /// defaults to no cap so an upgrade does not silently start evicting them.
    pub point_clouds_limit_mb: Option<u64>,
    pub coverage_limit_mb: Option<u64>,
    pub links_limit_mb: Option<u64>,
}

impl CacheBudgets {
    pub fn category_limit_mb(&self, category: CacheCategory) -> Option<u64> {
        match category {
            CacheCategory::MapTiles => self.map_tiles_limit_mb,
            CacheCategory::Terrain => self.terrain_limit_mb,
            CacheCategory::LandCover => self.land_cover_limit_mb,
            CacheCategory::Population => self.population_limit_mb,
            CacheCategory::LidarSurfaces => self.lidar_surfaces_limit_mb,
            CacheCategory::PointClouds => self.point_clouds_limit_mb,
            CacheCategory::Coverage => self.coverage_limit_mb,
            CacheCategory::Links => self.links_limit_mb,
        }
    }

    pub fn set_category_limit_mb(&mut self, category: CacheCategory, limit_mb: Option<u64>) {
        let field = match category {
            CacheCategory::MapTiles => &mut self.map_tiles_limit_mb,
            CacheCategory::Terrain => &mut self.terrain_limit_mb,
            CacheCategory::LandCover => &mut self.land_cover_limit_mb,
            CacheCategory::Population => &mut self.population_limit_mb,
            CacheCategory::LidarSurfaces => &mut self.lidar_surfaces_limit_mb,
            CacheCategory::PointClouds => &mut self.point_clouds_limit_mb,
            CacheCategory::Coverage => &mut self.coverage_limit_mb,
            CacheCategory::Links => &mut self.links_limit_mb,
        };
        *field = limit_mb;
    }

    /// Whether any category cap is set. Gates every eviction trigger, so with no caps the
    /// maintenance thread never walks the cache. The legacy total cap is never enforced, so it
    /// does not count.
    pub fn any_limit(&self) -> bool {
        CacheCategory::ALL
            .iter()
            .any(|category| self.category_limit_mb(*category).is_some())
    }

    /// Clamps each cap to `MIN_LIMIT_MB..=MAX_LIMIT_MB`, drops the legacy total cap, and strips
    /// any population cap (population is never evicted; see docs/data-and-caching.md,
    /// "Cache categories and budgets"). Applied on every load and edit.
    pub fn normalized(mut self) -> Self {
        let clamp = |limit: Option<u64>| limit.map(|mb| mb.clamp(MIN_LIMIT_MB, MAX_LIMIT_MB));
        self.total_limit_mb = None;
        for category in CacheCategory::ALL {
            let limit = (category != CacheCategory::Population)
                .then(|| clamp(self.category_limit_mb(category)))
                .flatten();
            self.set_category_limit_mb(category, limit);
        }
        self
    }

    /// The caps applied when the user has never configured any.
    ///
    /// `Default` is every field `None`, which reads as "no cap" and leaves the
    /// eviction worker permanently asleep -- `any_limit` gates all three of its
    /// triggers. That is the correct meaning for a *field* missing from a
    /// configuration the user wrote, since an upgrade must not start deleting
    /// data behind their back. It is the wrong meaning for the absence of any
    /// configuration at all: nothing was chosen, so nothing was ever enforced,
    /// and a cache that only grows is not a defensible default. One real
    /// install reached 164 GB that way.
    ///
    /// Only used when no configuration file exists. Once one does, it is
    /// honoured exactly as written, absent fields included.
    pub fn suggested() -> Self {
        let mut budgets = Self::default();
        for category in CacheCategory::ALL {
            budgets.set_category_limit_mb(category, Some(suggested_limit_mb(category)));
        }
        budgets.normalized()
    }
}

/// Starting value when the user first enables a cap, chosen to be comfortably
/// larger than a typical working area for that category.
pub fn suggested_limit_mb(category: CacheCategory) -> u64 {
    match category {
        CacheCategory::Coverage => 1024,
        CacheCategory::Links => 256,
        CacheCategory::MapTiles => 2 * 1024,
        // A single 1° 3DEP S3 tile is ~400 MB.
        CacheCategory::Terrain => 20 * 1024,
        CacheCategory::LandCover => 4 * 1024,
        // Never applied: population is never evicted, and `normalized` strips any population
        // cap. Kept so the match covers every category.
        CacheCategory::Population => 4 * 1024,
        // High-resolution paired DSM/DTM tiles are intentionally reusable.
        CacheCategory::LidarSurfaces => 16 * 1024,
        // A single suburban neighbourhood pulls a few hundred MB of raw tiles,
        // and they are the one thing worth keeping: every surface overlapping
        // them is built without touching the network again.
        CacheCategory::PointClouds => 16 * 1024,
    }
}

/// Shared formatting so the settings readout and the sweep reports agree.
pub fn format_bytes(bytes: u64) -> String {
    const GB: f64 = (1024 * 1024 * 1024) as f64;
    const MB: f64 = (1024 * 1024) as f64;
    let bytes = bytes as f64;
    if bytes >= GB {
        format!("{:.2} GB", bytes / GB)
    } else if bytes >= MB {
        format!("{:.0} MB", bytes / MB)
    } else {
        format!("{:.0} KB", bytes / 1024.0)
    }
}
