//! Land Cover Data Manager (NLCD Edition - Pure Rust)
//!
//! This module provides the `LandCoverManager` which handles downloading, caching,
//! and querying National Land Cover Database (NLCD) 30m tiles.
//!
//! ## Data Source
//! MRLC Annual NLCD — 30m resolution, 20+ land cover classes.
//! Data is dynamically subsetted into 1x1 degree tiles via OGC Web Map Service (WMS)
//! and reprojected on-the-fly to WGS84 (EPSG:4326) for easy local coordinate mapping.
//!
//! ## Implementation Note
//! This implementation utilizes pure Rust for TIFF decoding, bypassing the need for GDAL
//! and complex C-bindings. Because WMS tiles are requested as 1x1 degree blocks,
//! the ~13MB rasters are loaded entirely into memory as flat arrays for zero-overhead,
//! lock-free pixel lookups.

use crate::engine::terrain::RasterBounds;
use directories::ProjectDirs;
use lru::LruCache;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

/// The NLCD classification system for land cover.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum LandCoverClass {
    NoData = 0,
    OpenWater = 11,
    PerennialIceSnow = 12,
    DevelopedOpenSpace = 21,
    DevelopedLowIntensity = 22,
    DevelopedMediumIntensity = 23,
    DevelopedHighIntensity = 24,
    BarrenLand = 31,
    DeciduousForest = 41,
    EvergreenForest = 42,
    MixedForest = 43,
    DwarfScrub = 51,
    ShrubScrub = 52,
    GrasslandHerbaceous = 71,
    SedgeHerbaceous = 72,
    Lichens = 73,
    Moss = 74,
    PastureHay = 81,
    CultivatedCrops = 82,
    WoodyWetlands = 90,
    EmergentHerbaceousWetlands = 95,
}

impl LandCoverClass {
    /// Convert a raw u8 pixel value to a LandCoverClass.
    pub fn from_value(v: u8) -> Self {
        match v {
            11 => Self::OpenWater,
            12 => Self::PerennialIceSnow,
            21 => Self::DevelopedOpenSpace,
            22 => Self::DevelopedLowIntensity,
            23 => Self::DevelopedMediumIntensity,
            24 => Self::DevelopedHighIntensity,
            31 => Self::BarrenLand,
            41 => Self::DeciduousForest,
            42 => Self::EvergreenForest,
            43 => Self::MixedForest,
            51 => Self::DwarfScrub,
            52 => Self::ShrubScrub,
            71 => Self::GrasslandHerbaceous,
            72 => Self::SedgeHerbaceous,
            73 => Self::Lichens,
            74 => Self::Moss,
            81 => Self::PastureHay,
            82 => Self::CultivatedCrops,
            90 => Self::WoodyWetlands,
            95 => Self::EmergentHerbaceousWetlands,
            _ => Self::NoData,
        }
    }

    /// Human-readable label for the class.
    pub fn label(&self) -> &'static str {
        match self {
            Self::NoData => "No Data",
            Self::OpenWater => "Open Water",
            Self::PerennialIceSnow => "Ice/Snow",
            Self::DevelopedOpenSpace => "Developed, Open Space",
            Self::DevelopedLowIntensity => "Developed, Low Intensity",
            Self::DevelopedMediumIntensity => "Developed, Medium Intensity",
            Self::DevelopedHighIntensity => "Developed, High Intensity",
            Self::BarrenLand => "Barren Land",
            Self::DeciduousForest => "Deciduous Forest",
            Self::EvergreenForest => "Evergreen Forest",
            Self::MixedForest => "Mixed Forest",
            Self::DwarfScrub => "Dwarf Scrub",
            Self::ShrubScrub => "Shrub/Scrub",
            Self::GrasslandHerbaceous => "Grassland",
            Self::SedgeHerbaceous => "Sedge",
            Self::Lichens => "Lichens",
            Self::Moss => "Moss",
            Self::PastureHay => "Pasture/Hay",
            Self::CultivatedCrops => "Cultivated Crops",
            Self::WoodyWetlands => "Woody Wetlands",
            Self::EmergentHerbaceousWetlands => "Emergent Wetlands",
        }
    }

    /// Standard NLCD Display colors for map overlays (RGBA).
    pub fn color(&self) -> [u8; 4] {
        match self {
            Self::NoData => [0, 0, 0, 0],
            Self::OpenWater => [70, 107, 159, 150],
            Self::PerennialIceSnow => [209, 222, 248, 150],
            Self::DevelopedOpenSpace => [222, 197, 197, 150],
            Self::DevelopedLowIntensity => [217, 146, 130, 150],
            Self::DevelopedMediumIntensity => [235, 0, 0, 150],
            Self::DevelopedHighIntensity => [171, 0, 0, 180],
            Self::BarrenLand => [179, 172, 159, 150],
            Self::DeciduousForest => [104, 171, 95, 160],
            Self::EvergreenForest => [28, 95, 44, 160],
            Self::MixedForest => [181, 197, 143, 160],
            Self::DwarfScrub => [175, 150, 60, 150],
            Self::ShrubScrub => [204, 184, 121, 150],
            Self::GrasslandHerbaceous => [223, 223, 194, 150],
            Self::SedgeHerbaceous => [209, 209, 130, 150],
            Self::Lichens => [163, 204, 81, 150],
            Self::Moss => [130, 186, 158, 150],
            Self::PastureHay => [220, 217, 57, 150],
            Self::CultivatedCrops => [171, 108, 40, 150],
            Self::WoodyWetlands => [184, 217, 235, 150],
            Self::EmergentHerbaceousWetlands => [108, 159, 184, 150],
        }
    }

    /// Estimated clutter height in meters (Optimized for LoRa/UHF).
    pub fn default_clutter_height(&self) -> f64 {
        match self {
            Self::OpenWater | Self::PerennialIceSnow => 0.0,
            Self::DevelopedOpenSpace => 4.0,
            Self::DevelopedLowIntensity => 7.0,
            Self::DevelopedMediumIntensity => 10.0,
            Self::DevelopedHighIntensity => 20.0,
            Self::BarrenLand => 0.5,
            Self::DeciduousForest => 20.0,
            Self::EvergreenForest => 25.0,
            Self::MixedForest => 22.0,
            Self::DwarfScrub => 1.0,
            Self::ShrubScrub => 3.0,
            Self::GrasslandHerbaceous | Self::SedgeHerbaceous | Self::Lichens | Self::Moss => 0.5,
            Self::PastureHay => 0.5,
            Self::CultivatedCrops => 2.0,
            Self::WoodyWetlands => 15.0,
            Self::EmergentHerbaceousWetlands => 1.5,
            Self::NoData => 0.0,
        }
    }

    /// Estimated clutter density in percent (0 - 100).
    pub fn default_clutter_density(&self) -> f64 {
        match self {
            Self::OpenWater | Self::PerennialIceSnow | Self::BarrenLand => 0.0,
            Self::DevelopedOpenSpace => 15.0,
            Self::DevelopedLowIntensity => 35.0,
            Self::DevelopedMediumIntensity => 70.0,
            Self::DevelopedHighIntensity => 95.0,
            Self::DeciduousForest => 60.0,
            Self::EvergreenForest => 85.0,
            Self::MixedForest => 75.0,
            Self::DwarfScrub => 5.0,
            Self::ShrubScrub => 20.0,
            Self::GrasslandHerbaceous | Self::SedgeHerbaceous | Self::Lichens | Self::Moss => 0.0,
            Self::PastureHay => 0.0,
            Self::CultivatedCrops => 15.0,
            Self::WoodyWetlands => 65.0,
            Self::EmergentHerbaceousWetlands => 10.0,
            Self::NoData => 0.0,
        }
    }

    /// Attenuation rate in dB/meter for signals propagating through the clutter.
    pub fn attenuation_rate_db_per_m(&self) -> f64 {
        match self {
            Self::DeciduousForest
            | Self::EvergreenForest
            | Self::MixedForest
            | Self::WoodyWetlands => 1.0,
            Self::CultivatedCrops | Self::ShrubScrub => 0.5,
            Self::DevelopedOpenSpace | Self::DevelopedLowIntensity => 0.5,
            Self::DevelopedMediumIntensity | Self::DevelopedHighIntensity => 1.5,
            _ => 0.0,
        }
    }

    /// All classes in order, for iteration in UI.
    pub fn all() -> &'static [LandCoverClass] {
        &[
            Self::OpenWater,
            Self::PerennialIceSnow,
            Self::DevelopedOpenSpace,
            Self::DevelopedLowIntensity,
            Self::DevelopedMediumIntensity,
            Self::DevelopedHighIntensity,
            Self::BarrenLand,
            Self::DeciduousForest,
            Self::EvergreenForest,
            Self::MixedForest,
            Self::DwarfScrub,
            Self::ShrubScrub,
            Self::GrasslandHerbaceous,
            Self::SedgeHerbaceous,
            Self::Lichens,
            Self::Moss,
            Self::PastureHay,
            Self::CultivatedCrops,
            Self::WoodyWetlands,
            Self::EmergentHerbaceousWetlands,
        ]
    }
}

/// User-editable configuration for clutter heights per land cover class.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LandCoverConfig {
    pub clutter_heights: HashMap<u8, f64>,
    pub clutter_densities: HashMap<u8, f64>,
    pub enabled: bool,
    #[serde(default)]
    pub worldcover_sources: Vec<crate::engine::local_raster::LocalRasterSource>,
}

impl Default for LandCoverConfig {
    fn default() -> Self {
        let mut heights = HashMap::new();
        let mut densities = HashMap::new();
        for class in LandCoverClass::all() {
            heights.insert(*class as u8, class.default_clutter_height());
            densities.insert(*class as u8, class.default_clutter_density());
        }
        Self {
            clutter_heights: heights,
            clutter_densities: densities,
            enabled: true,
            worldcover_sources: Vec::new(),
        }
    }
}

impl LandCoverConfig {
    /// Worker-only manifest input, bounded before allocation and parsing.
    pub fn load_local_sources_manifest(path: &std::path::Path) -> Result<Self, String> {
        use std::io::Read;
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1)
            .read_to_end(&mut bytes)
            .map_err(|e| e.to_string())?;
        if bytes.len() > 1024 * 1024 {
            return Err("Local categorical source manifest exceeds 1 MiB.".into());
        }
        let config: Self = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        if config.worldcover_sources.len() > crate::engine::local_raster::MAX_SOURCES {
            return Err("Local categorical source manifest exceeds 16 rasters.".into());
        }
        Ok(config)
    }
    /// Maps a raw pixel value to a class. Unrecognized nonzero values (for example from an
    /// unremapped palette) fall into coarse developed/forest buckets by value range rather than
    /// reading as bare ground; zero stays `NoData`.
    pub fn effective_class(class_value: u8) -> LandCoverClass {
        let mapped = LandCoverClass::from_value(class_value);
        if mapped == LandCoverClass::NoData && class_value != 0 {
            return match class_value {
                1..=63 => LandCoverClass::DevelopedOpenSpace,
                64..=127 => LandCoverClass::DeciduousForest,
                128..=191 => LandCoverClass::MixedForest,
                _ => LandCoverClass::DevelopedHighIntensity,
            };
        }
        mapped
    }

    /// Clutter height in meters for a raw class value: the user override if present, else the
    /// class default; 0 when clutter is disabled.
    pub fn clutter_height(&self, class_value: u8) -> f64 {
        if !self.enabled {
            return 0.0;
        }

        self.clutter_heights
            .get(&class_value)
            .copied()
            .unwrap_or_else(|| Self::effective_class(class_value).default_clutter_height())
    }

    /// Clutter density in percent (0-100), with the same override/default/disabled rules as
    /// `clutter_height`.
    pub fn clutter_density(&self, class_value: u8) -> f64 {
        if !self.enabled {
            return 0.0;
        }

        self.clutter_densities
            .get(&class_value)
            .copied()
            .unwrap_or_else(|| Self::effective_class(class_value).default_clutter_density())
    }

    /// Effective attenuation in dB per meter of clutter: the material rate scaled by density.
    pub fn clutter_attenuation_rate(&self, class_value: u8) -> f64 {
        self.clutter_base_attenuation_rate(class_value)
            * (self.clutter_density(class_value) / 100.0)
    }

    /// Specific attenuation of this class's material at full density.
    ///
    /// Separated from [`Self::clutter_attenuation_rate`] because the two factors
    /// have different best sources. The material rate is a property of what the
    /// clutter *is*, which land cover is authoritative about; the density is how
    /// much of it there is, which LiDAR can measure directly where it exists.
    /// A caller holding a measured density combines it with this instead.
    pub fn clutter_base_attenuation_rate(&self, class_value: u8) -> f64 {
        if !self.enabled {
            return 0.0;
        }

        Self::effective_class(class_value).attenuation_rate_db_per_m()
    }
}

/// Reference RGB for each NLCD legend entry, paired with the class value we
/// store for it.
///
/// The MRLC WMS endpoint does not serve raw class codes: GeoServer renders the
/// layer into a palette image whose indices are a *compacted* 1..21 sequence,
/// so a pixel holding 10 means "Evergreen Forest" (NLCD 42), not "unknown".
/// Decoded pixels are matched back through the file's ColorMap against this
/// table to recover the real class value. A genuine NLCD raster, whose palette
/// index already equals the class code, matches to itself and is unaffected.
const NLCD_LEGEND_COLORS: &[([u8; 3], u8)] = &[
    ([70, 107, 159], 11),
    ([209, 222, 248], 12),
    ([222, 197, 197], 21),
    ([217, 146, 130], 22),
    ([235, 0, 0], 23),
    ([171, 0, 0], 24),
    ([179, 172, 159], 31),
    // NLCD 32 (Unconsolidated Shore) has no entry of its own; barren land is
    // the closest match for clutter purposes.
    ([249, 249, 249], 31),
    ([104, 171, 95], 41),
    ([28, 95, 44], 42),
    ([181, 197, 143], 43),
    ([166, 140, 48], 51),
    ([204, 184, 121], 52),
    ([223, 223, 194], 71),
    ([209, 209, 130], 72),
    ([163, 204, 81], 73),
    ([130, 186, 158], 74),
    ([220, 217, 57], 81),
    ([171, 108, 40], 82),
    ([184, 217, 235], 90),
    ([108, 159, 184], 95),
];

