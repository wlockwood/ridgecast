pub use crate::shared_config::SiteFinderSettings;
pub(crate) use crate::shared_config::*;
use std::io;
use std::path::{Path, PathBuf};

/// User-editable preferences are small. Bound the read itself so a replaced
/// file cannot allocate unbounded memory between a metadata check and open.
pub(crate) fn read_preferences(path: impl AsRef<Path>) -> io::Result<String> {
    use std::io::Read;
    const LIMIT: u64 = 16 * 1024 * 1024;
    let mut text = String::new();
    std::fs::File::open(path)?
        .take(LIMIT + 1)
        .read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Settings file exceeds 16 MiB",
        ));
    }
    Ok(text)
}

const SITE_FINDER_CONFIG_FILE: &str = "site_finder_config.json";
const LINK_PROFILE_CONFIG_FILE: &str = "link_profile_config.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct LinkProfileSettings {
    pub guide_auto_show: bool,
}
impl Default for LinkProfileSettings {
    fn default() -> Self {
        Self {
            guide_auto_show: true,
        }
    }
}
fn read_link_profile_settings_from(path: &Path) -> io::Result<Option<LinkProfileSettings>> {
    match read_preferences(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}
fn write_link_profile_settings_to(path: &Path, settings: LinkProfileSettings) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(&settings)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_settings_atomically(path, &bytes)
}
pub(crate) fn load_link_profile_settings() -> io::Result<Option<LinkProfileSettings>> {
    read_link_profile_settings_from(&app_config_path(LINK_PROFILE_CONFIG_FILE))
}
pub(crate) fn save_link_profile_settings(settings: LinkProfileSettings) -> io::Result<()> {
    write_link_profile_settings_to(&app_config_path(LINK_PROFILE_CONFIG_FILE), settings)
}

#[cfg(test)]
mod link_profile_settings_tests {
    use super::*;
    #[test]
    fn link_profile_settings_defaults_and_round_trip() {
        assert!(
            serde_json::from_str::<LinkProfileSettings>("{}")
                .unwrap()
                .guide_auto_show
        );
        let explicit: LinkProfileSettings =
            serde_json::from_str(r#"{"guide_auto_show":false}"#).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("link_profile_config.json");
        assert_eq!(read_link_profile_settings_from(&path).unwrap(), None);
        write_link_profile_settings_to(&path, explicit).unwrap();
        assert_eq!(
            read_link_profile_settings_from(&path).unwrap(),
            Some(explicit)
        );
    }
}
const MAP_CONFIG_FILE: &str = "map_config.json";
const BEST_UNIT_PALETTE_CONFIG_FILE: &str = "best_unit_palette.json";
const RECENT_NETWORKS_CONFIG_FILE: &str = "recent_networks.json";
const UNIT_SYSTEM_CONFIG_FILE: &str = "units.json";
const INTERFACE_PREFERENCES_CONFIG_FILE: &str = "interface_preferences.json";

fn read_unit_system_from(path: &Path) -> io::Result<Option<crate::app::units::UnitSystem>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(io::Error::other)
}

fn write_unit_system_to(path: &Path, units: crate::app::units::UnitSystem) -> io::Result<()> {
    let content = serde_json::to_vec(&units).map_err(io::Error::other)?;
    write_settings_atomically(path, &content)
}

pub(crate) fn load_unit_system() -> io::Result<Option<crate::app::units::UnitSystem>> {
    read_unit_system_from(&app_config_path(UNIT_SYSTEM_CONFIG_FILE))
}

pub(crate) fn save_unit_system(units: crate::app::units::UnitSystem) -> io::Result<()> {
    write_unit_system_to(&app_config_path(UNIT_SYSTEM_CONFIG_FILE), units)
}

/// Ordered UI complexity tier inherited by controls within a window or panel.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceLevel {
    #[default]
    Basic = 0,
    Advanced = 1,
    /// Everything in Advanced, plus tools whose models or workflows are unproven.
    Experimental = 2,
}

impl InterfaceLevel {
    pub const ALL: [Self; 3] = [Self::Basic, Self::Advanced, Self::Experimental];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Advanced => "Advanced",
            Self::Experimental => "Experimental",
        }
    }

    pub const fn allows(self, required: Self) -> bool {
        (self as u8) >= (required as u8)
    }

    pub const fn is_basic(self) -> bool {
        matches!(self, Self::Basic)
    }

    pub const fn is_advanced(self) -> bool {
        (self as u8) >= (Self::Advanced as u8)
    }
}

