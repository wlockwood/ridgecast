//! File locations, cache policy and propagation defaults shared by all front ends.

use crate::save_diagnostics::SaveOperation;
use directories::ProjectDirs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const CACHE_CONFIG_FILE: &str = "cache_config.txt";
const CACHE_BUDGET_CONFIG_FILE: &str = "cache_budget_config.json";
const PROPAGATION_CONFIG_FILE: &str = "propagation_config.json";
const POPULATION_SOURCES_CONFIG_FILE: &str = "population_sources.json";
/// Budgets to apply at startup, plus a user-facing warning when the saved file was unreadable.
pub struct CacheBudgetActivation {
    pub budgets: crate::engine::disk_cache::CacheBudgets,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CacheLayout {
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
    pub fn resolve(cache_override: Option<&Path>) -> Self {
        #[cfg(feature = "test-support")]
        let cache_override = cache_override.or_else(|| TEST_STORAGE.get().map(PathBuf::as_path));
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
    pub fn create_directories(&self) -> io::Result<()> {
        self.prepare_directories()?;
        self.activate_with_budgets(Self::budgets_for_activation());
        Ok(())
    }

    /// Only prepares storage. A pending cache-root request must not change the
    /// active process-wide caches until the UI accepts its result.
    pub fn prepare_directories(&self) -> io::Result<()> {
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
    pub fn budgets_for_activation() -> crate::engine::disk_cache::CacheBudgets {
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
    pub fn activate_with_budgets(&self, budgets: crate::engine::disk_cache::CacheBudgets) {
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
pub fn performance_log_path() -> PathBuf {
    app_config_path("performance-log.jsonl")
}

/// Per-user config path for `file_name`; falls back to the working directory if the platform
/// config directory cannot be determined.
pub fn app_config_path(file_name: &str) -> PathBuf {
    #[cfg(feature = "test-support")]
    if let Some(root) = TEST_STORAGE.get() {
        return root.join("prefs").join(file_name);
    }

    ProjectDirs::from("com", "ridgecast", "ridgecast")
        .map(|dirs| dirs.config_dir().join(file_name))
        .unwrap_or_else(|| PathBuf::from(file_name))
}

/// Set only by a dedicated test process. Background workers must see the
/// same isolated data root as the thread driving the desktop frames.
#[cfg(feature = "test-support")]
pub static TEST_STORAGE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Writes a complete settings file beside its destination before replacing it.
/// The old file stays readable if writing, syncing, or renaming fails.
pub fn write_settings_atomically(path: &Path, content: &[u8]) -> io::Result<()> {
    write_settings_atomically_with(path, |file| file.write_all(content))
}

fn write_settings_atomically_with(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = stage_atomic_write(path, write)?;
    publish_atomic_write(path, temporary)
}

pub fn stage_atomic_write(
    path: &Path,
    write: impl FnOnce(&mut std::fs::File) -> io::Result<()>,
) -> io::Result<tempfile::TempPath> {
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
    Ok(temporary.into_temp_path())
}

pub fn publish_atomic_write(path: &Path, temporary: tempfile::TempPath) -> io::Result<()> {
    std::fs::rename(&temporary, path).map_err(|error| {
        crate::save_diagnostics::contextual_error(path, SaveOperation::ReplaceFile, error)
    })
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
pub fn load_cache_directory() -> io::Result<Option<String>> {
    read_cache_directory_from(&cache_config_path(), Path::new(CACHE_CONFIG_FILE))
}

/// Persists the user-selected cache directory in the per-user config folder.
pub fn save_cache_directory(value: &str) -> io::Result<()> {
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
pub fn load_cache_budgets() -> io::Result<Option<crate::engine::disk_cache::CacheBudgets>> {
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
pub fn load_cache_budget_activation() -> CacheBudgetActivation {
    cache_budget_activation_from_result(
        &app_config_path(CACHE_BUDGET_CONFIG_FILE),
        load_cache_budgets(),
    )
}

pub fn save_cache_budgets(budgets: crate::engine::disk_cache::CacheBudgets) -> io::Result<()> {
    write_cache_budgets_to(&app_config_path(CACHE_BUDGET_CONFIG_FILE), budgets)
}

/// Loads the ordered WorldPop mirror preferences. A missing file deliberately
/// uses the compiled defaults so upgrades retain the public mirror order.
pub fn load_population_sources()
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

/// Loads the saved Site Finder settings, or `None` when the user has never saved any.
pub fn load_site_finder_settings() -> io::Result<Option<SiteFinderSettings>> {
    match std::fs::read_to_string(app_config_path("site_finder_config.json")) {
        Ok(content) => serde_json::from_str::<SiteFinderSettings>(&content)
            .map(|settings| Some(settings.normalized()))
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Persists the ordered WorldPop mirror preferences independently of caches.
pub fn save_population_sources(
    sources: &[crate::engine::geodata_sources::PopulationSource],
) -> io::Result<()> {
    let path = app_config_path(POPULATION_SOURCES_CONFIG_FILE);
    let content = serde_json::to_string_pretty(sources)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    write_settings_atomically(&path, content.as_bytes())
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

pub fn load_propagation_settings()
-> io::Result<Option<crate::engine::propagation::PropagationSettings>> {
    read_propagation_settings_from(&app_config_path(PROPAGATION_CONFIG_FILE))
}

pub fn save_propagation_settings(
    settings: &crate::engine::propagation::PropagationSettings,
) -> io::Result<()> {
    let path = app_config_path(PROPAGATION_CONFIG_FILE);
    let content = serde_json::to_string_pretty(&settings.clone().normalized())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    write_settings_atomically(&path, content.as_bytes())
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoring_objective: Option<crate::engine::site_assumptions::SiteScoringObjective>,
    #[serde(default)]
    pub target_scoring_mode: crate::engine::site_assumptions::TargetScoringMode,
    pub target_direction: crate::engine::site_assumptions::SiteTargetDirection,
    #[serde(default)]
    pub target_min_fade_margin_enabled: bool,
    #[serde(default = "default_target_min_fade_margin_db")]
    pub target_min_fade_margin_db: f64,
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

fn default_target_min_fade_margin_db() -> f64 {
    10.0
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
            scoring_objective: None,
            target_scoring_mode: crate::engine::site_assumptions::TargetScoringMode::Balanced,
            target_direction: Default::default(),
            target_min_fade_margin_enabled: false,
            target_min_fade_margin_db: default_target_min_fade_margin_db(),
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
    pub fn effective_objective(&self) -> crate::engine::site_assumptions::SiteScoringObjective {
        self.scoring_objective
            .unwrap_or(if self.grade_by_population {
                crate::engine::site_assumptions::SiteScoringObjective::Population
            } else {
                crate::engine::site_assumptions::SiteScoringObjective::Geographic
            })
    }

    /// Clamps hand-edited or stale values to the ranges the Site Finder UI allows.
    pub fn normalized(mut self) -> Self {
        self.resolution_m = self.resolution_m.clamp(1.0, 500.0);
        self.recursion = self.recursion.min(5);
        self.opacity = self.opacity.clamp(0.0, 1.0);
        self.jealousy = self.jealousy.clamp(0.0, 1.0);
        self.cluster_radius = self.cluster_radius.min(32);
        self.water_weight = self.water_weight.clamp(0.0, 1.0);
        self.water_coastline_distance_km = self.water_coastline_distance_km.clamp(0.1, 50.0);
        self.target_min_fade_margin_db = if self.target_min_fade_margin_db.is_finite() {
            self.target_min_fade_margin_db.clamp(-20.0, 60.0)
        } else {
            default_target_min_fade_margin_db()
        };
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Write};
    use std::path::PathBuf;
    // create_directories activates both process-wide services. Their roots
    // must stay stable between a LiDAR test seeding a tile and decoding it.
    struct ActiveLayout {
        directories: crate::engine::disk_cache::CacheDirectories,
        budgets: crate::engine::disk_cache::CacheBudgets,
        _previous: crate::engine::lidar::cache::TestRootRestore,
        _guard: std::sync::MutexGuard<'static, ()>,
    }
    impl ActiveLayout {
        fn isolate() -> Self {
            let guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (directories, budgets) = crate::engine::disk_cache::test_configuration();
            Self {
                directories,
                budgets,
                _previous: crate::engine::lidar::cache::TestRootRestore::capture(),
                _guard: guard,
            }
        }
    }
    impl Drop for ActiveLayout {
        fn drop(&mut self) {
            crate::engine::disk_cache::configure(
                std::mem::take(&mut self.directories),
                self.budgets,
            );
        }
    }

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
        let _scope = ActiveLayout::isolate();
        let layout = CacheLayout::resolve(Some(&root));

        assert_eq!(layout.map_tiles, root);
        assert_eq!(layout.terrain, root);
        assert_eq!(layout.land_cover, root.join("landcover"));
        assert_eq!(layout.node_sources, root.join("node_sources"));

        layout
            .create_directories()
            .expect("cache directories should be created");
        assert_eq!(
            crate::engine::lidar::cache::root().as_ref(),
            Some(&layout.lidar)
        );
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
        let _scope = ActiveLayout::isolate();
        let layout = CacheLayout::resolve(Some(&root));
        layout
            .create_directories()
            .expect("cache directories should be created");
        assert_eq!(
            crate::engine::lidar::cache::root().as_ref(),
            Some(&layout.lidar)
        );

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
}