/// Squared RGB distance within which a palette entry is accepted as a legend
/// match. GeoServer's rendered colors drift a few units from the published
/// legend, while unrelated colors (white backgrounds, unused slots) sit far
/// outside this radius and correctly resolve to NoData.
const NLCD_COLOR_MATCH_TOLERANCE: i32 = 40 * 40;

/// Number of *distinct* classes a palette must resolve before we trust it. A
/// file with an unrelated colormap would otherwise be remapped to mostly
/// NoData, which is worse than leaving its values alone. Counting distinct
/// classes rather than matched slots keeps a palette that merely grazes a few
/// near-gray legend colors from qualifying.
const MIN_RECOVERED_PALETTE_CLASSES: usize = 8;

/// NLCD class value of the closest legend color within `NLCD_COLOR_MATCH_TOLERANCE`, or `None`.
fn nearest_nlcd_class(rgb: [u8; 3]) -> Option<u8> {
    NLCD_LEGEND_COLORS
        .iter()
        .map(|(color, class)| {
            let distance: i32 = (0..3)
                .map(|channel| {
                    let delta = color[channel] as i32 - rgb[channel] as i32;
                    delta * delta
                })
                .sum();
            (distance, *class)
        })
        .filter(|(distance, _)| *distance <= NLCD_COLOR_MATCH_TOLERANCE)
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, class)| class)
}

/// Metadata and fully decoded pixel array for an NLCD 1x1 degree tile.
pub struct LandCoverTile {
    pub id: String, // e.g., "nlcd_n47_w123"
    pub min_lon: f64,
    pub min_lat: f64,
    pub max_lon: f64,
    pub max_lat: f64,
    pub width: u32,
    pub height: u32,
    /// The fully uncompressed raster data.
    /// A 30m 1x1 degree tile is ~13MB, making in-memory lookups instantaneous.
    pub data: Vec<u8>,
}

impl LandCoverTile {
    /// Inclusive bounds test in WGS84 degrees.
    pub fn contains(&self, lat: f64, lon: f64) -> bool {
        lat >= self.min_lat && lat <= self.max_lat && lon >= self.min_lon && lon <= self.max_lon
    }

    /// Raw class value of the cell containing the point; 0 (NoData) outside the tile.
    pub fn get_pixel(&self, lat: f64, lon: f64) -> u8 {
        if !self.contains(lat, lon) || self.data.is_empty() {
            return 0;
        }

        // Percentage mapping across the bounding box.
        // Assuming WGS84 native bounding box and north-up raster orientation.
        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat); // Y is top-down

        let col = (x_pct * self.width as f64).floor() as u32;
        let row = (y_pct * self.height as f64).floor() as u32;

        // Clamp to prevent out-of-bounds indexing at exact edges
        let safe_col = col.min(self.width.saturating_sub(1));
        let safe_row = row.min(self.height.saturating_sub(1));

        let idx = (safe_row * self.width + safe_col) as usize;

        if idx < self.data.len() {
            self.data[idx]
        } else {
            0
        }
    }

    /// Computes the fractional water coverage [0.0, 1.0] at a given geographic point
    /// using bilinear interpolation of the surrounding cells. Returns None if the point
    /// is outside the tile or if all surrounding cells contain NoData.
    pub fn water_coverage(&self, lat: f64, lon: f64) -> Option<f64> {
        if !self.contains(lat, lon) || self.data.is_empty() || self.width == 0 || self.height == 0 {
            return None;
        }

        let x_pct = (lon - self.min_lon) / (self.max_lon - self.min_lon);
        let y_pct = (self.max_lat - lat) / (self.max_lat - self.min_lat);

        // Clamp the coordinate before finding neighbours; clamping just the
        // lower index incorrectly blends the next cell into the outer edge.
        let continuous_x = (x_pct * self.width as f64 - 0.5).clamp(0.0, self.width as f64 - 1.0);
        let continuous_y = (y_pct * self.height as f64 - 0.5).clamp(0.0, self.height as f64 - 1.0);

        let col0 = (continuous_x.floor() as i64).clamp(0, self.width as i64 - 1) as usize;
        let col1 = (col0 + 1).min(self.width as usize - 1);
        let row0 = (continuous_y.floor() as i64).clamp(0, self.height as i64 - 1) as usize;
        let row1 = (row0 + 1).min(self.height as usize - 1);

        let fx = (continuous_x - continuous_x.floor()).clamp(0.0, 1.0);
        let fy = (continuous_y - continuous_y.floor()).clamp(0.0, 1.0);

        let get = |r: usize, c: usize| -> Option<f64> {
            let idx = r * self.width as usize + c;
            let val = self.data.get(idx).copied()?;
            if val == 0 {
                None
            } else if LandCoverClass::from_value(val) == LandCoverClass::OpenWater {
                Some(1.0)
            } else {
                Some(0.0)
            }
        };

        let c00 = get(row0, col0);
        let c10 = get(row0, col1);
        let c01 = get(row1, col0);
        let c11 = get(row1, col1);

        let corners = [
            (c00, (1.0 - fx) * (1.0 - fy)),
            (c10, fx * (1.0 - fy)),
            (c01, (1.0 - fx) * fy),
            (c11, fx * fy),
        ];

        let mut sum = 0.0;
        let mut total_weight = 0.0;
        for (val, weight) in corners {
            if let Some(w) = val {
                sum += w * weight;
                total_weight += weight;
            }
        }

        if total_weight > 0.0 {
            Some(sum / total_weight)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy)]
struct PlanePoint {
    x: f64,
    y: f64,
}

/// 2D cross product (z component) of two vectors from the origin.
fn cross(a: PlanePoint, b: PlanePoint) -> f64 {
    a.x * b.y - a.y * b.x
}

/// Signed area contributed by one polygon edge inside a circle centered at the
/// origin. Splitting at the edge/circle intersections makes each sub-edge
/// either a triangle (inside) or a circular sector (outside).
fn circle_edge_area(a: PlanePoint, b: PlanePoint, radius_m: f64) -> f64 {
    if radius_m <= 0.0 {
        return 0.0;
    }
    let d = PlanePoint {
        x: b.x - a.x,
        y: b.y - a.y,
    };
    let aa = d.x * d.x + d.y * d.y;
    let bb = 2.0 * (a.x * d.x + a.y * d.y);
    let cc = a.x * a.x + a.y * a.y - radius_m * radius_m;
    let mut cuts = vec![0.0, 1.0];
    if aa > 0.0 {
        let discriminant = bb * bb - 4.0 * aa * cc;
        if discriminant > 0.0 {
            let root = discriminant.sqrt();
            for t in [(-bb - root) / (2.0 * aa), (-bb + root) / (2.0 * aa)] {
                if t > 0.0 && t < 1.0 {
                    cuts.push(t);
                }
            }
        }
    }
    cuts.sort_by(|left, right| left.total_cmp(right));
    cuts.windows(2)
        .map(|window| {
            let point = |t: f64| PlanePoint {
                x: a.x + d.x * t,
                y: a.y + d.y * t,
            };
            let u = point(window[0]);
            let v = point(window[1]);
            let midpoint = point((window[0] + window[1]) * 0.5);
            if midpoint.x * midpoint.x + midpoint.y * midpoint.y <= radius_m * radius_m {
                cross(u, v) * 0.5
            } else {
                radius_m * radius_m * cross(u, v).atan2(u.x * v.x + u.y * v.y) * 0.5
            }
        })
        .sum()
}

/// Area in m^2 of the overlap between an origin-centered circle and the rectangle
/// `(x0, y0)-(x1, y1)` (meters), by summing signed per-edge contributions. Capped at the
/// rectangle's own area to absorb rounding.
fn circle_rectangle_intersection_area_m2(x0: f64, y0: f64, x1: f64, y1: f64, radius_m: f64) -> f64 {
    let corners = [
        PlanePoint { x: x0, y: y0 },
        PlanePoint { x: x1, y: y0 },
        PlanePoint { x: x1, y: y1 },
        PlanePoint { x: x0, y: y1 },
    ];
    let area: f64 = (0..4)
        .map(|index| circle_edge_area(corners[index], corners[(index + 1) % 4], radius_m))
        .sum();
    area.abs().min((x1 - x0).abs() * (y1 - y0).abs())
}

/// A snapshot of registered local categorical (WorldCover-style) sources with their decoded
/// tiles and rasters.
#[derive(Default)]
pub struct PreparedWorldCover {
    sources: Vec<crate::engine::local_raster::LocalRasterSource>,
    tiles: Vec<Arc<LandCoverTile>>,
    rasters: Vec<crate::engine::local_raster::LocalRaster>,
}

/// Manages the loading, caching, and querying of NLCD 30m WMS data.
pub struct LandCoverManager {
    worldcover_publication: std::sync::Mutex<()>,
    worldcover_revision: std::sync::atomic::AtomicU64,
    global_sources: RwLock<Vec<crate::engine::local_raster::LocalRasterSource>>,
    global_rasters: crate::engine::local_raster::LocalRasterStore,
    global_tiles: RwLock<Vec<Arc<LandCoverTile>>>,
    cache_dir: PathBuf,
    water_indices: Arc<std::sync::Mutex<super::site_water::WaterIndexCache>>,
    tiles: Arc<RwLock<LruCache<String, Arc<LandCoverTile>>>>,
    /// Advances whenever a decoded tile becomes available to cache-only map rendering.
    data_revision: Arc<AtomicUsize>,
    active_downloads: Arc<AtomicUsize>,
    active_decodes: Arc<AtomicUsize>,
    coverage_prefetch_active: Arc<AtomicBool>,
    in_flight_downloads: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
    failed_tiles: Arc<RwLock<std::collections::HashSet<String>>>,
    pub download_attempts: AtomicUsize,
}

/// Owns the one automatic disc-prefetch pass, including its queued time.
/// Dropping on completion, cancellation or unwinding always reopens admission.
struct CoveragePrefetchClaim(Arc<AtomicBool>);

impl CoveragePrefetchClaim {
    fn try_start(active: &Arc<AtomicBool>) -> Option<Self> {
        active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
            .ok()
            .map(|_| Self(active.clone()))
    }
}

impl Drop for CoveragePrefetchClaim {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn coverage_prefetch_keys(
    points: &[(f64, f64, f64)],
    canceled: &dyn Fn() -> bool,
) -> std::collections::HashSet<(i32, i32)> {
    let mut keys = std::collections::HashSet::new();
    for &(lat, lon, radius_m) in points {
        if canceled() {
            return Default::default();
        }
        if !lat.is_finite()
            || !lon.is_finite()
            || !radius_m.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
            || radius_m < 0.0
        {
            continue;
        }
        let dlat = radius_m / 111_320.0;
        let dlon = radius_m / (111_320.0 * lat.to_radians().cos().abs().max(0.1));
        // fetch_tile_for_point only requests NLCD in this provider box. Clip
        // before integer conversion: even a finite extreme radius visits at
        // most 59*26 candidates per disc and cannot overflow a tile index.
        let kx0 = (lon - dlon).floor().max(-125.0) as i32;
        let kx1 = (lon + dlon).floor().min(-67.0) as i32;
        let ky0 = (lat - dlat).floor().max(24.0) as i32;
        let ky1 = (lat + dlat).floor().min(49.0) as i32;
        for kx in kx0..=kx1 {
            for ky in ky0..=ky1 {
                if canceled() {
                    return Default::default();
                }
                let nearest_lat = lat.clamp(ky as f64, (ky + 1) as f64);
                let nearest_lon = lon.clamp(kx as f64, (kx + 1) as f64);
                if crate::engine::terrain::haversine_distance_m(lat, lon, nearest_lat, nearest_lon)
                    > radius_m
                {
                    continue;
                }
                keys.insert((kx, ky));
            }
        }
        if keys.len() == 59 * 26 {
            break;
        }
    }
    keys
}

impl LandCoverManager {
    /// Patch a palette-indexed TIFF to grayscale in-memory.
    ///
    /// Rewrites the PhotometricInterpretation tag (262) from 3 (palette) to 1 so a decoder
    /// returns palette indices instead of refusing the file. Errs on malformed headers or when no
    /// such tag exists. Handles classic TIFF and BigTIFF.
    pub fn patch_tiff_palette_to_grayscale(mut data: Vec<u8>) -> Result<Vec<u8>, &'static str> {
        if data.len() < 8 {
            return Err("TIFF too short");
        }
        let is_le = match &data[0..2] {
            b"II" => true,
            b"MM" => false,
            _ => return Err("Invalid TIFF byte order"),
        };

        let get_u16 = |buf: &[u8], offset: usize| -> u16 {
            if is_le {
                u16::from_le_bytes([buf[offset], buf[offset + 1]])
            } else {
                u16::from_be_bytes([buf[offset], buf[offset + 1]])
            }
        };

        let get_u32 = |buf: &[u8], offset: usize| -> u32 {
            if is_le {
                u32::from_le_bytes(buf[offset..offset + 4].try_into().unwrap())
            } else {
                u32::from_be_bytes(buf[offset..offset + 4].try_into().unwrap())
            }
        };

        let write_u16 = |buf: &mut [u8], offset: usize, val: u16| {
            let bytes = if is_le {
                val.to_le_bytes()
            } else {
                val.to_be_bytes()
            };
            buf[offset] = bytes[0];
            buf[offset + 1] = bytes[1];
        };

        let magic = get_u16(&data, 2);
        if magic != 42 && magic != 43 {
            return Err("Invalid TIFF magic number");
        }

        let mut ifd_offset = get_u32(&data, 4) as usize;
        if magic == 43 {
            if data.len() < 16 {
                return Err("BigTIFF too short");
            }
            ifd_offset = if is_le {
                u64::from_le_bytes(data[8..16].try_into().unwrap()) as usize
            } else {
                u64::from_be_bytes(data[8..16].try_into().unwrap()) as usize
            };
        }

        let directory_header_size = if magic == 42 { 2 } else { 8 };
        if ifd_offset == 0
            || ifd_offset
                .checked_add(directory_header_size)
                .is_none_or(|end| end > data.len())
        {
            return Err("Invalid IFD offset");
        }

