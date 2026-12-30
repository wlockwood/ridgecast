//! Recovery suggestions for coverage cells whose terrain could not be sampled.

use crate::engine::terrain::TerrainManagerConfig;

/// A terrain source the user can switch on. Declaration order is suggestion priority: the
/// derived `Ord` makes the global sources win over the US-only ones.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum TerrainDataset {
    CopernicusGlo30,
    LegacySrtm,
    Usgs3dep10m,
    Usgs3depDynamic,
}

impl TerrainDataset {
    pub fn name(self) -> &'static str {
        match self {
            Self::CopernicusGlo30 => "Copernicus GLO-30",
            Self::LegacySrtm => "Legacy SRTM",
            Self::Usgs3dep10m => "USGS 3DEP 10m",
            Self::Usgs3depDynamic => "USGS 3DEP dynamic",
        }
    }

    pub fn is_enabled(self, config: &TerrainManagerConfig) -> bool {
        match self {
            Self::CopernicusGlo30 => config.enable_glo30,
            Self::LegacySrtm => config.enable_legacy_skadi_fallback,
            Self::Usgs3dep10m => config.enable_3dep_s3_mirror,
            Self::Usgs3depDynamic => config.enable_3dep,
        }
    }

    pub fn enable(self, config: &mut TerrainManagerConfig) {
        match self {
            Self::CopernicusGlo30 => config.enable_glo30 = true,
            Self::LegacySrtm => config.enable_legacy_skadi_fallback = true,
            Self::Usgs3dep10m => config.enable_3dep_s3_mirror = true,
            Self::Usgs3depDynamic => config.enable_3dep = true,
        }
    }

    /// Whether the source plausibly has data at the point. Coarse (SRTM latitude band, a US
    /// footprint test), used only to decide what to suggest, never to fetch.
    fn applies_at(self, lat: f64, lon: f64) -> bool {
        match self {
            Self::CopernicusGlo30 => true,
            Self::LegacySrtm => (-56.0..60.0).contains(&lat),
            Self::Usgs3dep10m | Self::Usgs3depDynamic => {
                crate::engine::terrain::us3dep::Us3depProvider::is_probably_3dep_coverage(lat, lon)
            }
        }
    }
}

#[derive(Clone, Debug)]
/// A prompt to enable `dataset`, covering `unavailable_cells` cells with no terrain.
pub struct CoverageTerrainNotice {
    pub dataset: TerrainDataset,
    pub unavailable_cells: usize,
}

/// Picks the highest-priority disabled dataset that could cover any of the missing points.
/// Returns `None` when prompting is off, every dataset is enabled, or none applies. Counts all
/// missing points, not just those the chosen dataset covers.
pub fn missing_terrain_notice(
    config: &TerrainManagerConfig,
    missing_points: impl IntoIterator<Item = (f64, f64)>,
) -> Option<CoverageTerrainNotice> {
    if !config.ask_to_enable_missing_terrain {
        return None;
    }
    // Prefer global fallbacks over another US-only source for border gaps.
    // This is a suggestion, not a guarantee of coverage: disabled datasets
    // are never queried or downloaded to decide whether to show the prompt.
    let candidates: Vec<_> = [
        TerrainDataset::CopernicusGlo30,
        TerrainDataset::LegacySrtm,
        TerrainDataset::Usgs3dep10m,
        TerrainDataset::Usgs3depDynamic,
    ]
    .into_iter()
    .filter(|dataset| !dataset.is_enabled(config))
    .collect();
    if candidates.is_empty() {
        return None;
    }
    let mut unavailable_cells = 0;
    let mut dataset = None;
    for (lat, lon) in missing_points {
        unavailable_cells += 1;
        if let Some(candidate) = candidates
            .iter()
            .copied()
            .find(|dataset| dataset.applies_at(lat, lon))
        {
            dataset = Some(dataset.map_or(candidate, |previous: TerrainDataset| {
                previous.min(candidate)
            }));
        }
    }
    dataset.map(|dataset| CoverageTerrainNotice {
        dataset,
        unavailable_cells,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_ontario_terrain_offers_disabled_global_dataset() {
        let config = TerrainManagerConfig {
            enable_glo30: false,
            ..Default::default()
        };
        let notice = missing_terrain_notice(&config, [(43.88, -78.8), (43.9, -78.7)]).unwrap();
        assert_eq!(notice.dataset, TerrainDataset::CopernicusGlo30);
        assert_eq!(notice.unavailable_cells, 2);
    }

    #[test]
    fn complete_coverage_and_suppressed_prompts_do_not_offer_downloads() {
        let config = TerrainManagerConfig {
            enable_glo30: false,
            ..Default::default()
        };
        assert!(missing_terrain_notice(&config, []).is_none());
        let config = TerrainManagerConfig {
            ask_to_enable_missing_terrain: false,
            ..config
        };
        assert!(missing_terrain_notice(&config, [(43.88, -78.8)]).is_none());
    }

    #[test]
    fn enabled_datasets_and_sources_outside_their_area_are_not_suggested() {
        let config = TerrainManagerConfig {
            enable_3dep: true,
            enable_3dep_s3_mirror: true,
            enable_glo30: true,
            enable_legacy_skadi_fallback: true,
            ..Default::default()
        };
        assert!(missing_terrain_notice(&config, [(43.88, -78.8)]).is_none());
        let config = TerrainManagerConfig {
            enable_3dep: false,
            enable_3dep_s3_mirror: false,
            enable_legacy_skadi_fallback: false,
            ..config
        };
        // SRTM does not cover 70° N, and this point is outside US coverage.
        assert!(missing_terrain_notice(&config, [(70.0, 20.0)]).is_none());
    }
}