/// Global interface mode selection stored in application preferences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceMode {
    #[default]
    Basic,
    Advanced,
    Experimental,
    Custom,
}

impl InterfaceMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Advanced => "Advanced",
            Self::Experimental => "Experimental",
            Self::Custom => "Custom",
        }
    }
}

/// Distinct UI windows, panels, and menus whose controls inherit an [`InterfaceLevel`].
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum UiSurface {
    MenuBar,
    StatusBar,
    NetworkPanel,
    CoveragePanel,
    LayersDrawer,
    MapViewport,
    NodeEditor,
    BulkNodeEditor,
    LinkProfile,
    SystemsManager,
    Preferences,
    FadeMarginSettings,
    BulkAdd,
    CalculationProgress,
}

impl UiSurface {
    pub const ALL: [Self; 14] = [
        Self::MenuBar,
        Self::StatusBar,
        Self::NetworkPanel,
        Self::CoveragePanel,
        Self::LayersDrawer,
        Self::MapViewport,
        Self::NodeEditor,
        Self::BulkNodeEditor,
        Self::LinkProfile,
        Self::SystemsManager,
        Self::Preferences,
        Self::FadeMarginSettings,
        Self::BulkAdd,
        Self::CalculationProgress,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            Self::MenuBar => "Top Menu Bar",
            Self::StatusBar => "Status Bar",
            Self::NetworkPanel => "Network Panel",
            Self::CoveragePanel => "Coverage Panel",
            Self::LayersDrawer => "Layers Drawer",
            Self::MapViewport => "Map Viewport",
            Self::NodeEditor => "Node Editor",
            Self::BulkNodeEditor => "Bulk Node Editor",
            Self::LinkProfile => "Link Profile",
            Self::SystemsManager => "Radio Systems Manager",
            Self::Preferences => "Application Preferences",
            Self::FadeMarginSettings => "Fade Margin Settings",
            Self::BulkAdd => "Bulk Add Nodes",
            Self::CalculationProgress => "Calculation Progress",
        }
    }
}

fn deserialize_surface_overrides<'de, D>(
    deserializer: D,
) -> Result<std::collections::BTreeMap<UiSurface, InterfaceLevel>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use serde::Deserialize as _;
    let raw: Option<std::collections::BTreeMap<String, serde_json::Value>> =
        Option::deserialize(deserializer)?;
    let mut out = std::collections::BTreeMap::new();
    if let Some(map) = raw {
        for (key, value) in map {
            if let (Ok(surface), Ok(level)) = (
                serde_json::from_value::<UiSurface>(serde_json::Value::String(key)),
                serde_json::from_value::<InterfaceLevel>(value),
            ) {
                out.insert(surface, level);
            }
        }
    }
    Ok(out)
}

/// Persisted interface complexity preferences, supporting global modes and per-surface overrides.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct InterfacePreferences {
    pub mode: InterfaceMode,
    pub adaptive_coverage_range: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub geojson_short_link_origin: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub online_publisher_origin: Option<String>,
    #[serde(
        default,
        deserialize_with = "deserialize_surface_overrides",
        skip_serializing_if = "std::collections::BTreeMap::is_empty"
    )]
    pub surface_overrides: std::collections::BTreeMap<UiSurface, InterfaceLevel>,
}

impl InterfacePreferences {
    pub fn level_for(&self, surface: UiSurface) -> InterfaceLevel {
        match self.mode {
            InterfaceMode::Basic => InterfaceLevel::Basic,
            InterfaceMode::Advanced => InterfaceLevel::Advanced,
            InterfaceMode::Experimental => InterfaceLevel::Experimental,
            InterfaceMode::Custom => self
                .surface_overrides
                .get(&surface)
                .copied()
                .unwrap_or(InterfaceLevel::Basic),
        }
    }

    pub fn set_mode(&mut self, mode: InterfaceMode) {
        self.mode = mode;
    }

    pub fn set_surface_override(&mut self, surface: UiSurface, level: InterfaceLevel) {
        self.surface_overrides.insert(surface, level);
    }

    pub fn any_surface_allows(&self, required: InterfaceLevel) -> bool {
        UiSurface::ALL
            .into_iter()
            .any(|surface| self.level_for(surface).allows(required))
    }
}

fn read_interface_preferences_from(path: &Path) -> io::Result<Option<InterfacePreferences>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn write_interface_preferences_to(path: &Path, prefs: &InterfacePreferences) -> io::Result<()> {
    let content = serde_json::to_vec_pretty(prefs)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_settings_atomically(path, &content)
}