        if magic == 42 {
            let num_entries = get_u16(&data, ifd_offset) as usize;
            let mut entry_offset = ifd_offset + 2;
            for _ in 0..num_entries {
                if entry_offset + 12 > data.len() {
                    return Err("IFD entry out of bounds");
                }
                if get_u16(&data, entry_offset) == 262
                    && get_u16(&data, entry_offset + 2) == 3
                    && get_u32(&data, entry_offset + 4) == 1
                    && get_u16(&data, entry_offset + 8) == 3
                {
                    write_u16(&mut data, entry_offset + 8, 1);
                    return Ok(data);
                }
                entry_offset += 12;
            }
        } else {
            let num_entries = if is_le {
                u64::from_le_bytes(data[ifd_offset..ifd_offset + 8].try_into().unwrap()) as usize
            } else {
                u64::from_be_bytes(data[ifd_offset..ifd_offset + 8].try_into().unwrap()) as usize
            };
            let mut entry_offset = ifd_offset + 8;
            for _ in 0..num_entries {
                if entry_offset + 20 > data.len() {
                    return Err("BigTIFF IFD entry out of bounds");
                }
                if get_u16(&data, entry_offset) == 262 && get_u16(&data, entry_offset + 2) == 3 {
                    let count = if is_le {
                        u64::from_le_bytes(
                            data[entry_offset + 4..entry_offset + 12]
                                .try_into()
                                .unwrap(),
                        )
                    } else {
                        u64::from_be_bytes(
                            data[entry_offset + 4..entry_offset + 12]
                                .try_into()
                                .unwrap(),
                        )
                    };
                    if count == 1 && get_u16(&data, entry_offset + 12) == 3 {
                        write_u16(&mut data, entry_offset + 12, 1);
                        return Ok(data);
                    }
                }
                entry_offset += 20;
            }
        }
        Err("PhotometricInterpretation tag (262) with value 3 not found or not modified")
    }

    /// Creates a manager caching under `cache_dir_override` or the per-user cache `landcover`
    /// directory. Creating the directory is best effort. Starts empty; tiles load on demand.
    pub fn new(cache_dir_override: Option<PathBuf>) -> Self {
        let cache_dir = cache_dir_override.unwrap_or_else(|| {
            let proj_dirs = ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"));
            proj_dirs.join("landcover")
        });
        std::fs::create_dir_all(&cache_dir).unwrap_or_default();

        Self {
            worldcover_publication: std::sync::Mutex::new(()),
            worldcover_revision: std::sync::atomic::AtomicU64::new(0),
            global_sources: RwLock::new(Vec::new()),
            global_rasters: crate::engine::local_raster::LocalRasterStore::default(),
            global_tiles: RwLock::new(Vec::new()),
            cache_dir,
            water_indices: Arc::new(std::sync::Mutex::new(Default::default())),
            // A decoded NLCD degree tile is about 13 MiB. Retain a useful
            // working set without letting long map pans consume RAM forever.
            tiles: Arc::new(RwLock::new(LruCache::new(NonZeroUsize::new(32).unwrap()))),
            data_revision: Arc::new(AtomicUsize::new(0)),
            active_downloads: Arc::new(AtomicUsize::new(0)),
            active_decodes: Arc::new(AtomicUsize::new(0)),
            coverage_prefetch_active: Arc::new(AtomicBool::new(false)),
            in_flight_downloads: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            failed_tiles: Arc::new(RwLock::new(std::collections::HashSet::new())),
            download_attempts: AtomicUsize::new(0),
        }
    }

    /// Worker-only registration; original provider classes remain in the source raster.
    pub fn configure_worldcover(
        &self,
        sources: &[crate::engine::local_raster::LocalRasterSource],
        control: &crate::export_job::ExportControl,
    ) -> Result<(), String> {
        self.apply_worldcover(Self::prepare_worldcover(sources, control)?)
    }
    /// Decode and map on a worker; publication can wait for an immutable UI stamp.
    pub fn prepare_worldcover(
        sources: &[crate::engine::local_raster::LocalRasterSource],
        control: &crate::export_job::ExportControl,
    ) -> Result<PreparedWorldCover, String> {
        if sources.len() > crate::engine::local_raster::MAX_SOURCES {
            return Err("At most 16 WorldCover crops may be registered.".into());
        }
        let mut tiles = Vec::new();
        let mut rasters = Vec::new();
        for source in sources.iter().filter(|s| s.enabled) {
            control.check()?;
            if source.role != crate::engine::local_raster::RasterRole::EsaWorldCover2021 {
                return Err("Expected a declared ESA WorldCover 2021 v200 Map raster.".into());
            }
            let raster = crate::engine::local_raster::load_registered(source, control)?;
            let mut data = Vec::with_capacity(raster.tile.dense_pixels().unwrap_or_default().len());
            for value in raster.tile.dense_pixels().unwrap_or_default() {
                control.check()?;
                data.push(
                    if value.is_finite() && value.fract() == 0. && *value >= 0. && *value <= 255. {
                        worldcover_crosswalk(*value as u8)
                            .map(|c| c as u8)
                            .unwrap_or(0)
                    } else {
                        0
                    },
                );
            }
            tiles.push(Arc::new(LandCoverTile {
                id: format!(
                    "worldcover-v200-map{}-{}",
                    WORLDCOVER_MAPPING_VERSION, source.sha256
                ),
                width: source.width as u32,
                height: source.height as u32,
                min_lon: source.bounds.west,
                max_lon: source.bounds.east,
                min_lat: source.bounds.south,
                max_lat: source.bounds.north,
                data,
            }));
            rasters.push(raster);
        }
        control.check()?;
        let probe = crate::engine::local_raster::LocalRasterStore::default();
        probe.replace(rasters.clone())?;
        Ok(PreparedWorldCover {
            sources: sources.to_vec(),
            tiles,
            rasters,
        })
    }
    /// Memory-only publication after a caller's generation check.
    ///
    /// `worldcover_revision` works like a seqlock: it is odd while sources, rasters and tiles
    /// are being swapped and even when consistent, so `registered_source_fingerprint` and
    /// `fork_for_link_cache` can refuse to read a half-published state.
    pub fn apply_worldcover(&self, prepared: PreparedWorldCover) -> Result<(), String> {
        let _publication = self
            .worldcover_publication
            .lock()
            .map_err(|_| "WorldCover publication lock poisoned")?;
        let odd = self
            .worldcover_revision
            .load(Ordering::Relaxed)
            .wrapping_add(1)
            | 1;
        self.worldcover_revision.store(odd, Ordering::Release);
        self.global_rasters.replace(prepared.rasters)?;
        *self
            .global_sources
            .write()
            .map_err(|_| "WorldCover source lock poisoned")? = prepared.sources;
        *self
            .global_tiles
            .write()
            .map_err(|_| "WorldCover tile lock poisoned")? = prepared.tiles;
        self.data_revision.fetch_add(1, Ordering::Release);
        self.worldcover_revision.fetch_add(1, Ordering::Release);
        Ok(())
    }
    /// First registered WorldCover tile containing the point; earlier registrations win overlaps.
    fn global_tile(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        self.global_tiles
            .read()
            .ok()?
            .iter()
            .find(|t| t.contains(lat, lon))
            .cloned()
    }
    /// Uses decoded categorical pixels only; missing/mixed footprints remain
    /// eligible. Call from a worker after loading cached classification tiles.
    pub fn fully_water_bounds(
        &self,
        bounds: RasterBounds,
        cancellation: Option<(&AtomicU64, u64)>,
    ) -> bool {
        let lat = (bounds.south + bounds.north) / 2.0;
        let lon = (bounds.west + bounds.east) / 2.0;
        let (id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        let local = self
            .tiles
            .read()
            .ok()
            .and_then(|tiles| tiles.peek(&id).cloned());
        // NLCD takes precedence over the global mapped land-cover fallback.
        local
            .or_else(|| self.global_tile(lat, lon))
            .is_some_and(|tile| super::site_water::fully_water(&tile, bounds, cancellation))
    }
    /// Worker-only batch classification. Resolve each NLCD degree once, retain
    /// its Arc while classifying, and reuse compact indices for immutable tiles.
    /// Candidates spanning source boundaries or unknown pixels remain eligible.
    pub fn prepare_site_water(
        &self,
        bounds: &[RasterBounds],
        cancel: &AtomicU64,
        expected: u64,
    ) -> Vec<bool> {
        let mut water = vec![false; bounds.len()];
        if crate::engine::terrain::is_main_thread() || cancel.load(Ordering::Relaxed) != expected {
            return water;
        }
        let mut degrees: HashMap<(i32, i32), Vec<usize>> = HashMap::new();
        for (ordinal, footprint) in bounds.iter().enumerate() {
            if ordinal.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) != expected {
                return water;
            }
            if ![
                footprint.west,
                footprint.east,
                footprint.south,
                footprint.north,
            ]
            .iter()
            .all(|edge| edge.is_finite())
                || footprint.west > footprint.east
                || footprint.south > footprint.north
                || footprint.west < -180.0
                || footprint.east > 180.0
                || footprint.south < -90.0
                || footprint.north > 90.0
            {
                continue;
            }
            let longitude = (footprint.west + footprint.east) * 0.5;
            let latitude = (footprint.south + footprint.north) * 0.5;
            degrees
                .entry((longitude.floor() as i32, latitude.floor() as i32))
                .or_default()
                .push(ordinal);
        }
        let globals = self
            .global_tiles
            .read()
            .map(|tiles| tiles.clone())
            .unwrap_or_default();
        let mut global_indices: Vec<Option<Arc<super::site_water::WaterTileIndex>>> =
            (0..globals.len()).map(|_| None).collect();
        let intersects = |tile: &LandCoverTile, footprint: RasterBounds| {
            tile.min_lon <= footprint.east
                && tile.max_lon >= footprint.west
                && tile.min_lat <= footprint.north
                && tile.max_lat >= footprint.south
        };
        // One group retains one additional NLCD Arc; a wide batch cannot pin
        // every degree beyond the manager's existing 32-tile decoded LRU.
        for ((longitude, latitude), ordinals) in degrees {
            if cancel.load(Ordering::Relaxed) != expected {
                water.fill(false);
                return water;
            }
            let (id, _, _) = Self::get_nlcd_tile_id(latitude as f64 + 0.5, longitude as f64 + 0.5);
            let nlcd = self
                .load_cached_tile_for_point_arc(latitude as f64 + 0.5, longitude as f64 + 0.5)
                .filter(|tile| tile.id == id);
            let nlcd_index = nlcd.as_ref().and_then(|tile| {
                super::site_water::WaterIndexCache::prepare(
                    &self.water_indices,
                    tile,
                    cancel,
                    expected,
                )
            });
            if nlcd.is_none() {
                let combined =
                    ordinals
                        .iter()
                        .fold(bounds[ordinals[0]], |mut combined, &ordinal| {
                            let footprint = bounds[ordinal];
                            combined.west = combined.west.min(footprint.west);
                            combined.east = combined.east.max(footprint.east);
                            combined.south = combined.south.min(footprint.south);
                            combined.north = combined.north.max(footprint.north);
                            combined
                        });
                for (position, tile) in globals.iter().enumerate() {
                    if global_indices[position].is_none() && intersects(tile, combined) {
                        global_indices[position] = super::site_water::WaterIndexCache::prepare(
                            &self.water_indices,
                            tile,
                            cancel,
                            expected,
                        );
                    }
                }
            }
            if cancel.load(Ordering::Relaxed) != expected {
                water.fill(false);
                return water;
            }
            let classified: Vec<bool> = ordinals
                .par_iter()
                .map(|&ordinal| {
                    if cancel.load(Ordering::Relaxed) != expected {
                        return false;
                    }
                    let footprint = bounds[ordinal];
                    if let Some(tile) = &nlcd {
                        return nlcd_index.as_ref().is_some_and(|index| {
                            index.fully_water(tile, footprint, cancel, expected)
                        });
                    }
                    // The NLCD degree containing the center is absent. Crossing
                    // its boundary may introduce a primary tile in the next degree.
                    if footprint.west < longitude as f64
                        || footprint.east > longitude as f64 + 1.0
                        || footprint.south < latitude as f64
                        || footprint.north > latitude as f64 + 1.0
                    {
                        return false;
                    }
                    let center_lat = (footprint.south + footprint.north) * 0.5;
                    let center_lon = (footprint.west + footprint.east) * 0.5;
                    let Some(position) = globals
                        .iter()
                        .position(|tile| tile.contains(center_lat, center_lon))
                    else {
                        return false;
                    };
                    // Earlier imported crops take precedence wherever they overlap.
                    if globals[..position]
                        .iter()
                        .any(|tile| intersects(tile, footprint))
                    {
                        return false;
                    }
                    global_indices[position].as_ref().is_some_and(|index| {
                        index.fully_water(&globals[position], footprint, cancel, expected)
                    })
                })
                .collect();
            for (ordinal, classification) in ordinals.into_iter().zip(classified) {
                water[ordinal] = classification;
            }
        }
        if cancel.load(Ordering::Relaxed) != expected {
            water.fill(false);
        }
        water
    }

