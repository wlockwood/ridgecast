use serde::{Deserialize, Serialize};
use std::collections::HashMap;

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
            31 | 32 => Self::BarrenLand,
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

    /// Representative clutter height in meters for RidgeCast's categorical model.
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

    /// Default material occupancy factor in percent for the categorical loss model.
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

    /// Maximum finite clutter height across all classes and configured overrides, or `None` if
    /// any configured height is non-finite. Returns `Some(0.0)` when clutter is disabled.
    pub fn max_clutter_height(&self) -> Option<f64> {
        if !self.enabled {
            return Some(0.0);
        }
        let mut max_height = 0.0_f64;
        for class in LandCoverClass::all() {
            let h = self.clutter_height(*class as u8);
            if !h.is_finite() {
                return None;
            }
            max_height = max_height.max(h);
        }
        for &h in self.clutter_heights.values() {
            if !h.is_finite() {
                return None;
            }
            max_height = max_height.max(h);
        }
        Some(max_height)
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

/// Separate source schema and RF mapping revisions; the latter is an approximation, not NLCD equivalence.
pub const WORLDCOVER_MAPPING_VERSION: u32 = 2;
/// Which dataset a categorical sample came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LandCoverProvider {
    Nlcd2021,
    Nlcd2016Alaska,
    Nlcd2001Hawaii,
    EsaWorldCover2021V200,
    CanadaLandCover2020,
    ModisMcd12q12021,
    ClcplusBackbone2021,
    ClcplusBackbone2023,
}
pub const CLCPLUS_MAPPING_VERSION: u32 = 1;

pub(super) fn categorical_provider(
    role: crate::engine::local_raster::RasterRole,
) -> Option<LandCoverProvider> {
    use crate::engine::local_raster::RasterRole;
    match role {
        RasterRole::EsaWorldCover2021 => Some(LandCoverProvider::EsaWorldCover2021V200),
        RasterRole::ClcplusBackbone2021 => Some(LandCoverProvider::ClcplusBackbone2021),
        RasterRole::ClcplusBackbone2023 => Some(LandCoverProvider::ClcplusBackbone2023),
        _ => None,
    }
}

pub(super) fn categorical_mapping_version(role: crate::engine::local_raster::RasterRole) -> u32 {
    use crate::engine::local_raster::RasterRole;
    match role {
        RasterRole::EsaWorldCover2021 => WORLDCOVER_MAPPING_VERSION,
        RasterRole::ClcplusBackbone2021 | RasterRole::ClcplusBackbone2023 => {
            CLCPLUS_MAPPING_VERSION
        }
        _ => 0,
    }
}

pub(super) fn categorical_crosswalk(
    role: crate::engine::local_raster::RasterRole,
    code: u8,
) -> Option<LandCoverClass> {
    use crate::engine::local_raster::RasterRole;
    match role {
        RasterRole::EsaWorldCover2021 => worldcover_crosswalk(code),
        RasterRole::ClcplusBackbone2021 | RasterRole::ClcplusBackbone2023 => {
            clcplus_crosswalk(code)
        }
        _ => None,
    }
}

/// CLCplus Backbone raster 2021/2023 codes. RF categories are approximations.
pub fn clcplus_crosswalk(code: u8) -> Option<LandCoverClass> {
    Some(match code {
        1 => LandCoverClass::DevelopedMediumIntensity,
        2 | 4 => LandCoverClass::EvergreenForest,
        3 => LandCoverClass::DeciduousForest,
        5 => LandCoverClass::ShrubScrub,
        6..=8 => LandCoverClass::GrasslandHerbaceous,
        9 => LandCoverClass::BarrenLand,
        10 => LandCoverClass::OpenWater,
        11 => LandCoverClass::PerennialIceSnow,
        _ => return None,
    })
}
/// One land-cover lookup with provenance. `original_class` is the provider's own code;
/// `mapped_class` is the NLCD-style class used for RF clutter (`None` if the code has no
/// crosswalk). `source_sha256` identifies the registered payload or automatic
/// crop's original class bytes; `mapping_version` identifies its RF crosswalk.
/// NLCD samples use `None` and 0.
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
        30 => LandCoverClass::GrasslandHerbaceous,
        40 => LandCoverClass::CultivatedCrops,
        50 => LandCoverClass::DevelopedMediumIntensity,
        60 => LandCoverClass::BarrenLand,
        70 => LandCoverClass::PerennialIceSnow,
        80 => LandCoverClass::OpenWater,
        90 => LandCoverClass::EmergentHerbaceousWetlands,
        95 => LandCoverClass::WoodyWetlands,
        // ESA groups moss and lichens without identifying either separately.
        100 => LandCoverClass::Moss,
        _ => return None,
    })
}