pub(crate) fn load_interface_preferences() -> io::Result<Option<InterfacePreferences>> {
    read_interface_preferences_from(&app_config_path(INTERFACE_PREFERENCES_CONFIG_FILE))
}

pub(crate) fn save_interface_preferences(prefs: &InterfacePreferences) -> io::Result<()> {
    write_interface_preferences_to(&app_config_path(INTERFACE_PREFERENCES_CONFIG_FILE), prefs)
}

pub(crate) fn resolve_startup_interface_preferences(
    loaded: io::Result<Option<InterfacePreferences>>,
    has_existing_data: bool,
) -> (InterfacePreferences, bool) {
    match loaded {
        Ok(Some(prefs)) => (prefs, false),
        Ok(None) => (InterfacePreferences::default(), has_existing_data),
        Err(error) => {
            eprintln!("Failed to load interface preferences: {error}");
            (InterfacePreferences::default(), false)
        }
    }
}

/// A missing unit choice is a first launch only if no older RidgeCast data exists.
pub(crate) fn has_existing_application_data() -> bool {
    let config_path = app_config_path(UNIT_SYSTEM_CONFIG_FILE);
    let config_dir = config_path.parent().unwrap_or_else(|| Path::new("."));
    has_existing_application_data_at(config_dir, Path::new("."))
}

