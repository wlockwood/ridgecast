//! Display preferences that get serialized into project files and settings.
//!
//! These are choices about *how results are presented*, but they are persisted
//! alongside the network and the application settings, so the types have to be
//! readable without the rendering code that acts on them. Keeping them here is
//! what lets `graph::routing::NetworkConfig` and `config` stay independent of
//! the map and UI layers.

/// How raster analysis layers are composited over the selected base map.
#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum OverlayBlendMode {
    Normal,
    #[default]
    Multiply,
}

impl OverlayBlendMode {
    pub const ALL: [Self; 2] = [Self::Normal, Self::Multiply];

    pub fn label(self) -> &'static str {
        match self {
            Self::Normal => "Normal",
            Self::Multiply => "Multiply",
        }
    }
}

/// What the color of an FCC amateur-license marker conveys.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum HamColorMode {
    #[default]
    LicenseClass,
    SiteFinderScore,
    LinkCount,
}

impl HamColorMode {
    pub const ALL: [Self; 3] = [Self::LicenseClass, Self::SiteFinderScore, Self::LinkCount];

    pub fn label(self) -> &'static str {
        match self {
            Self::LicenseClass => "License class",
            Self::SiteFinderScore => "Site Finder score",
            Self::LinkCount => "Link count",
        }
    }
}

/// How the cached DSM crop is drawn.
///
/// The DEM layer colors by absolute elevation, because that is what a terrain
/// map is about. A surface model is not: what matters here is how far the
/// surface stands *above the ground*, since that is the clutter height feeding
/// propagation. So the colored modes map obstruction height rather than
/// elevation, while shading still comes from the absolute surface so buildings
/// and canopy keep their relief.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DsmDrawMode {
    /// Gray relief only. No height color.
    #[default]
    Hillshade,
    /// Color by height above ground against fixed limits, shaded by slope.
    /// Comparable between tiles and between sessions.
    ClutterAbsolute,
    /// Color by height above ground stretched to the range present in the
    /// visible map, shaded by slope. Reveals structure in flat suburbs that the
    /// absolute scale renders uniformly dark.
    ClutterRelative,
    /// Height above ground straight to grayscale, no shading. Reads exact
    /// heights without relief confusing the value.
    ClutterXRay,
}

impl DsmDrawMode {
    pub const ALL: [Self; 4] = [
        Self::Hillshade,
        Self::ClutterAbsolute,
        Self::ClutterRelative,
        Self::ClutterXRay,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Hillshade => "Hillshade",
            Self::ClutterAbsolute => "Clutter height (absolute)",
            Self::ClutterRelative => "Clutter height (relative)",
            Self::ClutterXRay => "Clutter height (X-ray)",
        }
    }

    pub const fn description(self) -> &'static str {
        match self {
            Self::Hillshade => {
                "Gray relief of the surface itself. Shows where the cached crops are and what the LiDAR resolved, with no height coloring."
            }
            Self::ClutterAbsolute => {
                "Colors how far the surface stands above bare earth, on a fixed 0-40 m scale, shaded by slope. Directly comparable between areas."
            }
            Self::ClutterRelative => {
                "Colors stretched to the heights in the visible map, with one shared scale across all tiles. Updates as you pan or zoom."
            }
            Self::ClutterXRay => {
                "Height above bare earth as plain grayscale with no relief shading, using one scale for the visible map. Brighter is taller."
            }
        }
    }

    pub const fn colors_clutter(self) -> bool {
        !matches!(self, Self::Hillshade)
    }

    pub const fn uses_relative_scale(self) -> bool {
        matches!(self, Self::ClutterRelative | Self::ClutterXRay)
    }

    pub const fn shaded(self) -> bool {
        !matches!(self, Self::ClutterXRay)
    }
}
