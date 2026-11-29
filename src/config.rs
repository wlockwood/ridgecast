use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::save_diagnostics::SaveOperation;
use directories::ProjectDirs;

const CACHE_CONFIG_FILE: &str = "cache_config.txt";
const CACHE_BUDGET_CONFIG_FILE: &str = "cache_budget_config.json";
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
    match std::fs::read_to_string(path) {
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
const PROPAGATION_CONFIG_FILE: &str = "propagation_config.json";
const RECENT_NETWORKS_CONFIG_FILE: &str = "recent_networks.json";
const POPULATION_SOURCES_CONFIG_FILE: &str = "population_sources.json";
const UNIT_SYSTEM_CONFIG_FILE: &str = "units.json";
const INTERFACE_PREFERENCES_CONFIG_FILE: &str = "interface_preferences.json";

/// Budgets to apply at startup, plus a user-facing warning when the saved file was unreadable.
pub(crate) struct CacheBudgetActivation {
    pub(crate) budgets: crate::engine::disk_cache::CacheBudgets,
    pub(crate) warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CacheLayout {
    pub root: PathBuf,
    pub map_tiles: PathBuf,
    pub terrain: PathBuf,
    pub land_cover: PathBuf,
    pub node_sources: PathBuf,
    pub population: PathBuf,
    pub lidar: PathBuf,
}

impl CacheLayout {
    /// Computes cache paths without touching disk. With no override, uses the per-user cache
    /// directory (or a temp directory if none can be determined).
    pub(crate) fn resolve(cache_override: Option<&Path>) -> Self {
        let is_custom = cache_override.is_some();
        let root = cache_override.map(Path::to_path_buf).unwrap_or_else(|| {
            ProjectDirs::from("com", "ridgecast", "ridgecast")
                .map(|directories| directories.cache_dir().to_path_buf())
                .unwrap_or_else(|| std::env::temp_dir().join("ridgecast"))
        });
        // Earlier versions placed map and terrain provider subdirectories
        // directly below a custom root. Preserve that layout so applying this
        // fix does not strand an existing, potentially very large cache.
        let map_tiles = if is_custom {
            root.clone()
        } else {
            root.join("map_tiles")
        };
        let terrain = if is_custom {
            root.clone()
        } else {
            root.join("terrain")
        };
        Self {
            map_tiles,
            terrain,
            land_cover: root.join("landcover"),
            node_sources: root.join("node_sources"),
            population: root.join("population"),
            lidar: root.join("lidar"),
            root,
        }
    }

    /// Prepares the directories and activates the cache service with the saved budgets.
    /// Does file I/O; call off the UI thread where possible.
    pub(crate) fn create_directories(&self) -> io::Result<()> {
        self.prepare_directories()?;
        self.activate_with_budgets(Self::budgets_for_activation());
        Ok(())
    }

    /// Only prepares storage. A pending cache-root request must not change the
    /// active process-wide caches until the UI accepts its result.
    pub(crate) fn prepare_directories(&self) -> io::Result<()> {
        for directory in [
            &self.root,
            &self.map_tiles,
            &self.terrain,
            &self.land_cover,
            &self.node_sources,
            &self.population,
            &self.lidar,
            &self.root.join("amateur"),
        ] {
            std::fs::create_dir_all(directory).map_err(|error| {
                crate::save_diagnostics::contextual_error(
                    directory,
                    SaveOperation::PrepareDirectory,
                    error,
                )
            })?;
        }
        crate::engine::lidar::cache::prepare(&self.root)?;
        Ok(())
    }

    /// Loads the persisted disk budgets, printing a warning to stderr if the file is unreadable
    /// (in which case enforcement is disabled; see `cache_budget_activation_from_result`).
    pub(crate) fn budgets_for_activation() -> crate::engine::disk_cache::CacheBudgets {
        let activation = load_cache_budget_activation();
        if let Some(warning) = activation.warning {
            eprintln!("Failed to load geodata cache budgets: {warning}");
        }
        activation.budgets
    }

    /// Hands the resolved layout and the disk budgets to the geodata eviction service.
    ///
    /// Call after `prepare_directories`: that is the one moment that sees every category at
    /// once, and it happens exactly when the on-disk layout becomes current, at startup and
    /// again when the user applies a different cache root.
    pub(crate) fn activate_with_budgets(&self, budgets: crate::engine::disk_cache::CacheBudgets) {
        crate::engine::lidar::cache::configure_prepared(&self.root);
        crate::engine::disk_cache::configure(
            crate::engine::disk_cache::CacheDirectories::from_roots(
                &self.map_tiles,
                &self.terrain,
                &self.land_cover,
                &self.population,
                &self.lidar,
            ),
            budgets,
        );
    }
}

/// The task timing log; see [`crate::perf_log`].
pub(crate) fn performance_log_path() -> PathBuf {
    app_config_path("performance-log.jsonl")
}

/// Per-user config path for `file_name`; falls back to the working directory if the platform
/// config directory cannot be determined.
fn app_config_path(file_name: &str) -> PathBuf {
    ProjectDirs::from("com", "ridgecast", "ridgecast")
        .map(|dirs| dirs.config_dir().join(file_name))
        .unwrap_or_else(|| PathBuf::from(file_name))
}

fn read_unit_system_from(path: &Path) -> io::Result<Option<crate::app::units::UnitSystem>> {
    let content = match std::fs::read_to_string(path) {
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
}

impl InterfaceLevel {
    pub const ALL: [Self; 2] = [Self::Basic, Self::Advanced];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Advanced => "Advanced",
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
    Custom,
}

impl InterfaceMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Basic => "Basic",
            Self::Advanced => "Advanced",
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
    let content = match std::fs::read_to_string(path) {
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

/// Writes a complete settings file beside its destination before replacing it.
/// The old file stays readable if writing, syncing, or renaming fails.
pub(crate) fn write_settings_atomically(path: &Path, content: &[u8]) -> io::Result<()> {
    write_settings_atomically_with(path, |file| file.write_all(content))
}

fn write_settings_atomically_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let context =
        |operation, error| crate::save_diagnostics::contextual_error(path, operation, error);
    std::fs::create_dir_all(parent).map_err(|error| context(SaveOperation::CreateParent, error))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)
        .map_err(|error| context(SaveOperation::CreateTemporary, error))?;
    write(temporary.as_file_mut())
        .map_err(|error| context(SaveOperation::WriteTemporary, error))?;
    temporary
        .as_file_mut()
        .sync_all()
        .map_err(|error| context(SaveOperation::FlushTemporary, error))?;
    // Closing the temporary file before rename allows replacement on Windows.
    // std::fs::rename uses MoveFileExW with REPLACE_EXISTING there.
    let temporary = temporary.into_temp_path();
    std::fs::rename(&temporary, path).map_err(|error| context(SaveOperation::ReplaceFile, error))
}

fn cache_config_path() -> PathBuf {
    app_config_path(CACHE_CONFIG_FILE)
}

/// Reads the cache-directory setting, falling back to `legacy_path` (a working-directory file
/// from older releases) and migrating it. `Ok(None)` means no setting was ever saved.
fn read_cache_directory_from(config_path: &Path, legacy_path: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(config_path) {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::NotFound && config_path != legacy_path => {
            match std::fs::read_to_string(legacy_path) {
                Ok(value) => {
                    // Older releases saved this setting relative to the process
                    // working directory. Preserve it and migrate it to the stable
                    // per-user configuration directory.
                    if let Err(migration_err) = write_cache_directory_to(config_path, &value) {
                        eprintln!(
                            "Failed to migrate cache directory setting to {}: {}",
                            config_path.display(),
                            migration_err
                        );
                    }
                    Ok(Some(value))
                }
                Err(legacy_err) if legacy_err.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(legacy_err) => Err(legacy_err),
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn write_cache_directory_to(config_path: &Path, value: &str) -> io::Result<()> {
    write_settings_atomically(config_path, value.as_bytes())
}

/// Loads the user-selected cache directory from a stable per-user location.
///
/// A working-directory-relative file from an older release is used as a
/// fallback and migrated automatically.
pub(crate) fn load_cache_directory() -> io::Result<Option<String>> {
    read_cache_directory_from(&cache_config_path(), Path::new(CACHE_CONFIG_FILE))
}

/// Persists the user-selected cache directory in the per-user config folder.
pub(crate) fn save_cache_directory(value: &str) -> io::Result<()> {
    write_cache_directory_to(&cache_config_path(), value)
}

fn read_cache_budgets_from(
    path: &Path,
) -> io::Result<Option<crate::engine::disk_cache::CacheBudgets>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str::<crate::engine::disk_cache::CacheBudgets>(&content)
        .map(|budgets| Some(budgets.normalized()))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

fn write_cache_budgets_to(
    path: &Path,
    budgets: crate::engine::disk_cache::CacheBudgets,
) -> io::Result<()> {
    let content = serde_json::to_string_pretty(&budgets.normalized())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(path, content.as_bytes())
}

/// Loads the per-category disk caps for downloaded geodata.
pub(crate) fn load_cache_budgets() -> io::Result<Option<crate::engine::disk_cache::CacheBudgets>> {
    read_cache_budgets_from(&app_config_path(CACHE_BUDGET_CONFIG_FILE))
}

fn cache_budget_activation_from_result(
    path: &Path,
    result: io::Result<Option<crate::engine::disk_cache::CacheBudgets>>,
) -> CacheBudgetActivation {
    match result {
        // A saved configuration preserves deliberately uncapped categories.
        Ok(Some(budgets)) => CacheBudgetActivation {
            budgets,
            warning: None,
        },
        Ok(None) => CacheBudgetActivation {
            budgets: crate::engine::disk_cache::CacheBudgets::suggested(),
            warning: None,
        },
        // An unreadable configuration is not consent to delete cached data.
        Err(error) => CacheBudgetActivation {
            budgets: crate::engine::disk_cache::CacheBudgets::default(),
            warning: Some(format!(
                "Could not load cache budget settings from {}: {error}\n\n\
                 Automatic cache-limit enforcement is disabled until valid budgets are saved. \
                 Back up this file, then choose the intended category limits in \
                 Settings → Terrain & Geodata Settings → Geodata Disk Cache. \
                 Finish editing a limit or choose Save current budgets to replace the settings. \
                 If saving fails, check configuration-directory permissions and disk space, \
                 then choose Retry. You can also repair the file while RidgeCast is closed \
                 and restart.",
                path.display()
            )),
        },
    }
}

/// Never fails: a missing file yields suggested budgets, an unreadable one yields unlimited
/// budgets and a warning.
pub(crate) fn load_cache_budget_activation() -> CacheBudgetActivation {
    cache_budget_activation_from_result(
        &app_config_path(CACHE_BUDGET_CONFIG_FILE),
        load_cache_budgets(),
    )
}

pub(crate) fn save_cache_budgets(
    budgets: crate::engine::disk_cache::CacheBudgets,
) -> io::Result<()> {
    write_cache_budgets_to(&app_config_path(CACHE_BUDGET_CONFIG_FILE), budgets)
}

/// Loads the ordered WorldPop mirror preferences. A missing file deliberately
/// uses the compiled defaults so upgrades retain the public mirror order.
pub(crate) fn load_population_sources()
-> io::Result<Option<Vec<crate::engine::geodata_sources::PopulationSource>>> {
    let path = app_config_path(POPULATION_SOURCES_CONFIG_FILE);
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    serde_json::from_str(&content).map(Some).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid population source configuration: {error}"),
        )
    })
}

/// Persists the ordered WorldPop mirror preferences independently of caches.
pub(crate) fn save_population_sources(
    sources: &[crate::engine::geodata_sources::PopulationSource],
) -> io::Result<()> {
    let path = app_config_path(POPULATION_SOURCES_CONFIG_FILE);
    let content = serde_json::to_string_pretty(sources)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_settings_atomically(&path, content.as_bytes())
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
            amateur_color_mode: crate::display::HamColorMode::LicenseClass,
            show_amateur_callsigns: false,
            shortname_max_len: crate::graph::models::ShortnameSettings::default().max_len,
            shortname_fallback: crate::shortname::FallbackMode::Off,
            shortname_region: None,
        }
    }
}

fn read_map_settings_from(path: &Path) -> io::Result<Option<MapSettings>> {
    let content = match std::fs::read_to_string(path) {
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
    let content = match std::fs::read_to_string(path) {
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

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct SiteFinderSettings {
    #[serde(
        default = "crate::engine::site_assumptions::SiteFinderRadioAssumptions::legacy_default"
    )]
    pub radio: crate::engine::site_assumptions::SiteFinderRadioAssumptions,
    #[serde(default = "default_true")]
    pub exclude_fully_water: bool,
    #[serde(default = "default_true")]
    pub guide_auto_show: bool,
    pub resolution_m: f64,
    pub recursion: u32,
    pub opacity: f32,
    pub blend_mode: crate::display::OverlayBlendMode,
    pub jealousy: f32,
    pub cluster_radius: u32,
    pub use_land_cover: bool,
    pub sample_mode: crate::engine::site_finder::SiteSampleMode,
    pub grade_by_population: bool,
    pub water_weight: f32,
    #[serde(default = "default_coastline_attenuation")]
    pub coastline_attenuation: bool,
    #[serde(default = "default_water_coastline_distance_km")]
    pub water_coastline_distance_km: f32,
    #[serde(default)]
    pub factor_in_ambient_noise: bool,
    #[serde(default)]
    pub skip_existing_coverage: bool,
    #[serde(default)]
    pub existing_coverage_threshold: crate::engine::site_finder::ExistingCoverageThreshold,
}

// Serde default helpers: files saved before these fields existed must keep the new defaults.
fn default_true() -> bool {
    true
}

fn default_coastline_attenuation() -> bool {
    true
}

fn default_water_coastline_distance_km() -> f32 {
    3.0
}

impl Default for SiteFinderSettings {
    fn default() -> Self {
        Self {
            radio: Default::default(),
            exclude_fully_water: true,
            guide_auto_show: true,
            resolution_m: 50.0,
            recursion: 0,
            opacity: 0.58,
            blend_mode: Default::default(),
            jealousy: 0.75,
            cluster_radius: 3,
            use_land_cover: true,
            sample_mode: crate::engine::site_finder::SiteSampleMode::HexCenter,
            grade_by_population: false,
            water_weight: 0.1,
            coastline_attenuation: true,
            water_coastline_distance_km: 3.0,
            factor_in_ambient_noise: false,
            skip_existing_coverage: false,
            existing_coverage_threshold:
                crate::engine::site_finder::ExistingCoverageThreshold::Fair,
        }
    }
}

impl SiteFinderSettings {
    /// Clamps hand-edited or stale values to the ranges the Site Finder UI allows.
    fn normalized(mut self) -> Self {
        self.resolution_m = self.resolution_m.clamp(1.0, 500.0);
        self.recursion = self.recursion.min(5);
        self.opacity = self.opacity.clamp(0.0, 1.0);
        self.jealousy = self.jealousy.clamp(0.0, 1.0);
        self.cluster_radius = self.cluster_radius.min(32);
        self.water_weight = self.water_weight.clamp(0.0, 1.0);
        self.water_coastline_distance_km = self.water_coastline_distance_km.clamp(0.1, 50.0);
        self
    }
}

fn read_site_finder_settings_from(path: &Path) -> io::Result<Option<SiteFinderSettings>> {
    let content = match std::fs::read_to_string(path) {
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
    let content = match std::fs::read_to_string(path) {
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

fn read_propagation_settings_from(
    path: &Path,
) -> io::Result<Option<crate::engine::propagation::PropagationSettings>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    serde_json::from_str::<crate::engine::propagation::PropagationSettings>(&content)
        .map(|settings| Some(settings.normalized()))
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
}

pub(crate) fn load_propagation_settings()
-> io::Result<Option<crate::engine::propagation::PropagationSettings>> {
    read_propagation_settings_from(&app_config_path(PROPAGATION_CONFIG_FILE))
}

pub(crate) fn save_propagation_settings(
    settings: &crate::engine::propagation::PropagationSettings,
) -> io::Result<()> {
    let path = app_config_path(PROPAGATION_CONFIG_FILE);
    let content = serde_json::to_string_pretty(&settings.clone().normalized())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(&path, content.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::{
        CacheLayout, MapSettings, RecentNetwork, SiteFinderSettings, read_best_unit_palette_from,
        read_cache_budgets_from, read_cache_directory_from, read_map_settings_from,
        read_propagation_settings_from, read_recent_networks_from, read_site_finder_settings_from,
        write_best_unit_palette_to, write_cache_budgets_to, write_cache_directory_to,
        write_map_settings_to, write_recent_networks_to, write_settings_atomically_with,
        write_site_finder_settings_to,
    };
    use std::io::{self, Write};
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
    fn saves_and_loads_cache_directory() {
        let root = test_dir("round_trip");
        let config_path = root.join("config").join("cache_config.txt");
        let legacy_path = root.join("legacy").join("cache_config.txt");

        write_cache_directory_to(&config_path, r"D:\Radio Cache")
            .expect("cache directory setting should save");

        assert_eq!(
            read_cache_directory_from(&config_path, &legacy_path)
                .expect("cache directory setting should load"),
            Some(r"D:\Radio Cache".to_string())
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn replacing_settings_does_not_modify_the_previous_file() {
        let root = test_dir("atomic_replace");
        let config_path = root.join("config").join("cache_config.txt");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "old valid setting").unwrap();
        let previous_file = root.join("previous_settings.txt");
        std::fs::hard_link(&config_path, &previous_file).unwrap();

        write_cache_directory_to(&config_path, "new valid setting").unwrap();

        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "new valid setting"
        );
        assert_eq!(
            std::fs::read_to_string(&previous_file).unwrap(),
            "old valid setting"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn settings_write_failure_retains_destination_operation_and_os_error() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("map_config.json");
        std::fs::write(&path, "previous settings").unwrap();
        let error =
            write_settings_atomically_with(&path, |_file| Err(io::Error::from_raw_os_error(112)))
                .unwrap_err();

        assert!(error.to_string().contains(&path.display().to_string()));
        assert!(error.to_string().contains("write temporary file"));
        let original = error
            .get_ref()
            .and_then(|context| context.source())
            .and_then(|source| source.downcast_ref::<io::Error>())
            .unwrap();
        assert_eq!(original.raw_os_error(), Some(112));
        assert_eq!(error.kind(), original.kind());
        assert_eq!(std::fs::read_to_string(path).unwrap(), "previous settings");
    }

    #[test]
    fn failed_partial_settings_write_preserves_previous_file() {
        let root = test_dir("partial_write");
        let config_path = root.join("config").join("cache_config.txt");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(&config_path, "old valid setting").unwrap();

        let error = write_settings_atomically_with(&config_path, |file| {
            file.write_all(b"incomplete new setting")?;
            Err(io::Error::other("simulated write failure"))
        })
        .expect_err("partial write should fail");

        assert_eq!(error.kind(), io::ErrorKind::Other);
        assert_eq!(
            std::fs::read_to_string(&config_path).unwrap(),
            "old valid setting"
        );
        assert_eq!(
            std::fs::read_dir(config_path.parent().unwrap())
                .unwrap()
                .count(),
            1,
            "failed temporary file should be removed"
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn custom_cache_layout_keeps_every_download_under_one_root() {
        let root = test_dir("layout");
        let layout = CacheLayout::resolve(Some(&root));

        assert_eq!(layout.map_tiles, root);
        assert_eq!(layout.terrain, root);
        assert_eq!(layout.land_cover, root.join("landcover"));
        assert_eq!(layout.node_sources, root.join("node_sources"));

        layout
            .create_directories()
            .expect("cache directories should be created");
        for directory in [
            layout.map_tiles,
            layout.terrain,
            layout.land_cover,
            layout.node_sources,
            root.join("amateur"),
        ] {
            assert!(directory.is_dir(), "{} should exist", directory.display());
        }

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cache_consumers_receive_the_selected_cache_path() {
        let root = test_dir("consumers");
        let layout = CacheLayout::resolve(Some(&root));
        layout
            .create_directories()
            .expect("cache directories should be created");

        let terrain = crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(layout.terrain.clone()),
            Default::default(),
        );
        let land_cover =
            crate::engine::landcover::LandCoverManager::new(Some(layout.land_cover.clone()));
        let amateur_database = crate::amateur::database_path(Some(&layout.root));

        assert_eq!(terrain.cache_dir(), layout.terrain);
        assert_eq!(land_cover.cache_dir(), layout.land_cover);
        assert_eq!(
            amateur_database,
            root.join("amateur").join("amateur.sqlite")
        );
        for cache_path in [
            terrain.cache_dir(),
            land_cover.cache_dir(),
            layout.node_sources.as_path(),
            amateur_database
                .parent()
                .expect("amateur database should have a parent"),
        ] {
            assert!(
                cache_path.starts_with(&root),
                "{} escaped selected cache root {}",
                cache_path.display(),
                root.display()
            );
        }

        drop((terrain, land_cover));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn migrates_legacy_working_directory_setting() {
        let root = test_dir("migration");
        let config_path = root.join("config").join("cache_config.txt");
        let legacy_path = root.join("working").join("cache_config.txt");
        std::fs::create_dir_all(
            legacy_path
                .parent()
                .expect("legacy path should have a parent"),
        )
        .expect("legacy directory should be created");
        std::fs::write(&legacy_path, "/mnt/radio-cache")
            .expect("legacy cache directory setting should save");

        assert_eq!(
            read_cache_directory_from(&config_path, &legacy_path)
                .expect("legacy cache directory setting should load"),
            Some("/mnt/radio-cache".to_string())
        );
        assert_eq!(
            std::fs::read_to_string(&config_path).expect("legacy setting should be migrated"),
            "/mnt/radio-cache"
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_setting_uses_default() {
        let root = test_dir("missing");
        let config_path = root.join("config").join("cache_config.txt");
        let legacy_path = root.join("working").join("cache_config.txt");

        assert_eq!(
            read_cache_directory_from(&config_path, &legacy_path)
                .expect("missing settings should not be an error"),
            None
        );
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
    }

    #[test]
    fn propagation_settings_are_backward_compatible_and_normalized() {
        let root = test_dir("propagation");
        let config_path = root.join("config").join("propagation_config.json");
        std::fs::create_dir_all(config_path.parent().unwrap()).unwrap();
        std::fs::write(
            &config_path,
            r#"{
                "model":"itu_r_p1812",
                "p1812_time_percent":75.0
            }"#,
        )
        .unwrap();

        let loaded = read_propagation_settings_from(&config_path)
            .expect("propagation settings should load")
            .expect("saved propagation settings should exist");
        assert_eq!(
            loaded.model,
            crate::engine::propagation::PropagationModel::ItuRP1812
        );
        assert_eq!(loaded.p1812_time_percent, 50.0);

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn cache_budgets_round_trip_and_normalize() {
        let root = test_dir("cache_budgets");
        let config_path = root.join("config").join("cache_budget_config.json");
        let budgets = crate::engine::disk_cache::CacheBudgets {
            total_limit_mb: Some(40 * 1024),
            terrain_limit_mb: Some(20 * 1024),
            map_tiles_limit_mb: None,
            // Below the floor: normalization must raise it rather than let a
            // cap evict every tile as soon as it lands.
            land_cover_limit_mb: Some(1),
            lidar_surfaces_limit_mb: None,
            point_clouds_limit_mb: None,
            coverage_limit_mb: None,
            links_limit_mb: None,
            population_limit_mb: None,
        };

        write_cache_budgets_to(&config_path, budgets).expect("cache budgets should save");
        let loaded = read_cache_budgets_from(&config_path)
            .expect("cache budgets should load")
            .expect("saved cache budgets should exist");

        // Eviction is category-local, so normalization drops the legacy overall
        // cap rather than letting one category evict another's data.
        assert_eq!(loaded.total_limit_mb, None);
        assert_eq!(loaded.terrain_limit_mb, Some(20 * 1024));
        assert_eq!(loaded.map_tiles_limit_mb, None);
        assert_eq!(
            loaded.land_cover_limit_mb,
            Some(crate::engine::disk_cache::MIN_LIMIT_MB)
        );

        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn missing_cache_budgets_use_defaults() {
        let root = test_dir("cache_budgets_missing");
        let config_path = root.join("config").join("cache_budget_config.json");

        assert_eq!(
            read_cache_budgets_from(&config_path).expect("missing budgets should not be an error"),
            None
        );
    }

    #[test]
    fn missing_cache_budgets_apply_suggested_caps_without_a_warning() {
        let root = test_dir("cache_budgets_activation_missing");
        let path = root.join("cache_budget_config.json");

        let activation =
            super::cache_budget_activation_from_result(&path, read_cache_budgets_from(&path));

        assert!(activation.warning.is_none());
        assert_eq!(activation.budgets.terrain_limit_mb, Some(20 * 1024));
        assert_eq!(activation.budgets.map_tiles_limit_mb, Some(2 * 1024));
        assert_eq!(activation.budgets.coverage_limit_mb, Some(1024));
        assert_eq!(activation.budgets.population_limit_mb, None);
        assert_eq!(activation.budgets.total_limit_mb, None);
        assert!(!path.exists(), "loading must not create a saved preference");
    }

    #[test]
    fn cache_budgets_activation_preserves_explicit_uncapped_categories() {
        let root = test_dir("cache_budgets_activation_saved");
        let path = root.join("cache_budget_config.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, r#"{"terrain_limit_mb":4096}"#).unwrap();

        let activation =
            super::cache_budget_activation_from_result(&path, read_cache_budgets_from(&path));

        assert!(activation.warning.is_none());
        assert_eq!(activation.budgets.terrain_limit_mb, Some(4096));
        assert_eq!(activation.budgets.map_tiles_limit_mb, None);
        assert_eq!(activation.budgets.coverage_limit_mb, None);
        assert_eq!(activation.budgets.point_clouds_limit_mb, None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn malformed_cache_budgets_preserve_the_warning_for_the_desktop() {
        let root = test_dir("cache_budgets_malformed");
        let path = root.join("cache_budget_config.json");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(&path, "{invalid json").unwrap();

        let activation =
            super::cache_budget_activation_from_result(&path, read_cache_budgets_from(&path));

        assert!(!activation.budgets.any_limit());
        let warning = activation
            .warning
            .expect("desktop must receive the load failure");
        assert!(warning.contains(&path.display().to_string()));
        assert!(warning.contains("disabled"));
        assert!(warning.contains("save"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn unreadable_cache_budgets_preserve_the_file_error_for_the_desktop() {
        let root = test_dir("cache_budgets_unreadable");
        let path = root.join("cache_budget_config.json");
        // A directory at the file path gives a portable read failure, including
        // on Windows where read-only permissions do not prevent reading.
        std::fs::create_dir_all(&path).unwrap();
        let error = read_cache_budgets_from(&path).expect_err("directory cannot be read as JSON");
        let reason = error.to_string();

        let activation = super::cache_budget_activation_from_result(&path, Err(error));

        assert!(!activation.budgets.any_limit());
        let warning = activation
            .warning
            .expect("desktop must receive the file error");
        assert!(warning.contains(&reason));
        let _ = std::fs::remove_dir_all(root);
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