/// An unreadable config directory counts as existing data, so an error never looks like a
/// first launch.
fn has_existing_application_data_at(config_dir: &Path, workspace: &Path) -> bool {
    let config_exists = match std::fs::read_dir(config_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .any(|entry| entry.path().is_file()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(_) => true,
    };
    config_exists || workspace.join("window_config.json").exists()
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct MapSettings {
    pub show_layers_drawer: bool,
    pub layers_drawer_pinned: bool,
    pub base_map: crate::basemap::BaseMap,
    #[serde(alias = "overlay_blend_mode")]
    pub terrain_blend_mode: crate::display::OverlayBlendMode,
    pub terrain_opacity: f32,
    pub show_terrain_overlay: bool,
    pub land_cover_blend_mode: crate::display::OverlayBlendMode,
    pub land_cover_opacity: f32,
    pub show_land_cover_overlay: bool,
    pub coverage_blend_mode: crate::display::OverlayBlendMode,
    pub coverage_opacity: f32,
    pub dsm_blend_mode: crate::display::OverlayBlendMode,
    pub dsm_overlay_opacity: f32,
    #[serde(default)]
    pub dsm_draw_mode: crate::display::DsmDrawMode,
    pub show_dsm_overlay: bool,
    pub show_amateur_overlay: bool,
    pub auto_geocode_amateur: bool,
    pub amateur_color_mode: crate::display::HamColorMode,
    pub show_amateur_callsigns: bool,
    /// Target length for generated node shortnames.
    pub shortname_max_len: usize,
    pub shortname_fallback: crate::shortname::FallbackMode,
    /// US state code whose place aliases apply to shortnames.
    pub shortname_region: Option<String>,
    #[serde(default)]
    pub guide_auto_show: bool,
    #[serde(default)]
    pub node_guide_auto_show: bool,
    /// Per-tool help is opt-in; older settings keep all new guides closed.
    #[serde(default)]
    pub tool_guide_auto_show: std::collections::BTreeMap<String, bool>,
    /// View → Independent Paths. Absent from older settings files, which read as off.
    #[serde(default)]
    pub show_independent_paths: bool,
}

impl Default for MapSettings {
    fn default() -> Self {
        Self {
            guide_auto_show: false,
            node_guide_auto_show: false,
            tool_guide_auto_show: Default::default(),
            show_independent_paths: false,
            show_layers_drawer: false,
            layers_drawer_pinned: false,
            base_map: crate::basemap::BaseMap::Road,
            terrain_blend_mode: Default::default(),
            terrain_opacity: 0.5,
            show_terrain_overlay: false,
            land_cover_blend_mode: Default::default(),
            land_cover_opacity: 0.5,
            show_land_cover_overlay: false,
            coverage_blend_mode: Default::default(),
            coverage_opacity: 1.0,
            dsm_blend_mode: Default::default(),
            dsm_overlay_opacity: 0.65,
            dsm_draw_mode: crate::display::DsmDrawMode::Hillshade,
            show_dsm_overlay: false,
            show_amateur_overlay: true,
            auto_geocode_amateur: false,
            amateur_color_mode: crate::display::HamColorMode::LicenseClass,
            show_amateur_callsigns: false,
            shortname_max_len: crate::graph::models::ShortnameSettings::default().max_len,
            shortname_fallback: crate::shortname::FallbackMode::Off,
            shortname_region: None,
        }
    }
}

fn read_map_settings_from(path: &Path) -> io::Result<Option<MapSettings>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str::<MapSettings>(&content)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_map_settings_to(path: &Path, settings: MapSettings) -> io::Result<()> {
    let content = serde_json::to_string_pretty(&settings)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(path, content.as_bytes())
}

pub(crate) fn load_map_settings() -> io::Result<Option<MapSettings>> {
    read_map_settings_from(&app_config_path(MAP_CONFIG_FILE))
}

pub(crate) fn save_map_settings(settings: MapSettings) -> io::Result<()> {
    write_map_settings_to(&app_config_path(MAP_CONFIG_FILE), settings)
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(untagged)]
pub(crate) enum RecentNetwork {
    Path(PathBuf),
    Online(RecentOnlineNetwork),
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub(crate) struct RecentOnlineNetwork {
    path: PathBuf,
    pub(crate) title: String,
    pub(crate) host: String,
    pub(crate) role: crate::app::OnlineAccess,
}

impl RecentNetwork {
    pub(crate) fn path(&self) -> &Path {
        match self {
            Self::Path(path) => path,
            Self::Online(online) => &online.path,
        }
    }

    pub(crate) fn online(&self) -> Option<&RecentOnlineNetwork> {
        match self {
            Self::Path(_) => None,
            Self::Online(online) => Some(online),
        }
    }

    pub(crate) fn verified(
        path: PathBuf,
        title: &str,
        host: &str,
        role: crate::app::OnlineAccess,
    ) -> Self {
        Self::Online(RecentOnlineNetwork {
            path,
            title: title.to_owned(),
            host: host.to_owned(),
            role,
        })
    }
}

fn read_recent_networks_from(path: &Path) -> io::Result<Option<Vec<RecentNetwork>>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str(&content)
        .map(Some)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_recent_networks_to(path: &Path, recent: &[RecentNetwork]) -> io::Result<()> {
    let content = serde_json::to_string_pretty(recent)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(path, content.as_bytes())
}

pub(crate) fn load_recent_networks() -> io::Result<Option<Vec<RecentNetwork>>> {
    read_recent_networks_from(&app_config_path(RECENT_NETWORKS_CONFIG_FILE))
}

pub(crate) fn save_recent_networks(recent: &[RecentNetwork]) -> io::Result<()> {
    write_recent_networks_to(&app_config_path(RECENT_NETWORKS_CONFIG_FILE), recent)
}

fn read_site_finder_settings_from(path: &Path) -> io::Result<Option<SiteFinderSettings>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str::<SiteFinderSettings>(&content)
        .map(|settings| Some(settings.normalized()))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_site_finder_settings_to(path: &Path, settings: SiteFinderSettings) -> io::Result<()> {
    let content = serde_json::to_string_pretty(&settings.normalized())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(path, content.as_bytes())
}

pub(crate) fn load_site_finder_settings() -> io::Result<Option<SiteFinderSettings>> {
    read_site_finder_settings_from(&app_config_path(SITE_FINDER_CONFIG_FILE))
}

pub(crate) fn save_site_finder_settings(settings: SiteFinderSettings) -> io::Result<()> {
    write_site_finder_settings_to(&app_config_path(SITE_FINDER_CONFIG_FILE), settings)
}

/// The user's Best Unit coverage colors as `(r, g, b, a)` entries.
pub(crate) type BestUnitPalette = Vec<(u8, u8, u8, u8)>;

fn read_best_unit_palette_from(path: &Path) -> io::Result<Option<BestUnitPalette>> {
    let content = match read_preferences(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str::<BestUnitPalette>(&content)
        .map(|mut palette| {
            // Older palettes saved a second opacity slider in their alpha channel.
            // Keep their colors and give the Layers slider the full opacity range.
            for entry in &mut palette {
                entry.3 = crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
            }
            Some(palette)
        })
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_best_unit_palette_to(path: &Path, palette: &[(u8, u8, u8, u8)]) -> io::Result<()> {
    let content = serde_json::to_string_pretty(palette)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(path, content.as_bytes())
}

/// Loads the Best Unit palette. `None` means the built-in palette should be used.
pub(crate) fn load_best_unit_palette() -> io::Result<Option<BestUnitPalette>> {
    read_best_unit_palette_from(&app_config_path(BEST_UNIT_PALETTE_CONFIG_FILE))
}

pub(crate) fn save_best_unit_palette(palette: &[(u8, u8, u8, u8)]) -> io::Result<()> {
    write_best_unit_palette_to(&app_config_path(BEST_UNIT_PALETTE_CONFIG_FILE), palette)
}

#[cfg(test)]
mod tests {
    use super::{
        MapSettings, RecentNetwork, SiteFinderSettings, read_best_unit_palette_from,
        read_map_settings_from, read_recent_networks_from, read_site_finder_settings_from,
        write_best_unit_palette_to, write_map_settings_to, write_recent_networks_to,
        write_site_finder_settings_to,
    };
    use std::io;
    use std::path::{Path, PathBuf};

    fn test_dir(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "ridgecast_config_test_{}_{}_{}",
            name,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ))
    }

    #[test]
    fn unit_preference_round_trips_and_missing_file_means_no_choice() {
        let root = test_dir("unit_preference");
        let path = root.join("units.json");
        assert_eq!(super::read_unit_system_from(&path).unwrap(), None);
        super::write_unit_system_to(&path, crate::app::units::UnitSystem::UsCustomary).unwrap();
        assert_eq!(
            super::read_unit_system_from(&path).unwrap(),
            Some(crate::app::units::UnitSystem::UsCustomary)
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn interface_level_ordering_and_mode_overrides_work_without_losing_custom_map() {
        use super::{InterfaceLevel, InterfaceMode, InterfacePreferences, UiSurface};
        assert!(InterfaceLevel::Basic < InterfaceLevel::Advanced);
        assert!(InterfaceLevel::Basic.is_basic());
        assert!(!InterfaceLevel::Basic.is_advanced());
        assert!(InterfaceLevel::Basic.allows(InterfaceLevel::Basic));
        assert!(!InterfaceLevel::Basic.allows(InterfaceLevel::Advanced));
        assert!(InterfaceLevel::Advanced.is_advanced());
        assert!(InterfaceLevel::Advanced.allows(InterfaceLevel::Basic));
        assert!(InterfaceLevel::Advanced.allows(InterfaceLevel::Advanced));
        assert!(!InterfaceLevel::Advanced.allows(InterfaceLevel::Experimental));
        assert!(InterfaceLevel::Experimental.allows(InterfaceLevel::Advanced));
        assert!(InterfaceLevel::Experimental.is_advanced());
        let experimental = InterfacePreferences {
            mode: InterfaceMode::Experimental,
            ..Default::default()
        };
        assert_eq!(
            experimental.level_for(UiSurface::MenuBar),
            InterfaceLevel::Experimental
        );

        let mut prefs = InterfacePreferences::default();
        assert_eq!(prefs.mode, InterfaceMode::Basic);
        assert_eq!(prefs.level_for(UiSurface::MenuBar), InterfaceLevel::Basic);
        assert!(!prefs.any_surface_allows(InterfaceLevel::Advanced));

        prefs.set_surface_override(UiSurface::LinkProfile, InterfaceLevel::Advanced);
        assert_eq!(
            prefs.level_for(UiSurface::LinkProfile),
            InterfaceLevel::Basic
        );

        prefs.set_mode(InterfaceMode::Custom);
        assert_eq!(
            prefs.level_for(UiSurface::LinkProfile),
            InterfaceLevel::Advanced
        );
        assert_eq!(
            prefs.level_for(UiSurface::CoveragePanel),
            InterfaceLevel::Basic
        );
        assert!(prefs.any_surface_allows(InterfaceLevel::Advanced));

        prefs.set_mode(InterfaceMode::Advanced);
        assert_eq!(
            prefs.level_for(UiSurface::CoveragePanel),
            InterfaceLevel::Advanced
        );

        prefs.set_mode(InterfaceMode::Basic);
        assert_eq!(
            prefs.level_for(UiSurface::LinkProfile),
            InterfaceLevel::Basic
        );
        prefs.set_mode(InterfaceMode::Custom);
        assert_eq!(
            prefs.level_for(UiSurface::LinkProfile),
            InterfaceLevel::Advanced
        );
    }

    #[test]
    fn interface_preferences_round_trip_and_ignore_unknown_surfaces() {
        use super::{InterfaceLevel, InterfaceMode, InterfacePreferences, UiSurface};
        let root = test_dir("interface_preferences");
        let path = root.join("interface_preferences.json");
        assert_eq!(super::read_interface_preferences_from(&path).unwrap(), None);

        let mut prefs = InterfacePreferences {
            mode: InterfaceMode::Custom,
            adaptive_coverage_range: true,
            geojson_short_link_origin: Some("https://go.ridgecast.org".into()),
            online_publisher_origin: Some("https://mesh.example.org:8443".into()),
            ..Default::default()
        };
        prefs.set_surface_override(UiSurface::NodeEditor, InterfaceLevel::Advanced);
        super::write_interface_preferences_to(&path, &prefs).unwrap();
        assert_eq!(
            super::read_interface_preferences_from(&path).unwrap(),
            Some(prefs)
        );

        let future_json = r#"{
            "mode": "custom",
            "surface_overrides": {
                "link_profile": "advanced",
                "future_surface_v2": "advanced",
                "node_editor": "future_tier"
            }
        }"#;
        std::fs::write(&path, future_json).unwrap();
        let loaded = super::read_interface_preferences_from(&path)
            .unwrap()
            .expect("unknown surface keys should not break loading");
        assert_eq!(loaded.mode, InterfaceMode::Custom);
        assert_eq!(
            loaded.level_for(UiSurface::LinkProfile),
            InterfaceLevel::Advanced
        );
        assert_eq!(
            loaded.level_for(UiSurface::NodeEditor),
            InterfaceLevel::Basic
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn startup_interface_preferences_default_to_basic_and_prompt_existing_users() {
        use super::{
            InterfaceLevel, InterfaceMode, InterfacePreferences, UiSurface,
            resolve_startup_interface_preferences,
        };

        let (fresh, notice) = resolve_startup_interface_preferences(Ok(None), false);
        assert_eq!(fresh.mode, InterfaceMode::Basic);
        assert!(!notice);

        let (upgrade, notice) = resolve_startup_interface_preferences(Ok(None), true);
        assert_eq!(upgrade.mode, InterfaceMode::Basic);
        assert!(notice);

        let saved_adv = InterfacePreferences {
            mode: InterfaceMode::Advanced,
            ..Default::default()
        };
        let (loaded_adv, notice) =
            resolve_startup_interface_preferences(Ok(Some(saved_adv.clone())), true);
        assert_eq!(loaded_adv, saved_adv);
        assert!(!notice);

        let mut saved_custom = InterfacePreferences {
            mode: InterfaceMode::Custom,
            ..Default::default()
        };
        saved_custom.set_surface_override(UiSurface::MapViewport, InterfaceLevel::Advanced);
        let (loaded_custom, notice) =
            resolve_startup_interface_preferences(Ok(Some(saved_custom.clone())), true);
        assert_eq!(loaded_custom, saved_custom);
        assert!(!notice);

        let (err_prefs, notice) =
            resolve_startup_interface_preferences(Err(io::Error::other("corrupt")), true);
        assert_eq!(err_prefs.mode, InterfaceMode::Basic);
        assert!(!notice);
    }

    #[test]
    fn first_launch_detection_respects_older_preferences() {
        let root = test_dir("first_launch");
        let config = root.join("config");
        let workspace = root.join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        assert!(!super::has_existing_application_data_at(
            &config, &workspace
        ));
        std::fs::write(workspace.join("network.yaml"), "nodes: []").unwrap();
        assert!(!super::has_existing_application_data_at(
            &config, &workspace
        ));
        std::fs::write(workspace.join("window_config.json"), "{}").unwrap();
        assert!(super::has_existing_application_data_at(&config, &workspace));
        std::fs::remove_file(workspace.join("window_config.json")).unwrap();
        std::fs::create_dir_all(&config).unwrap();
        std::fs::write(config.join("terrain_config.json"), "{}").unwrap();
        assert!(super::has_existing_application_data_at(&config, &workspace));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn site_finder_settings_round_trip_and_normalize() {
        let root = test_dir("site_finder");
        let config_path = root.join("config").join("site_finder_config.json");
        let settings = SiteFinderSettings {
            jealousy: 0.42,
            cluster_radius: 8,
            opacity: 2.0,
            blend_mode: crate::display::OverlayBlendMode::Multiply,
            skip_existing_coverage: true,
            existing_coverage_threshold:
                crate::engine::site_finder::ExistingCoverageThreshold::Good,
            ..SiteFinderSettings::default()
        };

        write_site_finder_settings_to(&config_path, settings)
            .expect("site finder settings should save");
        let loaded = read_site_finder_settings_from(&config_path)
            .expect("site finder settings should load")
            .expect("saved site finder settings should exist");

        assert_eq!(loaded.jealousy, 0.42);
        assert_eq!(loaded.cluster_radius, 8);
        assert_eq!(loaded.opacity, 1.0);
        assert_eq!(
            loaded.blend_mode,
            crate::display::OverlayBlendMode::Multiply
        );
        assert!(loaded.skip_existing_coverage);
        assert_eq!(
            loaded.existing_coverage_threshold,
            crate::engine::site_finder::ExistingCoverageThreshold::Good
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_site_finder_fields_use_defaults() {
        let settings: SiteFinderSettings = serde_json::from_str(r#"{"jealousy":0.33}"#)
            .expect("partial settings should use defaults");

        assert_eq!(settings.jealousy, 0.33);
        assert_eq!(
            settings.radio,
            crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default()
        );
        assert!(settings.exclude_fully_water);
        assert!(settings.guide_auto_show);
        assert_eq!(
            SiteFinderSettings::default()
                .radio
                .receiver
                .noise_equivalent_bandwidth_hz,
            62_500.0
        );
        assert_eq!(settings.cluster_radius, 3);
        assert_eq!(settings.resolution_m, 50.0);
        assert_eq!(
            settings.blend_mode,
            crate::display::OverlayBlendMode::Multiply
        );
        assert!(settings.use_land_cover);
        assert!(!settings.skip_existing_coverage);
        assert_eq!(
            settings.existing_coverage_threshold,
            crate::engine::site_finder::ExistingCoverageThreshold::Fair
        );
        assert_eq!(
            settings.effective_objective(),
            crate::engine::site_assumptions::SiteScoringObjective::Geographic
        );
        assert_eq!(
            settings.target_scoring_mode,
            crate::engine::site_assumptions::TargetScoringMode::Balanced
        );
        assert!(!settings.target_min_fade_margin_enabled);
        assert_eq!(settings.target_min_fade_margin_db, 10.0);
    }

    #[test]
    fn site_finder_target_points_settings_backward_compat_and_normalize() {
        use crate::engine::site_assumptions::{SiteScoringObjective, TargetScoringMode};

        let legacy_pop: SiteFinderSettings =
            serde_json::from_str(r#"{"grade_by_population":true}"#).unwrap();
        assert_eq!(
            legacy_pop.effective_objective(),
            SiteScoringObjective::Population
        );

        let settings = SiteFinderSettings {
            scoring_objective: Some(SiteScoringObjective::TargetPoints),
            target_scoring_mode: TargetScoringMode::Minimum,
            target_min_fade_margin_enabled: true,
            target_min_fade_margin_db: 120.0,
            ..SiteFinderSettings::default()
        };
        let json = serde_json::to_string(&settings).unwrap();
        let loaded: SiteFinderSettings = serde_json::from_str::<SiteFinderSettings>(&json)
            .unwrap()
            .normalized();
        assert_eq!(
            loaded.effective_objective(),
            SiteScoringObjective::TargetPoints
        );
        assert_eq!(loaded.target_scoring_mode, TargetScoringMode::Minimum);
        assert!(loaded.target_min_fade_margin_enabled);
        assert_eq!(loaded.target_min_fade_margin_db, 60.0);
    }

    #[test]
    fn map_settings_remember_layers_drawer() {
        let settings: MapSettings = serde_json::from_value(serde_json::json!({
            "show_layers_drawer": true,
            "layers_drawer_pinned": true
        }))
        .expect("drawer preferences should load");
        let saved = serde_json::to_value(settings).expect("preferences should serialize");
        assert_eq!(
            saved.get("show_layers_drawer"),
            Some(&serde_json::json!(true))
        );
        assert_eq!(
            saved.get("layers_drawer_pinned"),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn map_settings_round_trip() {
        let root = test_dir("map");
        let config_path = root.join("config").join("map_config.json");
        let settings = MapSettings {
            show_layers_drawer: true,
            layers_drawer_pinned: true,
            base_map: crate::basemap::BaseMap::Satellite,
            terrain_blend_mode: crate::display::OverlayBlendMode::Multiply,
            terrain_opacity: 0.72,
            show_terrain_overlay: true,
            land_cover_blend_mode: crate::display::OverlayBlendMode::Normal,
            land_cover_opacity: 0.38,
            show_land_cover_overlay: true,
            dsm_blend_mode: crate::display::OverlayBlendMode::Multiply,
            dsm_overlay_opacity: 0.7,
            dsm_draw_mode: crate::display::DsmDrawMode::ClutterAbsolute,
            coverage_blend_mode: crate::display::OverlayBlendMode::Multiply,
            coverage_opacity: 0.55,
            show_dsm_overlay: true,

            show_amateur_overlay: false,
            auto_geocode_amateur: true,
            amateur_color_mode: crate::display::HamColorMode::SiteFinderScore,
            show_amateur_callsigns: true,
            shortname_max_len: 12,
            shortname_fallback: crate::shortname::FallbackMode::Prefix,
            shortname_region: Some("WA".to_string()),
            guide_auto_show: true,
            node_guide_auto_show: true,
            tool_guide_auto_show: std::collections::BTreeMap::from([(
                "Coverage Guide".into(),
                true,
            )]),
            show_independent_paths: true,
        };

        write_map_settings_to(&config_path, settings.clone()).expect("map settings should save");
        assert_eq!(
            read_map_settings_from(&config_path)
                .expect("map settings should load")
                .expect("saved map settings should exist"),
            settings
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn best_unit_palette_keeps_legacy_colors_without_the_old_opacity_cap() {
        let root = test_dir("best_unit_palette");
        let config_path = root.join("config").join("best_unit_palette.json");
        let palette = vec![(1, 2, 3, 0), (250, 240, 230, 90)];

        write_best_unit_palette_to(&config_path, &palette).expect("palette should save");
        assert_eq!(
            read_best_unit_palette_from(&config_path)
                .expect("palette should load")
                .expect("saved palette should exist"),
            [(1, 2, 3, 255), (250, 240, 230, 255)],
            "legacy alpha must not hide or cap the opacity of owner fills"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_best_unit_palette_is_not_an_error() {
        let root = test_dir("best_unit_palette_missing");
        let config_path = root.join("config").join("best_unit_palette.json");

        assert_eq!(
            read_best_unit_palette_from(&config_path)
                .expect("missing palette should not be an error"),
            None
        );
    }

    #[test]
    fn legacy_map_blend_setting_migrates_to_terrain() {
        let settings: MapSettings =
            serde_json::from_str(r#"{"base_map":"Road","overlay_blend_mode":"Multiply"}"#)
                .expect("legacy map settings should load");

        assert_eq!(
            settings.terrain_blend_mode,
            crate::display::OverlayBlendMode::Multiply
        );
        assert_eq!(settings.terrain_opacity, 0.5);
        assert!(!settings.show_terrain_overlay);
        assert!(settings.show_amateur_overlay);
        assert!(!settings.show_layers_drawer);
        assert!(!settings.layers_drawer_pinned);
        // Files from before shortname settings existed keep the old defaults.
        assert_eq!(settings.shortname_max_len, 8);
        assert_eq!(
            settings.shortname_fallback,
            crate::shortname::FallbackMode::Off
        );
        assert_eq!(settings.shortname_region, None);
    }

    #[test]
    fn recent_networks_round_trip() {
        let root = test_dir("recent_networks");
        let config_path = root.join("config").join("recent_networks.json");
        let networks = vec![
            RecentNetwork::Path(PathBuf::from("net1.json")),
            RecentNetwork::Path(PathBuf::from("c:/net2.yaml")),
        ];

        write_recent_networks_to(&config_path, &networks).expect("recent networks should save");
        assert_eq!(
            read_recent_networks_from(&config_path)
                .expect("recent networks should load")
                .expect("saved recent networks should exist"),
            networks
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recent_networks_accept_path_only_rows_alongside_verified_metadata() {
        let root = test_dir("recent_networks_legacy_metadata");
        let path = root.join("recent_networks.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            &path,
            r#"["local.yaml", {"path":"working.ridgecast-online", "title":"Ridge List", "host":"https://mesh.example.org:8443", "role":"edit"}]"#,
        )
        .unwrap();
        let recent = read_recent_networks_from(&path).unwrap().unwrap();
        assert_eq!(recent[0].path(), Path::new("local.yaml"));
        assert!(recent[0].online().is_none());
        assert_eq!(recent[1].path(), Path::new("working.ridgecast-online"));
        let online = recent[1].online().unwrap();
        assert_eq!(online.title, "Ridge List");
        assert_eq!(online.host, "https://mesh.example.org:8443");
        assert_eq!(online.role, crate::app::OnlineAccess::Edit);
        write_recent_networks_to(&path, &recent).unwrap();
        assert!(!std::fs::read_to_string(&path).unwrap().contains("token"));
        assert_eq!(read_recent_networks_from(&path).unwrap().unwrap(), recent);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_recent_networks_is_not_an_error() {
        let root = test_dir("recent_networks_missing");
        let config_path = root.join("config").join("recent_networks.json");

        assert_eq!(
            read_recent_networks_from(&config_path)
                .expect("missing recent networks should not be an error"),
            None
        );
    }
}