    /// Land-cover class at a point, with provenance. Cache-only (never downloads or decodes):
    /// a loaded NLCD tile wins, then enabled WorldCover rasters in registration order; `None`
    /// when neither has data there.
    pub fn categorical_sample(&self, lat: f64, lon: f64) -> Option<CategoricalSample> {
        let (id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        if let Some(tile) = self.tiles.read().ok()?.peek(&id) {
            let original = tile.get_pixel(lat, lon);
            let class = LandCoverClass::from_value(original);
            if class != LandCoverClass::NoData {
                return Some(CategoricalSample {
                    provider: LandCoverProvider::Nlcd2021,
                    original_class: original,
                    mapped_class: Some(class),
                    source_sha256: None,
                    mapping_version: 0,
                });
            }
        }
        for source in self
            .global_sources
            .read()
            .ok()?
            .iter()
            .filter(|s| s.enabled)
        {
            if let Some(raster) = self.global_rasters.get(source)
                && source.bounds.contains(lat, lon)
            {
                let original = raster
                    .nearest(lat, lon)
                    .filter(|v| v.fract() == 0. && *v >= 0. && *v <= 255.)
                    .map(|v| v as u8)
                    .unwrap_or(0);
                return Some(CategoricalSample {
                    provider: LandCoverProvider::EsaWorldCover2021V200,
                    original_class: original,
                    mapped_class: worldcover_crosswalk(original),
                    source_sha256: Some(source.sha256.clone()),
                    mapping_version: WORLDCOVER_MAPPING_VERSION,
                });
            }
        }
        None
    }
    /// Directory used for downloaded and decoded land-cover tiles.
    pub fn cache_dir(&self) -> &std::path::Path {
        &self.cache_dir
    }

    pub(crate) fn worldcover_sources(&self) -> Vec<crate::engine::local_raster::LocalRasterSource> {
        self.global_sources
            .read()
            .map(|sources| sources.clone())
            .unwrap_or_default()
    }

    /// Persistent identity of the actual restored WorldCover payloads. Missing
    /// configured rasters prevent reuse rather than matching an earlier load.
    /// `None` also means a publication was in flight (seqlock revision odd or changed mid-read).
    pub(crate) fn registered_source_fingerprint(&self) -> Option<[u8; 32]> {
        let revision = self.worldcover_revision.load(Ordering::Acquire);
        if !revision.is_multiple_of(2) {
            return None;
        }
        let sources = self.global_sources.read().ok()?;
        let digests = sources
            .iter()
            .filter(|source| source.enabled)
            .map(|source| {
                self.global_rasters
                    .snapshot(source)
                    .map(|snapshot| snapshot.digest)
            })
            .collect::<Option<Vec<_>>>()?;
        let digest = crate::engine::coverage_cache::stable_digest(&(
            WORLDCOVER_MAPPING_VERSION,
            &*sources,
            digests,
        ));
        (revision == self.worldcover_revision.load(Ordering::Acquire)).then_some(digest)
    }

    /// Worker-owned disk generation for a persistent solve. Never inherits
    /// decoded NLCD tiles whose backing files may have been evicted/replaced.
    pub(crate) fn fork_for_link_cache(&self) -> Option<Self> {
        let mut fresh = Self::new(Some(self.cache_dir.clone()));
        fresh.copy_worldcover_from(self)?;
        fresh.in_flight_downloads = self.in_flight_downloads.clone();
        Some(fresh)
    }

    fn copy_worldcover_from(&mut self, other: &Self) -> Option<()> {
        let _publication = other.worldcover_publication.lock().ok()?;
        if !other
            .worldcover_revision
            .load(Ordering::Acquire)
            .is_multiple_of(2)
        {
            return None;
        }
        self.global_sources = RwLock::new(other.global_sources.read().ok()?.clone());
        self.global_rasters = other.global_rasters.fork();
        self.global_tiles = RwLock::new(other.global_tiles.read().ok()?.clone());
        Some(())
    }

    /// Starts the target NLCD cache with the current, validated WorldCover loadout.
    pub(crate) fn prepare_cache_replacement(
        &self,
        cache_dir: PathBuf,
        sources: &[crate::engine::local_raster::LocalRasterSource],
    ) -> Result<Self, String> {
        let mut fresh = Self::new(Some(cache_dir));
        let copied = fresh.copy_worldcover_from(self).is_some()
            && fresh
                .global_sources
                .get_mut()
                .is_ok_and(|copied| copied.as_slice() == sources)
            && sources
                .iter()
                .all(|source| !source.enabled || fresh.global_rasters.snapshot(source).is_some());
        if !copied {
            fresh.configure_worldcover(sources, &Default::default())?;
        }
        Ok(fresh)
    }

    /// Freeze registered WorldCover sources and retain the managed NLCD LRU.
    pub(crate) fn fork_for_site_scan(&self) -> Option<Self> {
        let mut frozen = self.fork_for_link_cache()?;
        frozen.tiles = self.tiles.clone();
        frozen.water_indices = self.water_indices.clone();
        frozen.data_revision = self.data_revision.clone();
        frozen.active_downloads = self.active_downloads.clone();
        frozen.active_decodes = self.active_decodes.clone();
        frozen.failed_tiles = self.failed_tiles.clone();
        Some(frozen)
    }

    /// Calculates the 1x1 degree bounding box strings and integers.
    fn get_nlcd_tile_id(lat: f64, lon: f64) -> (String, i32, i32) {
        let lat_int = lat.floor() as i32;
        let lon_int = lon.floor() as i32;

        let lat_prefix = if lat_int >= 0 {
            format!("n{:02}", lat_int)
        } else {
            format!("s{:02}", lat_int.abs())
        };
        let lon_prefix = if lon_int >= 0 {
            format!("e{:03}", lon_int)
        } else {
            format!("w{:03}", lon_int.abs())
        };

        (
            format!("nlcd_{}_{}", lat_prefix, lon_prefix),
            lat_int,
            lon_int,
        )
    }

    /// Extracts lat/lon bounds strictly from our internal filename convention.
    pub(crate) fn parse_tile_id(id: &str) -> Option<(i32, i32)> {
        let parts: Vec<&str> = id.split('_').collect();
        if parts.len() != 3 {
            return None;
        }

        let lat_sign = if parts[1].starts_with('n') { 1 } else { -1 };
        let lon_sign = if parts[2].starts_with('e') { 1 } else { -1 };

        let lat_val: i32 = parts[1].get(1..)?.parse().ok()?;
        let lon_val: i32 = parts[2].get(1..)?.parse().ok()?;

        Some((lat_val * lat_sign, lon_val * lon_sign))
    }

    /// Spawns a rayon task that decodes every cached `nlcd_*.tif` into the in-memory LRU.
    /// Returns immediately; tile bounds come from the file name, not the TIFF.
    pub fn preload_cached_tiles(self: &Arc<Self>) {
        let lcm = self.clone();
        rayon::spawn(move || {
            if let Ok(entries) = std::fs::read_dir(&lcm.cache_dir) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("tif") {
                        let file_stem = path
                            .file_stem()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .to_string();
                        if !file_stem.starts_with("nlcd_") {
                            continue;
                        }

                        let tile_id = file_stem.clone();

                        {
                            let tiles = lcm.tiles.read().unwrap_or_else(|e| e.into_inner());
                            if tiles.contains(&tile_id) {
                                continue;
                            }
                        }

                        if let Some((lat_int, lon_int)) = Self::parse_tile_id(&tile_id) {
                            lcm.active_decodes.fetch_add(1, Ordering::Relaxed);
                            if let Some(mut tile) = Self::load_tile_from_disk(&path) {
                                tile.id = tile_id.clone();
                                tile.min_lat = lat_int as f64;
                                tile.max_lat = (lat_int + 1) as f64;
                                tile.min_lon = lon_int as f64;
                                tile.max_lon = (lon_int + 1) as f64;

                                let mut tiles =
                                    lcm.tiles.write().unwrap_or_else(|e| e.into_inner());
                                if !tiles.contains(&tile.id) {
                                    tiles.put(tile.id.clone(), Arc::new(tile));
                                    lcm.data_revision.fetch_add(1, Ordering::Release);
                                }
                            }
                            lcm.active_decodes.fetch_sub(1, Ordering::Relaxed);
                        }
                    }
                }
            }
        });
    }

    /// Whether any LandCover download is currently running (global tracker, not just this manager).
    pub fn is_downloading(&self) -> bool {
        let active = crate::engine::download_tracker::get_active_downloads();
        active.iter().any(|dl| {
            dl.download_type == "LandCover"
                && dl.status == crate::engine::download_tracker::DownloadStatus::Running
        })
    }

    pub fn clear_failed_tile(&self, tile_id: &str) {
        self.failed_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .remove(tile_id);
    }

    /// Clears the failed marker for the tile at the bounds' center and refetches it on a new
    /// thread. Does not block the caller.
    pub fn restart_download(self: &Arc<Self>, bounds: RasterBounds) {
        let lcm = self.clone();
        std::thread::spawn(move || {
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::Retry,
                || {
                    let center_lat = (bounds.south + bounds.north) * 0.5;
                    let center_lon = (bounds.west + bounds.east) * 0.5;
                    let (tile_id, _, _) = Self::get_nlcd_tile_id(center_lat, center_lon);
                    lcm.clear_failed_tile(&tile_id);
                    lcm.fetch_tile_for_point(center_lat, center_lon);
                },
            );
        });
    }

    pub fn decoding_count(&self) -> usize {
        self.active_decodes.load(Ordering::Relaxed)
    }

    /// Returns a tile that is already decoded in memory without touching disk
    /// or starting a download. Viewport rendering must use this path so a pan
    /// or zoom cannot turn into unbounded I/O.
    pub fn loaded_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        let (tile_id, _, _) = Self::get_nlcd_tile_id(lat, lon);
        self.tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get(&tile_id)
            .cloned()
            .or_else(|| self.global_tile(lat, lon))
    }

    /// Worker-only, disk-only warmup for coverage restoration. The global preload
    /// can still be running when a network opens; that must not hide a saved
    /// measured surface whose request polygon depends on this tile.
    pub(crate) fn load_cached_tile_for_point(&self, lat: f64, lon: f64) {
        let _ = self.load_cached_tile_for_point_arc(lat, lon);
    }

    /// Claim an Arc while warming the disk cache. The caller can retain this
    /// tile across LRU eviction without a separate, racing cache lookup.
    pub(crate) fn load_cached_tile_for_point_arc(
        &self,
        lat: f64,
        lon: f64,
    ) -> Option<Arc<LandCoverTile>> {
        let (id, south, west) = Self::get_nlcd_tile_id(lat, lon);
        if let Some(tile) = self
            .tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
        {
            return Some(tile);
        }
        if crate::engine::terrain::is_main_thread() {
            return self.global_tile(lat, lon);
        }
        let path = self.cache_dir.join(format!("{id}.tif"));
        if !path.is_file() {
            return self.global_tile(lat, lon);
        }
        self.active_decodes.fetch_add(1, Ordering::Relaxed);
        let loaded = Self::load_tile_from_disk(&path);
        self.active_decodes.fetch_sub(1, Ordering::Relaxed);
        if let Some(mut tile) = loaded {
            tile.id = id.clone();
            tile.min_lat = south as f64;
            tile.max_lat = south as f64 + 1.0;
            tile.min_lon = west as f64;
            tile.max_lon = west as f64 + 1.0;
            let mut tiles = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = tiles.get(&id).cloned() {
                return Some(existing);
            }
            let tile = Arc::new(tile);
            tiles.put(id, tile.clone());
            self.data_revision.fetch_add(1, Ordering::Release);
            return Some(tile);
        }
        self.global_tile(lat, lon)
    }

    /// Counter that advances when new land-cover data becomes visible; UI uses it to know when
    /// to redraw cache-only layers.
    pub fn data_revision(&self) -> usize {
        self.data_revision.load(Ordering::Acquire)
    }

    /// WorldCover source publication generation, independent of decoded-tile
    /// arrivals/evictions. Odd means a publication is in progress or incomplete.
    pub(crate) fn worldcover_configuration_revision(&self) -> u64 {
        self.worldcover_revision.load(Ordering::Acquire)
    }

    /// Counts 1x1 degree tiles in `bounds` with no file in the cache dir. Stops counting past
    /// 64; the bool is true when that cap was hit (the count is then a lower bound of 64).
    pub fn count_area_missing_tiles(&self, bounds: RasterBounds) -> (usize, bool) {
        let (missing, capped, _) = self.inspect_nlcd_area(bounds);
        (missing, capped)
    }

    pub(crate) fn nlcd_applies(lat: f64, lon: f64) -> bool {
        (24.0..=50.0).contains(&lat) && (-125.0..=-66.0).contains(&lon)
    }

    /// Whether this manager can attempt a network fetch for a land-cover tile at `(lat, lon)`.
    pub(crate) fn can_fetch_tile_for_point(&self, lat: f64, lon: f64) -> bool {
        Self::nlcd_applies(lat, lon)
    }

    pub(crate) fn inspect_nlcd_area(&self, bounds: RasterBounds) -> (usize, bool, bool) {
        let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
        let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
        let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
        let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);

        let mut missing = 0usize;
        let mut applicable = false;
        const MAX_AREA_TILES: usize = 64;

        for kx in west.floor() as i32..=east.floor() as i32 {
            for ky in south.floor() as i32..=north.floor() as i32 {
                let lat = ky as f64 + 0.5;
                let lon = kx as f64 + 0.5;
                if !Self::nlcd_applies(lat, lon) {
                    continue;
                }
                applicable = true;
                let (tile_id, _, _) = Self::get_nlcd_tile_id(lat, lon);
                let path = self.cache_dir.join(format!("{}.tif", tile_id));
                if !path.exists() {
                    missing += 1;
                    if missing > MAX_AREA_TILES {
                        return (MAX_AREA_TILES, true, true);
                    }
                }
            }
        }
        (missing, false, applicable)
    }

    /// Downloads every uncached tile in `bounds` on a background thread, stopping when
    /// `cancel_all` fires. Returns immediately.
    pub fn prefetch_area(self: &Arc<Self>, bounds: RasterBounds) {
        let lcm = self.clone();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let west = bounds.west.min(bounds.east).clamp(-180.0, 180.0);
            let east = bounds.west.max(bounds.east).clamp(-180.0, 180.0);
            let south = bounds.south.min(bounds.north).clamp(-90.0, 90.0);
            let north = bounds.south.max(bounds.north).clamp(-90.0, 90.0);

            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::UserRequestedArea,
                || {
                    for kx in west.floor() as i32..=east.floor() as i32 {
                        for ky in south.floor() as i32..=north.floor() as i32 {
                            if !crate::engine::download_tracker::is_cancel_generation_current(
                                cancel_generation,
                            ) {
                                break;
                            }
                            let center_lat = ky as f64 + 0.5;
                            let center_lon = kx as f64 + 0.5;
                            if !Self::nlcd_applies(center_lat, center_lon) {
                                continue;
                            }
                            let (tile_id, _, _) = Self::get_nlcd_tile_id(center_lat, center_lon);
                            let path = lcm.cache_dir.join(format!("{}.tif", tile_id));
                            if !path.exists() {
                                lcm.fetch_tile_for_point(center_lat, center_lon);
                            }
                        }
                    }
                },
            );
        });
    }

    /// Background-downloads uncached tiles within each `(lat, lon, radius_m)` disc. The
    /// longitude span widens by 1/cos(lat), with cos floored at 0.1 near the poles.
    pub fn prefetch_coverage_tiles(self: &Arc<Self>, points: &[(f64, f64, f64)]) {
        if points.is_empty()
            || crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline
        {
            return;
        }
        let Some(claim) = CoveragePrefetchClaim::try_start(&self.coverage_prefetch_active) else {
            return;
        };
        let lcm = self.clone();
        let points = points.to_vec();
        let cancel_generation = crate::engine::download_tracker::cancel_all_generation();
        rayon::spawn(move || {
            let _claim = claim;
            let canceled = || {
                !crate::engine::download_tracker::is_cancel_generation_current(cancel_generation)
                    || crate::engine::download_tracker::control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline
            };
            let keys = coverage_prefetch_keys(&points, &canceled);
            crate::engine::download_tracker::with_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::AutomaticNodePrefetch,
                || {
                    for (kx, ky) in keys {
                        if canceled() {
                            break;
                        }
                        let center_lat = ky as f64 + 0.5;
                        let center_lon = kx as f64 + 0.5;
                        let (tile_id, _, _) = Self::get_nlcd_tile_id(center_lat, center_lon);
                        let path = lcm.cache_dir.join(format!("{}.tif", tile_id));
                        if !path.exists() {
                            lcm.fetch_tile_for_point(center_lat, center_lon);
                        }
                    }
                },
            );
        });
    }

    /// Full-disc NLCD dependencies, aligned with input nodes. WorldCover is
    /// already registered offline and never becomes a public download job.
    /// This performs geometry only; download workers acquire the returned
    /// `(longitude_floor, latitude_floor)` cells before a node is ready.
    pub(crate) fn coverage_preparation_keys(
        discs: &[(f64, f64, f64)],
        cancel_flag: &std::sync::atomic::AtomicU64,
        version: u64,
    ) -> Vec<Vec<(i32, i32)>> {
        discs
            .iter()
            .map(|&disc| {
                crate::engine::terrain::coverage_disc_tile_keys(
                    disc,
                    1.0,
                    Some(RasterBounds {
                        west: -125.0,
                        south: 24.0,
                        east: -66.0,
                        north: 50.0,
                    }),
                    cancel_flag,
                    version,
                )
                .into_iter()
                .filter(|&(longitude, latitude)| {
                    (24..50).contains(&latitude) && (-125..-66).contains(&longitude)
                })
                .collect()
            })
            .collect()
    }

    /// Non-loading residency probe for coverage scheduling. Disk files are not RAM hits.
    pub(crate) fn coverage_cell_resident(&self, (lon, lat): (i32, i32)) -> bool {
        let (id, _, _) = Self::get_nlcd_tile_id(lat as f64 + 0.5, lon as f64 + 0.5);
        self.tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .peek(&id)
            .is_some()
    }

    /// Returns the NLCD tile for a point, downloading it from MRLC when it is not cached.
    ///
    /// Blocking network and disk I/O: worker threads only. On the main thread it never waits
    /// for another thread's in-flight download (returns `None` instead). Outside the
    /// conterminous US box it only consults registered WorldCover. A tile that failed to
    /// download or decode is remembered and returns `None` until `clear_failed_tile`.
    pub fn fetch_tile_for_point(&self, lat: f64, lon: f64) -> Option<Arc<LandCoverTile>> {
        // WorldCover is an explicitly registered offline source; do not query US WMS outside its coverage.
        if !Self::nlcd_applies(lat, lon) {
            return self.global_tile(lat, lon);
        }
        let (tile_id, lat_int, lon_int) = Self::get_nlcd_tile_id(lat, lon);

        // 1. Check if the tile is already loaded
        {
            let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
            if let Some(tile) = tiles.peek(&tile_id) {
                return Some(tile.clone());
            }
        }

        // 2. Check if the tile has previously failed
        {
            if self
                .failed_tiles
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .contains(&tile_id)
            {
                return None;
            }
        }

        // 3. Deduplicate in-flight fetches
        let is_main = crate::engine::terrain::is_main_thread();
        loop {
            {
                let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
                if let Some(tile) = tiles.peek(&tile_id) {
                    return Some(tile.clone());
                }
            }

            {
                if self
                    .failed_tiles
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&tile_id)
                {
                    return None;
                }
            }

            let mut in_flight = self
                .in_flight_downloads
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if in_flight.contains(&tile_id) {
                drop(in_flight);
                if is_main || !crate::engine::download_tracker::current_task_active() {
                    return None;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
                continue;
            }

            in_flight.insert(tile_id.clone());
            break;
        }

        self.active_downloads.fetch_add(1, Ordering::Relaxed);

        let tile_id_clone = tile_id.clone();
        let result = (|| -> Option<Arc<LandCoverTile>> {
            let tile_id = tile_id_clone;
            let filename = format!("{}.tif", tile_id);
            let path = self.cache_dir.join(&filename);

            if !path.exists() {
                eprintln!(
                    "[LandCover] Fetching 1x1 degree NLCD tile {} from MRLC WMS...",
                    tile_id
                );

                let client = reqwest::blocking::Client::builder()
                    .timeout(std::time::Duration::from_secs(60))
                    .build()
                    .ok()?;

                let bounds = RasterBounds {
                    west: lon_int as f64,
                    south: lat_int as f64,
                    east: (lon_int + 1) as f64,
                    north: (lat_int + 1) as f64,
                };
                let download_ticket = crate::engine::download_tracker::begin_download()?;
                if !crate::engine::download_tracker::checkpoint(download_ticket) {
                    return None;
                }
                self.download_attempts.fetch_add(1, Ordering::Relaxed);
                // Fetch directly into WGS84 coordinates.
                // Using WMS GetMap instead of WCS avoids axis-ordering bugs and 404 coverage errors.
                // We request a 3600x3600 pixel grid, which yields exactly 1 arc-second (~30m) resolution.
                let url = format!(
                    "https://www.mrlc.gov/geoserver/mrlc_display/wms?service=WMS&version=1.1.1&request=GetMap&layers=mrlc_display:NLCD_2021_Land_Cover_L48&srs=EPSG:4326&bbox={},{},{},{}&width=3600&height=3600&format=image/geotiff",
                    lon_int,
                    lat_int,
                    lon_int + 1,
                    lat_int + 1
                );

                crate::engine::download_tracker::register_download(
                    tile_id.clone(),
                    "LandCover".to_string(),
                    bounds,
                    "30m".to_string(),
                    None,
                    Some(url.clone()),
                );

                let resp_result = client.get(&url).send();
                let resp = match resp_result {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("[LandCover] WMS request failed: {:?}", e);
                        crate::engine::download_tracker::mark_download_failed_with_detail(
                            &tile_id,
                            e.to_string(),
                        );
                        self.failed_tiles
                            .write()
                            .unwrap_or_else(|e| e.into_inner())
                            .insert(tile_id.clone());
                        return None;
                    }
                };

                if !resp.status().is_success() {
                    eprintln!(
                        "[LandCover] WMS returned {}. Tile may be outside coverage area.",
                        resp.status()
                    );
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id,
                        format!("NLCD provider returned HTTP {}.", resp.status()),
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tile_id.clone());
                    return None;
                }

                let total_size = resp.content_length().map(|len| len as usize);
                if let Some(total) = total_size {
                    crate::engine::download_tracker::update_download_total_bytes(&tile_id, total);
                }

                let size_mb = total_size.unwrap_or(0) as f64 / 1024.0 / 1024.0;
                eprintln!(
                    "[LandCover] Downloading {} ({:.2} MB) to {:?}",
                    filename, size_mb, path
                );

                let mut bytes = Vec::new();
                let mut buffer = vec![0u8; 64 * 1024];
                let mut downloaded = 0;
                let mut failure = None;
                let mut resp = resp;
                // Rate-limits the pause/cancel check and the progress publish;
                // doing either per chunk starves the UI thread on the tracker
                // locks for as long as the transfer runs.
                let mut reporter = crate::engine::download_tracker::ProgressReporter::new(
                    download_ticket,
                    tile_id.clone(),
                );
                const MAX_LANDCOVER_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
                loop {
                    use std::io::Read;
                    match resp.read(&mut buffer) {
                        Ok(0) => break,
                        Ok(n) => {
                            bytes.extend_from_slice(&buffer[..n]);
                            downloaded += n;
                            if downloaded > MAX_LANDCOVER_DOWNLOAD_BYTES {
                                eprintln!(
                                    "[LandCover] Download exceeded maximum permitted size of 256 MB"
                                );
                                failure = Some("The NLCD response exceeded 256 MiB.".to_owned());
                                break;
                            }
                            if !reporter.tick(downloaded) {
                                crate::engine::download_tracker::unregister_download(&tile_id);
                                return None;
                            }
                        }
                        Err(e) => {
                            eprintln!("[LandCover] Error reading response: {:?}", e);
                            failure = Some(e.to_string());
                            break;
                        }
                    }
                }
                reporter.finish(downloaded);

                if let Some(error) = failure {
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id, error,
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tile_id.clone());
                    return None;
                }

                if let Ok(patched) = Self::patch_tiff_palette_to_grayscale(bytes.clone()) {
                    bytes = patched;
                }
                let temporary = path.with_extension("tmp");
                if let Err(error) = std::fs::write(&temporary, &bytes) {
                    let _ = std::fs::remove_file(&temporary);
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id,
                        format!("Could not write the NLCD cache file. {error}"),
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tile_id.clone());
                    return None;
                }
                let _mutation = crate::engine::disk_cache::mutation_guard(&path);
                if std::fs::remove_file(&path).is_ok() {
                    crate::engine::disk_cache::note_file_removed(&path);
                }
                if let Err(error) = std::fs::rename(&temporary, &path) {
                    let _ = std::fs::remove_file(&temporary);
                    crate::engine::download_tracker::mark_download_failed_with_detail(
                        &tile_id,
                        format!("Could not publish the NLCD cache file. {error}"),
                    );
                    self.failed_tiles
                        .write()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(tile_id.clone());
                    return None;
                }
                crate::engine::download_tracker::unregister_download(&tile_id);
                crate::engine::disk_cache::note_file_written(&path, bytes.len() as u64);
                eprintln!("[LandCover] Downloaded, patched, and cached {}.", tile_id);
            }

            let load_result = Self::load_tile_from_disk(&path);
            if load_result.is_none() {
                let _ = std::fs::remove_file(&path);
                self.failed_tiles
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(tile_id.clone());
                return None;
            }

            let mut tile = load_result.unwrap();
            tile.id = tile_id;
            tile.min_lat = lat_int as f64;
            tile.max_lat = (lat_int + 1) as f64;
            tile.min_lon = lon_int as f64;
            tile.max_lon = (lon_int + 1) as f64;

            Some(Arc::new(tile))
        })();

        self.active_downloads.fetch_sub(1, Ordering::Relaxed);
        self.in_flight_downloads
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&tile_id);

        if let Some(ref tile) = result {
            let mut tiles_mut = self.tiles.write().unwrap_or_else(|e| e.into_inner());
            if !tiles_mut.contains(&tile.id) {
                tiles_mut.put(tile.id.clone(), tile.clone());
                self.data_revision.fetch_add(1, Ordering::Release);
            }
        }

        result
    }

    /// Builds a 256-entry palette-index -> NLCD-class table from a TIFF
    /// ColorMap tag, or `None` if the palette does not look like an NLCD
    /// legend.
    ///
    /// The tag stores every red sample, then every green, then every blue,
    /// nominally scaled to the full u16 range.
    fn palette_index_lut(color_map: &[u16]) -> Option<[u8; 256]> {
        let entries = color_map.len() / 3;
        if !(2..=256).contains(&entries) || !color_map.len().is_multiple_of(3) {
            return None;
        }

        // Some writers leave 8-bit palettes unscaled; only shift when the tag
        // actually uses the wide range.
        let scaled_to_u16 = color_map.iter().any(|&sample| sample > 255);
        let channel = |sample: u16| -> u8 {
            if scaled_to_u16 {
                (sample >> 8) as u8
            } else {
                sample as u8
            }
        };

        let (reds, rest) = color_map.split_at(entries);
        let (greens, blues) = rest.split_at(entries);

        let mut lut = [0u8; 256];
        let mut recovered = std::collections::HashSet::new();
        // Index 0 is the nodata/background slot in every NLCD product, and its
        // white fill sits close enough to the shore color to mis-match.
        for (index, ((red, green), blue)) in reds.iter().zip(greens).zip(blues).enumerate().skip(1)
        {
            let rgb = [channel(*red), channel(*green), channel(*blue)];
            if let Some(class) = nearest_nlcd_class(rgb) {
                lut[index] = class;
                recovered.insert(class);
            }
        }

        (recovered.len() >= MIN_RECOVERED_PALETTE_CLASSES).then_some(lut)
    }

    /// Loads the *entire* GeoTIFF tile into memory.
    /// Eliminates the need for chunk-level locks and GDAL entirely.
    ///
    /// Bounds are left zero for the caller to fill from the file name. A legacy palette-indexed
    /// file is rewritten in place to grayscale, and palette indices are remapped to NLCD class
    /// values. `None` for oversized, malformed or unsupported files.
    fn load_tile_from_disk(path: &PathBuf) -> Option<LandCoverTile> {
        // Keeps the disk budget's LRU ordering aware of tiles that are read
        // again without being re-downloaded.
        crate::engine::disk_cache::touch(path);
        const MAX_LANDCOVER_FILE_BYTES: u64 = 256 * 1024 * 1024;
        if let Ok(meta) = std::fs::metadata(path)
            && meta.len() > MAX_LANDCOVER_FILE_BYTES
        {
            eprintln!(
                "[LandCover] File on disk exceeds maximum permitted size of 256 MB: {:?}",
                path
            );
            return None;
        }
        let mut file_data = match std::fs::read(path) {
            Ok(d) => d,
            Err(e) => {
                eprintln!("File::read failed: {:?}", e);
                return None;
            }
        };

        if let Ok(patched) = Self::patch_tiff_palette_to_grayscale(file_data.clone()) {
            eprintln!("[LandCover] Patching TIFF on disk to grayscale: {:?}", path);
            if let Err(e) = std::fs::write(path, &patched) {
                eprintln!("Failed to write patched TIFF back to disk: {:?}", e);
            }
            file_data = patched;
        }

        let cursor = std::io::Cursor::new(file_data);
        let mut decoder = tiff::decoder::Decoder::new(cursor).ok()?;
        let mut limits = tiff::decoder::Limits::default();
        limits.decoding_buffer_size = 128 * 1024 * 1024;
        limits.intermediate_buffer_size = 128 * 1024 * 1024;
        decoder = decoder.with_limits(limits);

        let (width, height) = decoder.dimensions().ok()?;
        const MAX_NLCD_DIMENSION: u32 = 8192;
        const MAX_NLCD_SAMPLES: u64 = 3600 * 3600 * 4;
        if width == 0 || height == 0 || width > MAX_NLCD_DIMENSION || height > MAX_NLCD_DIMENSION {
            eprintln!(
                "[LandCover] Implausible TIFF dimensions ({width}x{height}) in {:?}",
                path
            );
            return None;
        }
        if (width as u64) * (height as u64) > MAX_NLCD_SAMPLES {
            eprintln!(
                "[LandCover] Raster exceeds maximum sample limit in {:?}",
                path
            );
            return None;
        }

        // Read before decoding: the palette survives the grayscale patch above
        // and is the only record of what the compacted WMS indices mean.
        let palette_lut = decoder
            .get_tag_u16_vec(tiff::tags::Tag::ColorMap)
            .ok()
            .and_then(|color_map| Self::palette_index_lut(&color_map));

        // Decode the entire raster array in one shot
        let mut image_data = match decoder.read_image().ok()? {
            tiff::decoder::DecodingResult::U8(v) => v,
            tiff::decoder::DecodingResult::U16(v) => v.into_iter().map(|x| x as u8).collect(),
            _ => {
                eprintln!("[LandCover] Unsupported TIFF format (Expected U8 or U16)");
                return None;
            }
        };

        match palette_lut {
            Some(lut) => {
                for pixel in image_data.iter_mut() {
                    *pixel = lut[*pixel as usize];
                }
            }
            None => eprintln!(
                "[LandCover] {:?} has no recognizable NLCD palette; using raw pixel values.",
                path
            ),
        }

        Some(LandCoverTile {
            id: String::new(),
            min_lon: 0.0, // Values injected by caller
            min_lat: 0.0,
            max_lon: 0.0,
            max_lat: 0.0,
            width,
            height,
            data: image_data,
        })
    }

    // Profile APIs keep endpoints and cancellation state explicit because
    // they are shared by several propagation engines with different owners.
    /// Clutter heights in meters sampled at `points` evenly spaced positions along the segment.
    /// Empty if canceled (`cancel_flag` differs from `active_version`).
    #[allow(dead_code, clippy::too_many_arguments)]
    pub fn generate_clutter_profile(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        config: &LandCoverConfig,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<f64> {
        self.generate_class_profile(lat1, lon1, lat2, lon2, points, cancel_flag, active_version)
            .into_iter()
            .map(|class_value| config.clutter_height(class_value))
            .collect()
    }

    /// Raw class values at `points` evenly spaced positions from endpoint to endpoint, using
    /// only already-loaded tiles (no downloads). 0 means no data. Returns an empty vector for
    /// `points == 0` or when canceled. The straight lat/lon interpolation does not handle
    /// segments crossing the antimeridian; see `generate_class_profile_cached_worker`.
    #[allow(clippy::too_many_arguments)]
    pub fn generate_class_profile(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<u8> {
        self.generate_class_profile_cancellable(lat1, lon1, lat2, lon2, points, &|index| {
            index.is_multiple_of(10)
                && cancel_flag.is_some_and(|flag| {
                    flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                })
        })
    }

    pub(crate) fn generate_class_profile_cancellable(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_at_sample: &dyn Fn(usize) -> bool,
    ) -> Vec<u8> {
        let mut profile = Vec::with_capacity(points);
        if points == 0 {
            return profile;
        }

        let relevant_tiles: Vec<Arc<LandCoverTile>> = {
            let tiles = self.tiles.read().unwrap_or_else(|e| e.into_inner());
            tiles
                .iter()
                .map(|(_, tile)| tile)
                .filter(|tile| {
                    let min_lat = lat1.min(lat2) - 0.01;
                    let max_lat = lat1.max(lat2) + 0.01;
                    let min_lon = lon1.min(lon2) - 0.01;
                    let max_lon = lon1.max(lon2) + 0.01;
                    tile.max_lat >= min_lat
                        && tile.min_lat <= max_lat
                        && tile.max_lon >= min_lon
                        && tile.min_lon <= max_lon
                })
                .cloned()
                .collect()
        };

        let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
        for i in 0..points {
            if cancel_at_sample(i) {
                return Vec::new();
            }
            let t = i as f64 / (points.max(2) - 1) as f64;
            let lat = lat1 + (lat2 - lat1) * t;
            let lon_interp = lon1 + longitude_delta * t;
            let lon = if (-180.0..180.0).contains(&lon_interp) {
                lon_interp
            } else {
                (lon_interp + 180.0).rem_euclid(360.0) - 180.0
            };

            let mut class = 0u8;
            for tile in &relevant_tiles {
                if tile.contains(lat, lon) {
                    class = tile.get_pixel(lat, lon);
                    break;
                }
            }
            if class == 0 {
                class = self
                    .categorical_sample(lat, lon)
                    .and_then(|s| s.mapped_class)
                    .map(|c| c as u8)
                    .unwrap_or(0);
            }
            profile.push(class);
        }

        profile
    }

    /// Worker-only cached profile sampling for full coverage. Claim every
    /// sampled NLCD degree tile before reading pixels and retain the Arcs until
    /// the profile is complete, even if other workers evict their LRU entries.
    /// Missing cached tiles never trigger a download.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn generate_class_profile_cached_worker(
        &self,
        lat1: f64,
        lon1: f64,
        lat2: f64,
        lon2: f64,
        points: usize,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> Vec<u8> {
        if crate::engine::terrain::is_main_thread() {
            return self.generate_class_profile(
                lat1,
                lon1,
                lat2,
                lon2,
                points,
                cancel_flag,
                active_version,
            );
        }
        let active = || {
            cancel_flag.is_none_or(|flag| flag.load(Ordering::Relaxed) == active_version)
                && crate::engine::download_tracker::current_task_active()
        };
        let longitude_delta = (lon2 - lon1 + 180.0).rem_euclid(360.0) - 180.0;
        let location = |i: usize| {
            let t = i as f64 / (points.max(2) - 1) as f64;
            let longitude = lon1 + longitude_delta * t;
            let longitude = if (-180.0..180.0).contains(&longitude) {
                longitude
            } else {
                (longitude + 180.0).rem_euclid(360.0) - 180.0
            };
            (lat1 + (lat2 - lat1) * t, longitude)
        };
        let global_tiles = self
            .global_tiles
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let mut claimed = HashMap::new();
        for i in 0..points {
            if !active() {
                return Vec::new();
            }
            let (lat, lon) = location(i);
            claimed
                .entry((lat.floor() as i32, lon.floor() as i32))
                .or_insert_with(|| {
                    // The loader can fall back to a WorldCover crop. Crops
                    // overlap within a degree, so resolve their registration
                    // priority for each sample rather than pinning the crop
                    // selected for this degree's first point.
                    self.load_cached_tile_for_point_arc(lat, lon)
                        .filter(|tile| tile.id.starts_with("nlcd_"))
                });
        }
        let global_contains = |tile: &LandCoverTile, lat: f64, lon: f64| {
            // Registered WorldCover uses the native crop's half-open pixel
            // boundary convention (west-closed, north-closed) and its already-mapped RF class values.
            lon >= tile.min_lon && lon < tile.max_lon && lat > tile.min_lat && lat <= tile.max_lat
        };
        let mut profile = Vec::with_capacity(points);
        for i in 0..points {
            if !active() {
                return Vec::new();
            }
            let (lat, lon) = location(i);
            let class = claimed
                .get(&(lat.floor() as i32, lon.floor() as i32))
                .and_then(|tile: &Option<Arc<LandCoverTile>>| tile.as_ref())
                .filter(|tile| tile.contains(lat, lon))
                .map(|tile| tile.get_pixel(lat, lon))
                .unwrap_or(0);
            let class = if class == 0 {
                global_tiles
                    .iter()
                    .find(|tile| global_contains(tile, lat, lon))
                    .map(|tile| tile.get_pixel(lat, lon))
                    .unwrap_or(0)
            } else {
                class
            };
            profile.push(class);
        }
        profile
    }

    /// Area-weighted NLCD histogram for a circular annulus around a site.
    ///
    /// Pixel rectangles are intersected with the circles in a local tangent
    /// plane, so boundary pixels contribute only their actual overlap. Unknown
    /// and NoData pixels remain in the requested denominator but are excluded
    /// from the class areas, which lets callers report honest coverage.
    pub fn ambient_noise_area_histogram(
        &self,
        lat: f64,
        lon: f64,
        inner_radius_m: f64,
        outer_radius_m: f64,
        cancel_flag: Option<&std::sync::atomic::AtomicU64>,
        active_version: u64,
    ) -> crate::engine::ambient_noise::LandCoverAreaHistogram {
        use crate::engine::ambient_noise::LandCoverAreaHistogram;

        let inner_radius_m = inner_radius_m.max(0.0).min(outer_radius_m.max(0.0));
        let outer_radius_m = outer_radius_m.max(inner_radius_m);
        let requested_area_m2 = std::f64::consts::PI
            * (outer_radius_m * outer_radius_m - inner_radius_m * inner_radius_m);
        let mut histogram = LandCoverAreaHistogram {
            area_by_class_m2: HashMap::new(),
            requested_area_m2,
        };
        if !lat.is_finite()
            || !lon.is_finite()
            || outer_radius_m <= 0.0
            || !outer_radius_m.is_finite()
        {
            return histogram;
        }

        let meters_per_lat_degree = 111_320.0;
        let meters_per_lon_degree = meters_per_lat_degree * lat.to_radians().cos().abs().max(0.01);
        let latitude_radius = outer_radius_m / meters_per_lat_degree;
        let longitude_radius = outer_radius_m / meters_per_lon_degree;
        let south = (lat - latitude_radius).max(-90.0);
        let north = (lat + latitude_radius).min(90.0);
        let west = (lon - longitude_radius).max(-180.0);
        let east = (lon + longitude_radius).min(180.0);

        // This routine is called by propagation workers. Fetching here keeps a
        // cold cache from silently looking like zero-density land cover.
        let mut relevant_tiles = Vec::new();
        for tile_lon in west.floor() as i32..=east.floor() as i32 {
            for tile_lat in south.floor() as i32..=north.floor() as i32 {
                if let Some(flag) = cancel_flag
                    && flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                {
                    return histogram;
                }
                if let Some(tile) = self.fetch_tile_for_point(
                    (tile_lat as f64 + 0.5).clamp(-89.999_999, 89.999_999),
                    (tile_lon as f64 + 0.5).clamp(-179.999_999, 179.999_999),
                ) && !relevant_tiles
                    .iter()
                    .any(|existing: &Arc<LandCoverTile>| existing.id == tile.id)
                {
                    relevant_tiles.push(tile);
                }
            }
        }

        if let Ok(global) = self.global_tiles.read() {
            for tile in global.iter().filter(|t| {
                t.max_lat >= south && t.min_lat <= north && t.max_lon >= west && t.min_lon <= east
            }) {
                if !relevant_tiles.iter().any(|t| t.id == tile.id) {
                    relevant_tiles.push(tile.clone());
                }
            }
        }
        let mut visited_pixels = 0usize;
        for tile in relevant_tiles {
            let pixel_lon = (tile.max_lon - tile.min_lon) / tile.width.max(1) as f64;
            let pixel_lat = (tile.max_lat - tile.min_lat) / tile.height.max(1) as f64;
            let col_start = (((west - tile.min_lon) / pixel_lon).floor() as i64)
                .clamp(0, tile.width.saturating_sub(1) as i64) as u32;
            let col_end = (((east - tile.min_lon) / pixel_lon).floor() as i64)
                .clamp(0, tile.width.saturating_sub(1) as i64) as u32;
            let row_start = (((tile.max_lat - north) / pixel_lat).floor() as i64)
                .clamp(0, tile.height.saturating_sub(1) as i64) as u32;
            let row_end = (((tile.max_lat - south) / pixel_lat).floor() as i64)
                .clamp(0, tile.height.saturating_sub(1) as i64) as u32;

            for row in row_start..=row_end {
                let north_edge = tile.max_lat - row as f64 * pixel_lat;
                let south_edge = north_edge - pixel_lat;
                let y0 = (south_edge - lat) * meters_per_lat_degree;
                let y1 = (north_edge - lat) * meters_per_lat_degree;
                for col in col_start..=col_end {
                    visited_pixels += 1;
                    if visited_pixels.is_multiple_of(256)
                        && let Some(flag) = cancel_flag
                        && flag.load(std::sync::atomic::Ordering::Relaxed) != active_version
                    {
                        return histogram;
                    }
                    let west_edge = tile.min_lon + col as f64 * pixel_lon;
                    if tile.id.starts_with("worldcover-") {
                        let sample_lat = (south_edge + north_edge) * 0.5;
                        let sample_lon = west_edge + pixel_lon * 0.5;
                        if self
                            .categorical_sample(sample_lat, sample_lon)
                            .is_some_and(|sample| {
                                sample.provider == LandCoverProvider::Nlcd2021
                                    || sample
                                        .source_sha256
                                        .as_ref()
                                        .is_some_and(|id| !tile.id.ends_with(id))
                            })
                        {
                            continue;
                        }
                    }

                    let east_edge = west_edge + pixel_lon;
                    let x0 = (west_edge - lon) * meters_per_lon_degree;
                    let x1 = (east_edge - lon) * meters_per_lon_degree;
                    let outer_area =
                        circle_rectangle_intersection_area_m2(x0, y0, x1, y1, outer_radius_m);
                    if outer_area <= 0.0 {
                        continue;
                    }
                    let inner_area =
                        circle_rectangle_intersection_area_m2(x0, y0, x1, y1, inner_radius_m);
                    let area = (outer_area - inner_area).max(0.0);
                    let index = (row * tile.width + col) as usize;
                    let class = tile.data.get(index).copied().unwrap_or(0);
                    if class != 0 && LandCoverClass::from_value(class) != LandCoverClass::NoData {
                        *histogram.area_by_class_m2.entry(class).or_default() += area;
                    }
                }
            }
        }
        histogram
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coverage_prefetch_rejects_nonfinite_discs() {
        for disc in [
            (f64::NAN, -122.5, 100.0),
            (47.5, f64::INFINITY, 100.0),
            (47.5, -122.5, f64::INFINITY),
            (91.0, -122.5, 100.0),
            (47.5, -181.0, 100.0),
            (47.5, -122.5, -1.0),
        ] {
            assert!(coverage_prefetch_keys(&[disc], &|| false).is_empty());
        }
    }

    #[test]
    fn coverage_prefetch_cancellation_stops_candidate_enumeration() {
        assert!(coverage_prefetch_keys(&[(47.5, -122.5, 100.0)], &|| true).is_empty());
    }

    #[test]
    fn coverage_prefetch_preserves_normal_discs_and_bounds_extreme_radii() {
        let keys = coverage_prefetch_keys(&[(47.5, -122.5, 100.0); 2], &|| false);
        assert_eq!(keys, [(-123, 47)].into());
        assert!(coverage_prefetch_keys(&[(0.0, 0.0, 100.0)], &|| false).is_empty());
        let keys = coverage_prefetch_keys(&[(47.5, -122.5, f64::MAX)], &|| false);
        assert_eq!(keys.len(), 1534);
        assert!(
            keys.iter()
                .all(|(lon, lat)| (-125..-66).contains(lon) && (24..50).contains(lat))
        );
    }

    #[test]
    fn coverage_prefetch_checks_cancellation_inside_a_disc() {
        let checks = std::cell::Cell::new(0);
        let keys = coverage_prefetch_keys(&[(47.5, -122.5, 500_000.0)], &|| {
            checks.set(checks.get() + 1);
            checks.get() == 4
        });
        assert!(keys.is_empty());
        assert_eq!(checks.get(), 4);
    }

    #[test]
    fn coverage_prefetch_claim_blocks_queued_duplicates_and_releases_on_worker_exit() {
        let active = Arc::new(AtomicBool::new(false));
        let claim = CoveragePrefetchClaim::try_start(&active).unwrap();
        let (release, held) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            held.recv().unwrap();
            drop(claim);
        });
        assert!(CoveragePrefetchClaim::try_start(&active).is_none());
        release.send(()).unwrap();
        worker.join().unwrap();
        assert!(CoveragePrefetchClaim::try_start(&active).is_some());
    }

    #[test]
    fn worldcover_cache_identity_refuses_an_incomplete_publication() {
        let root = tempfile::tempdir().unwrap();
        let manager = Arc::new(LandCoverManager::new(Some(root.path().to_path_buf())));
        let held_tiles = manager
            .global_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let worker_manager = manager.clone();
        let worker = std::thread::spawn(move || {
            worker_manager.apply_worldcover(PreparedWorldCover {
                sources: Vec::new(),
                tiles: Vec::new(),
                rasters: Vec::new(),
            })
        });
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while manager.global_rasters.revision() == 0 && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        let fingerprint = manager.registered_source_fingerprint();
        drop(held_tiles);
        worker.join().unwrap().unwrap();
        assert!(
            fingerprint.is_none(),
            "mapped tiles have not been published yet"
        );
        assert!(manager.registered_source_fingerprint().is_some());
    }

    #[test]
    fn coverage_preparation_keys_cover_disc_edges_and_share_nlcd_cells() {
        let root = tempfile::tempdir().unwrap();
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        let keys = LandCoverManager::coverage_preparation_keys(
            &[(47.0, -122.0, 100.0), (47.0, -122.0, 100.0)],
            &std::sync::atomic::AtomicU64::new(1),
            1,
        );
        assert_eq!(keys.len(), 2);
        assert_eq!(
            keys[0],
            vec![(-123, 46), (-123, 47), (-122, 46), (-122, 47)]
        );
        assert_eq!(keys[0], keys[1]);
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn coverage_preparation_keys_reject_outside_us_and_cancelled_work() {
        let root = tempfile::tempdir().unwrap();
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        let cancel = std::sync::atomic::AtomicU64::new(1);
        let keys = LandCoverManager::coverage_preparation_keys(
            &[(48.0, 8.0, 100_000.0), (71.0, -150.0, 100_000.0)],
            &cancel,
            1,
        );
        assert_eq!(keys, vec![vec![], vec![]]);
        cancel.store(2, Ordering::Relaxed);
        assert_eq!(
            LandCoverManager::coverage_preparation_keys(&[(47.0, -122.0, 100.0)], &cancel, 1),
            vec![vec![]]
        );
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn circle_pixel_intersection_counts_partial_area() {
        let quarter = circle_rectangle_intersection_area_m2(0.0, 0.0, 2.0, 2.0, 1.0);
        assert!((quarter - std::f64::consts::PI / 4.0).abs() < 1e-9);
        let full = circle_rectangle_intersection_area_m2(-0.25, -0.25, 0.25, 0.25, 1.0);
        assert!((full - 0.25).abs() < 1e-9);
        let none = circle_rectangle_intersection_area_m2(2.0, 2.0, 3.0, 3.0, 1.0);
        assert!(none.abs() < 1e-12);
    }

    #[test]
    fn palette_patch_rejects_truncated_ifd_headers() {
        let classic = [b'I', b'I', 42, 0, 7, 0, 0, 0];
        assert_eq!(
            LandCoverManager::patch_tiff_palette_to_grayscale(classic.to_vec()),
            Err("Invalid IFD offset")
        );

        let mut big = vec![0_u8; 16];
        big[0..2].copy_from_slice(b"II");
        big[2..4].copy_from_slice(&43_u16.to_le_bytes());
        big[8..16].copy_from_slice(&15_u64.to_le_bytes());
        assert_eq!(
            LandCoverManager::patch_tiff_palette_to_grayscale(big),
            Err("Invalid IFD offset")
        );
    }

    /// Builds a ColorMap tag from a list of RGB entries, matching the TIFF
    /// layout (all reds, then greens, then blues, scaled to u16).
    fn color_map_tag(entries: &[[u8; 3]]) -> Vec<u16> {
        let mut tag = Vec::with_capacity(entries.len() * 3);
        for channel in 0..3 {
            tag.extend(entries.iter().map(|rgb| (rgb[channel] as u16) * 257));
        }
        tag
    }

    /// The palette GeoServer actually returns for
    /// `mrlc_display:NLCD_2021_Land_Cover_L48`: a white background followed by
    /// the legend compacted into indices 1..=21.
    fn wms_palette() -> Vec<[u8; 3]> {
        let mut entries = vec![[255, 255, 255]];
        entries.extend(NLCD_LEGEND_COLORS.iter().map(|(rgb, _)| *rgb));
        entries
    }

    #[test]
    fn compacted_wms_palette_indices_resolve_to_nlcd_classes() {
        let lut = LandCoverManager::palette_index_lut(&color_map_tag(&wms_palette()))
            .expect("the MRLC WMS palette should be recognized");

        assert_eq!(lut[0], 0, "the background slot must stay NoData");
        // Index 10 dominates Pacific Northwest tiles and is Evergreen Forest,
        // not the unknown value that previously fell through to NoData.
        assert_eq!(lut[10], 42);
        // Index 11 rendered as Open Water before the remap; it is Mixed Forest.
        assert_eq!(lut[11], 43);
        assert_eq!(lut[1], 11);
        assert_eq!(lut[21], 95);
        assert_eq!(lut[8], 31, "unconsolidated shore is modeled as barren land");
        assert!(
            lut[22..].iter().all(|&class| class == 0),
            "slots past the legend must remain NoData"
        );
    }

    #[test]
    fn native_nlcd_palettes_remap_to_themselves() {
        // A real NLCD product indexes its colormap by class code, so the table
        // must be an identity map over the classes it defines.
        let mut entries = vec![[0u8, 0, 0]; 256];
        for (rgb, class) in NLCD_LEGEND_COLORS {
            entries[*class as usize] = *rgb;
        }

        let lut = LandCoverManager::palette_index_lut(&color_map_tag(&entries))
            .expect("a native NLCD palette should be recognized");

        for (_, class) in NLCD_LEGEND_COLORS {
            assert_eq!(lut[*class as usize], *class);
        }
        assert_eq!(lut[0], 0);
    }

    /// Writes a tile in the exact on-disk shape a cached MRLC download has:
    /// 8-bit grayscale samples (the palette patch already applied) that still
    /// carry the compacted WMS ColorMap. `columns` holds one palette index per
    /// column, repeated down every row.
    fn write_wms_tile(path: &std::path::Path, columns: &[u8]) {
        use tiff::encoder::{TiffEncoder, colortype};

        let width = columns.len() as u32;
        let height = 4u32;
        let mut pixels = Vec::with_capacity((width * height) as usize);
        for _ in 0..height {
            pixels.extend_from_slice(columns);
        }

        let mut file = std::fs::File::create(path).expect("tile file should be creatable");
        let mut encoder = TiffEncoder::new(&mut file).expect("encoder should initialize");
        let mut image = encoder
            .new_image::<colortype::Gray8>(width, height)
            .expect("image should initialize");
        image
            .encoder()
            .write_tag(
                tiff::tags::Tag::ColorMap,
                color_map_tag(&wms_palette()).as_slice(),
            )
            .expect("the colormap should be writable");
        image.write_data(&pixels).expect("pixels should be written");
    }

    #[test]
    fn cached_worker_profiles_pin_tiles_across_lru_eviction_without_downloads() {
        let root = tempfile::tempdir().unwrap();
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        for longitude in -123..=-91 {
            let (id, _, _) = LandCoverManager::get_nlcd_tile_id(47.5, longitude as f64 + 0.5);
            write_wms_tile(&root.path().join(format!("{id}.tif")), &[10]);
            manager.load_cached_tile_for_point(47.5, longitude as f64 + 0.5);
        }
        assert!(manager.loaded_tile_for_point(47.5, -122.5).is_none());
        let classes =
            manager.generate_class_profile_cached_worker(47.5, -122.5, 47.5, -90.5, 33, None, 0);
        assert_eq!(classes, vec![42; 33]);
        assert_eq!(
            classes
                .into_iter()
                .map(|class| LandCoverConfig::default().clutter_height(class))
                .collect::<Vec<_>>(),
            vec![25.0; 33]
        );
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
        assert!(
            manager
                .generate_class_profile_cached_worker(
                    47.5,
                    -122.5,
                    47.5,
                    -90.5,
                    33,
                    Some(&std::sync::atomic::AtomicU64::new(2)),
                    1,
                )
                .is_empty()
        );
    }

    #[test]
    fn cached_worker_profiles_preserve_overlapping_worldcover_registration_order() {
        let root = tempfile::tempdir().unwrap();
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        for preferred_class in [42, 0] {
            *manager
                .global_tiles
                .write()
                .unwrap_or_else(|e| e.into_inner()) = vec![
                Arc::new(LandCoverTile {
                    id: "worldcover-preferred".into(),
                    min_lat: 0.0,
                    max_lat: 1.0,
                    min_lon: 20.4,
                    max_lon: 20.8,
                    width: 1,
                    height: 1,
                    data: vec![preferred_class],
                }),
                Arc::new(LandCoverTile {
                    id: "worldcover-wider".into(),
                    min_lat: 0.0,
                    max_lat: 1.0,
                    min_lon: 20.0,
                    max_lon: 21.0,
                    width: 1,
                    height: 1,
                    data: vec![11],
                }),
            ];
            assert_eq!(
                manager.generate_class_profile_cached_worker(0.5, 20.2, 0.5, 20.6, 2, None, 0),
                vec![11, preferred_class],
                "each point must select the first covering source, including its NoData"
            );
            assert_eq!(
                manager.generate_class_profile_cached_worker(0.5, 20.6, 0.5, 20.2, 2, None, 0),
                vec![preferred_class, 11],
                "selection must be independent of path direction"
            );
        }
        write_wms_tile(&root.path().join("nlcd_n00_e020.tif"), &[3]);
        for (start, end) in [(20.2, 20.6), (20.6, 20.2)] {
            assert_eq!(
                manager.generate_class_profile_cached_worker(0.5, start, 0.5, end, 2, None, 0),
                vec![21, 21],
                "cached NLCD retains priority over every WorldCover source"
            );
        }
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cached_worker_profiles_cross_the_dateline_through_registered_crops() {
        let root = tempfile::tempdir().unwrap();
        let manager = LandCoverManager::new(Some(root.path().to_path_buf()));
        *manager
            .global_tiles
            .write()
            .unwrap_or_else(|e| e.into_inner()) = vec![
            Arc::new(LandCoverTile {
                id: "worldcover-east".into(),
                min_lat: 0.0,
                max_lat: 1.0,
                min_lon: 179.75,
                max_lon: 180.0,
                width: 1,
                height: 1,
                data: vec![42],
            }),
            Arc::new(LandCoverTile {
                id: "worldcover-west".into(),
                min_lat: 0.0,
                max_lat: 1.0,
                min_lon: -180.0,
                max_lon: -179.75,
                width: 1,
                height: 1,
                data: vec![11],
            }),
        ];
        assert_eq!(
            manager.generate_class_profile_cached_worker(0.5, 179.8, 0.5, -179.8, 3, None, 0,),
            vec![42, 11, 11]
        );
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
    }

    /// End-to-end check of the path every link profile takes: a cached tile is
    /// decoded from disk and sampled along a great-circle traverse. This is the
    /// only place the palette remap and the profile samplers are exercised
    /// together, so it is what confirms link profiles see real land cover.
    #[test]
    fn link_profiles_sample_real_classes_and_clutter_heights() {
        let cache_dir = std::env::temp_dir().join(format!(
            "ridgecast-landcover-profile-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&cache_dir).expect("cache dir should be creatable");

        // Palette indices, not class codes: evergreen forest, open water,
        // developed high intensity, mixed forest.
        write_wms_tile(&cache_dir.join("nlcd_n47_w122.tif"), &[10, 1, 6, 11]);

        let manager = Arc::new(LandCoverManager::new(Some(cache_dir.clone())));
        // The file is already cached, so this decodes from disk without any
        // network access.
        assert!(
            manager.fetch_tile_for_point(47.5, -121.5).is_some(),
            "the cached tile should load"
        );
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);

        // Four samples landing one per column of the tile.
        let (lat, west, east) = (47.5, -121.875, -121.125);
        let classes = manager.generate_class_profile(lat, west, lat, east, 4, None, 0);
        assert_eq!(
            classes,
            vec![42, 11, 24, 43],
            "profiles must report NLCD class codes, not raw palette indices"
        );

        let config = LandCoverConfig::default();
        let clutter = manager.generate_clutter_profile(lat, west, lat, east, 4, &config, None, 0);
        assert_eq!(
            clutter,
            vec![25.0, 0.0, 20.0, 22.0],
            "evergreen forest must contribute its own 25 m of clutter"
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }

    #[test]
    fn unrelated_palettes_are_rejected_rather_than_blanked() {
        // A grayscale ramp shares no colors with the legend; remapping it would
        // erase the raster, so the decoder must keep the raw values instead.
        let ramp: Vec<[u8; 3]> = (0..=255u8).map(|v| [v, v, v]).collect();
        assert!(LandCoverManager::palette_index_lut(&color_map_tag(&ramp)).is_none());
        assert!(LandCoverManager::palette_index_lut(&[]).is_none());
    }

    #[test]
    fn unscaled_eight_bit_palettes_are_read_without_shifting() {
        let entries = wms_palette();
        let unscaled: Vec<u16> = (0..3)
            .flat_map(|channel| entries.iter().map(move |rgb| rgb[channel] as u16))
            .collect();

        let lut = LandCoverManager::palette_index_lut(&unscaled)
            .expect("an unscaled 8-bit palette should still be recognized");
        assert_eq!(lut[10], 42);
    }

    #[test]
    fn test_effective_heights() {
        let config = LandCoverConfig::default();
        let base_height = 100.0;

        // OpenWater = 11 -> clutter height = 0.0 -> effective = 100.0
        assert_eq!(base_height + config.clutter_height(11), 100.0);
        // DeciduousForest = 41 -> clutter height = 20.0 -> effective = 120.0
        assert_eq!(base_height + config.clutter_height(41), 120.0);
        // DevelopedHighIntensity = 24 -> clutter height = 20.0 -> effective = 120.0
        assert_eq!(base_height + config.clutter_height(24), 120.0);
        // CultivatedCrops = 82 -> clutter height = 2.0 -> effective = 102.0
        assert_eq!(base_height + config.clutter_height(82), 102.0);
        // NoData = 0 -> clutter height = 0.0 -> effective = 100.0
        assert_eq!(base_height + config.clutter_height(0), 100.0);
    }

    #[test]
    fn test_unknown_grayscale_values_still_add_clutter() {
        let config = LandCoverConfig::default();

        assert!(
            config.clutter_height(128) > 0.0,
            "grayscale value 128 should not be treated as zero clutter"
        );
        assert!(
            config.clutter_attenuation_rate(128) > 0.0,
            "grayscale value 128 should still contribute attenuation"
        );
        assert!(
            config.clutter_height(255) > 0.0,
            "high grayscale value should still add clutter"
        );
    }

    /// `LandCoverManager` guards in-flight NLCD fetches with its own
    /// `in_flight_downloads` set rather than the shared terrain [`Downloader`],
    /// so this stays separate from the 3DEP dedup test.
    ///
    /// Not part of the default run: it fetches a real tile from the MRLC WMS,
    /// and `download_attempts` is only incremented after
    /// `download_tracker::begin_download` hands out a ticket. That ticket comes
    /// from the process-wide `DOWNLOAD_CONTROL`, which other tests in this
    /// binary pause and take offline, so waiters that are refused a ticket
    /// retry the guard from the top and the observed count varies with
    /// scheduling. It was asserting `1` and intermittently seeing `2`.
    #[test]
    #[ignore = "fetches a real MRLC tile; attempt count races the global download control"]
    fn test_landcover_deduplication() {
        let cache_dir = std::env::temp_dir().join(format!(
            "test_lc_dedup_{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));

        let manager = Arc::new(LandCoverManager::new(Some(cache_dir.clone())));

        let lat = 47.61;
        let lon = -122.33;

        let manager_clone = manager.clone();

        let mut handles = Vec::new();
        for _ in 0..20 {
            let m = manager_clone.clone();
            handles.push(std::thread::spawn(move || {
                m.fetch_tile_for_point(lat, lon);
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        let attempts = manager
            .download_attempts
            .load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            attempts, 1,
            "Expected exactly 1 download attempt for concurrent requests for the same tile"
        );

        let _ = std::fs::remove_dir_all(&cache_dir);
    }
}

/// Separate source schema and RF mapping revisions; the latter is an approximation, not NLCD equivalence.
pub const WORLDCOVER_MAPPING_VERSION: u32 = 1;
/// Which dataset a categorical sample came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LandCoverProvider {
    Nlcd2021,
    EsaWorldCover2021V200,
}
/// One land-cover lookup with provenance. `original_class` is the provider's own code;
/// `mapped_class` is the NLCD-style class used for RF clutter (`None` if the code has no
/// crosswalk). `source_sha256` and `mapping_version` identify the WorldCover payload and
/// crosswalk revision for cache identity (NLCD samples use `None` and 0).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CategoricalSample {
    pub provider: LandCoverProvider,
    pub original_class: u8,
    pub mapped_class: Option<LandCoverClass>,
    pub source_sha256: Option<String>,
    pub mapping_version: u32,
}
/// ESA WorldCover 2021 v200 Map codes, Product User Manual v2 Table 3.
pub fn worldcover_crosswalk(code: u8) -> Option<LandCoverClass> {
    Some(match code {
        10 => LandCoverClass::MixedForest,
        20 => LandCoverClass::ShrubScrub,
        30 | 100 => LandCoverClass::GrasslandHerbaceous,
        40 => LandCoverClass::CultivatedCrops,
        50 => LandCoverClass::DevelopedMediumIntensity,
        60 => LandCoverClass::BarrenLand,
        70 => LandCoverClass::PerennialIceSnow,
        80 => LandCoverClass::OpenWater,
        90 => LandCoverClass::EmergentHerbaceousWetlands,
        95 => LandCoverClass::WoodyWetlands,
        _ => return None,
    })
}

#[cfg(test)]
mod outside_provider_tests {
    #[test]
    fn absent_global_crops_outside_conus_never_query_us_wms() {
        let root = tempfile::tempdir().unwrap();
        let manager = super::LandCoverManager::new(Some(root.path().join("cover")));
        for (lat, lon) in [(1.95, 20.05), (48., 8.), (-20., 130.)] {
            assert!(manager.fetch_tile_for_point(lat, lon).is_none());
        }
        assert_eq!(
            manager
                .download_attempts
                .load(std::sync::atomic::Ordering::Relaxed),
            0
        );
    }
}
#[cfg(test)]
mod worldcover_tests {
    use super::*;
    fn fixture(path: &std::path::Path) {
        use tiff::encoder::{TiffEncoder, colortype::Gray8};
        use tiff::tags::Tag;
        let mut f = std::fs::File::create(path).unwrap();
        let mut e = TiffEncoder::new(&mut f).unwrap();
        let mut im = e.new_image::<Gray8>(2, 2).unwrap();
        im.encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[0.1, 0.1, 0.][..])
            .unwrap();
        im.encoder()
            .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., 20., 2., 0.][..])
            .unwrap();
        im.encoder()
            .write_tag(
                Tag::GeoKeyDirectoryTag,
                &[
                    1u16, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326,
                ][..],
            )
            .unwrap();
        im.write_data(&[80, 10, 254, 70]).unwrap();
    }
    #[test]
    fn bounded_global_sampling_preserves_original_unknowns_boundaries_and_nlcd_priority() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("map.tif");
        fixture(&p);
        let c = crate::export_job::ExportControl::default();
        let raster = crate::engine::local_raster::import(
            &p,
            d.path(),
            crate::engine::local_raster::RasterRole::EsaWorldCover2021,
            "categorical",
            "ESA WorldCover 2021 v200",
            &c,
        )
        .unwrap();
        let manager = LandCoverManager::new(Some(d.path().join("cover")));
        manager
            .configure_worldcover(std::slice::from_ref(&raster.source), &c)
            .unwrap();
        let second_root = tempfile::tempdir().unwrap();
        let replacement = manager
            .prepare_cache_replacement(
                second_root.path().join("cover"),
                std::slice::from_ref(&raster.source),
            )
            .unwrap();
        assert_eq!(
            replacement
                .categorical_sample(1.95, 20.05)
                .unwrap()
                .original_class,
            80
        );
        assert!(Arc::ptr_eq(
            &manager.global_rasters.get(&raster.source).unwrap(),
            &replacement.global_rasters.get(&raster.source).unwrap(),
        ));
        let sample = manager.categorical_sample(1.95, 20.05).unwrap();
        assert_eq!(sample.original_class, 80);
        assert_eq!(sample.mapped_class, Some(LandCoverClass::OpenWater));
        assert_eq!(sample.provider, LandCoverProvider::EsaWorldCover2021V200);
        let unknown = manager.categorical_sample(1.85, 20.05).unwrap();
        assert_eq!(unknown.original_class, 254);
        assert!(unknown.mapped_class.is_none());
        assert!(manager.categorical_sample(1.95, 19.99).is_none());
        assert_eq!(
            manager.generate_class_profile(1.95, 20.05, 1.95, 20.15, 2, None, 0),
            vec![11, 43]
        );
        assert_eq!(
            manager.generate_class_profile_cached_worker(1.95, 20.05, 1.95, 20.15, 2, None, 0),
            vec![11, 43]
        );
        assert_eq!(
            manager.generate_class_profile_cached_worker(1.85, 20.05, 1.85, 20.15, 2, None, 0),
            vec![0, 12],
            "unknown WorldCover classes stay unknown and ice keeps its RF mapping"
        );
        assert_eq!(
            manager.generate_class_profile_cached_worker(1.95, 20.2, 1.95, 20.2, 1, None, 0),
            vec![0],
            "the native WorldCover crop excludes its east pixel edge"
        );
        assert_eq!(manager.download_attempts.load(Ordering::Relaxed), 0);
        let (id, south, west) = LandCoverManager::get_nlcd_tile_id(1.95, 20.05);
        manager
            .tiles
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .put(
                id.clone(),
                Arc::new(LandCoverTile {
                    id,
                    width: 1,
                    height: 1,
                    data: vec![21],
                    min_lat: south as f64,
                    max_lat: south as f64 + 1.,
                    min_lon: west as f64,
                    max_lon: west as f64 + 1.,
                }),
            );
        assert_eq!(
            manager.categorical_sample(1.95, 20.05).unwrap().provider,
            LandCoverProvider::Nlcd2021
        );
        assert_eq!(
            manager.generate_class_profile_cached_worker(1.95, 20.05, 1.95, 20.15, 2, None, 0),
            vec![21, 21],
            "NLCD retains priority over the mapped WorldCover crop"
        );
        c.cancel();
        assert!(manager.configure_worldcover(&[], &c).is_err());
    }
    #[test]
    fn all_classes_and_unknowns_keep_explicit_mapping() {
        for code in [10, 20, 30, 40, 50, 60, 70, 80, 90, 95, 100] {
            assert!(worldcover_crosswalk(code).is_some());
        }
        assert!(worldcover_crosswalk(0).is_none());
        assert!(worldcover_crosswalk(255).is_none());
        assert_eq!(worldcover_crosswalk(80), Some(LandCoverClass::OpenWater));
        assert_eq!(
            worldcover_crosswalk(70),
            Some(LandCoverClass::PerennialIceSnow)
        );
    }

    #[test]
    fn load_tile_from_disk_rejects_empty_or_non_tiff() {
        let temp = tempfile::tempdir().unwrap();
        let invalid = temp.path().join("invalid.tif");
        std::fs::write(&invalid, b"not a real tiff file").unwrap();
        assert!(LandCoverManager::load_tile_from_disk(&invalid).is_none());
    }

    #[test]
    fn water_coverage_clamps_to_edge_cells_without_importing_interior_land() {
        let tile = LandCoverTile {
            id: "shoreline-edge".into(),
            width: 2,
            height: 2,
            data: vec![11, 41, 41, 41],
            min_lat: 47.0,
            max_lat: 48.0,
            min_lon: -122.0,
            max_lon: -121.0,
        };
        for (lat, lon, expected) in [
            (48.0, -122.0, 1.0),
            (47.75, -122.0, 1.0),
            (48.0, -121.75, 1.0),
            (47.5, -122.0, 0.5),
            (48.0, -121.5, 0.5),
            (47.0, -121.0, 0.0),
        ] {
            assert_eq!(
                tile.water_coverage(lat, lon),
                Some(expected),
                "{lat}, {lon}"
            );
        }
    }

    #[test]
    fn water_coverage_interpolates_smoothly_across_shoreline() {
        let tile = LandCoverTile {
            id: "test".into(),
            width: 2,
            height: 2,
            // row 0: water (11), water (11)
            // row 1: forest (41), forest (41)
            data: vec![11, 11, 41, 41],
            min_lat: 47.0,
            max_lat: 48.0,
            min_lon: -122.0,
            max_lon: -121.0,
        };

        // Center of row 0 (north) should be 1.0 (water)
        let north_sample = tile.water_coverage(47.75, -121.5).unwrap();
        assert!((north_sample - 1.0).abs() < 1e-6);

        // Center of row 1 (south) should be 0.0 (land)
        let south_sample = tile.water_coverage(47.25, -121.5).unwrap();
        assert!(south_sample.abs() < 1e-6);

        // Midpoint should be 0.5
        let mid_sample = tile.water_coverage(47.5, -121.5).unwrap();
        assert!((mid_sample - 0.5).abs() < 1e-6);

        // Outside tile bounds returns None
        assert!(tile.water_coverage(46.0, -121.5).is_none());
    }
}
