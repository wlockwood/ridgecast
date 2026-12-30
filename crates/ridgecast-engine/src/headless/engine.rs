//! The shared, long-lived data layer a headless caller works through.
//!
//! [`Engine`] owns the terrain, land-cover and population managers and the disk
//! caches behind them. It is built once per process and shared by every
//! operation, because these managers exist to amortize downloads: a fresh set
//! per request would re-fetch gigabytes of terrain each time.
//!
//! The caches are deliberately the same directories the desktop application
//! uses (`crate::shared_config::CacheLayout`), so terrain already downloaded in the
//! GUI is reused here and the other way round.

use crate::engine::gpu::GpuEngine;
use crate::engine::landcover::{LandCoverConfig, LandCoverManager};
use crate::engine::population::PopulationManager;
use crate::engine::propagation::PropagationSettings;
use crate::engine::terrain::{TerrainManager, TerrainManagerConfig};
use crate::shared_config::CacheLayout;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Workspace configuration, read from [`EngineOptions::workspace`]. The same
/// names the desktop application reads from its working directory.
const TERRAIN_CONFIG_FILE: &str = "terrain_config.json";
const LAND_COVER_SOURCES_FILE: &str = "landcover_sources.json";

struct WorkspaceConfiguration {
    terrain: TerrainManagerConfig,
    land_cover: LandCoverConfig,
    loaded_files: Vec<PathBuf>,
}

fn load_workspace_configuration(workspace: &Path) -> WorkspaceConfiguration {
    let mut loaded_files = Vec::new();
    let terrain = load_workspace_file(
        workspace.join(TERRAIN_CONFIG_FILE),
        &mut loaded_files,
        |path| {
            let content = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
            serde_json::from_str(&content).map_err(|error| error.to_string())
        },
    );
    let land_cover = load_workspace_file(
        workspace.join(LAND_COVER_SOURCES_FILE),
        &mut loaded_files,
        LandCoverConfig::load_local_sources_manifest,
    );
    WorkspaceConfiguration {
        terrain,
        land_cover,
        loaded_files,
    }
}

fn load_workspace_file<T: Default>(
    path: PathBuf,
    loaded_files: &mut Vec<PathBuf>,
    load: impl FnOnce(&Path) -> Result<T, String>,
) -> T {
    // Keep missing optional files quiet, while distinguishing access failures
    // from an absent configuration before invoking loaders with string errors.
    let result = match std::fs::metadata(&path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(error) => Err(error.to_string()),
        Ok(_) => load(&path),
    };
    match result {
        Ok(config) => {
            loaded_files.push(path);
            config
        }
        Err(error) => {
            eprintln!(
                "Could not load workspace configuration {}: {error}; using defaults",
                path.display()
            );
            T::default()
        }
    }
}

/// How an [`Engine`] should treat the network.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkAccess {
    /// Download terrain, land cover and population data on demand.
    #[default]
    Online,
    /// Never download. Anything not already cached reads as unavailable, which
    /// is reported rather than silently treated as flat ground.
    ///
    /// This is a ceiling set by whoever started the engine: a later settings
    /// change can never re-enable downloads. See [`Engine::offline_is_locked`].
    Offline,
}

/// Options for building an [`Engine`].
#[derive(Clone, Debug, Default)]
pub struct EngineOptions {
    /// Cache root. `None` uses the same location as the desktop application.
    pub cache_dir: Option<PathBuf>,
    /// Whether downloads are permitted.
    pub access: NetworkAccess,
    /// Try to bring up the GPU compute engine. Falls back to CPU when it fails,
    /// which is normal on a machine with no usable adapter.
    pub use_gpu: bool,
    /// The folder `terrain_config.json` and `landcover_sources.json` are read
    /// from. `None` uses the working directory, as the desktop application does.
    /// Those files choose download mirrors and local raster sources, so a caller
    /// started in a folder it does not control should name a trusted one here.
    pub workspace: Option<PathBuf>,
}

/// The shared data layer: terrain, land cover, population, and optional GPU.
pub struct Engine {
    terrain: Arc<TerrainManager>,
    land_cover: Arc<LandCoverManager>,
    population: Arc<PopulationManager>,
    gpu: Option<Arc<GpuEngine>>,
    cache_layout: CacheLayout,
    /// Clutter heights and densities per land-cover class. Held here rather
    /// than per request so a caller can set it once for a whole session.
    land_cover_config: Mutex<LandCoverConfig>,
    /// Guards changes to the process-global propagation model.
    ///
    /// [`crate::engine::propagation::configure`] writes a process-wide static
    /// used by compatibility entry points. Explicit workers retain a snapshot,
    /// but compatibility operations still need serialized default selection;
    /// see [`Engine::with_propagation`].
    propagation: Mutex<PropagationSettings>,
    /// Serializes compatibility operations without holding the readable snapshot lock.
    propagation_operation: Mutex<()>,
    model_revision: std::sync::atomic::AtomicU64,
    /// Set when the engine was started offline. Downloads then stay off for
    /// the life of the process, whatever a settings change asks for.
    offline_locked: std::sync::atomic::AtomicBool,
    /// Where workspace configuration was read from.
    workspace: PathBuf,
    /// Successfully parsed workspace files, captured during construction.
    workspace_config_files: Vec<PathBuf>,
}

/// Isolates validation/reporting tests from process-wide cache activation.
/// Settings tests still call the real setters, so keep their shared guard until
/// the previous propagation and download defaults are restored in `Drop`.
#[cfg(test)]
pub(crate) struct TestEngine {
    engine: Engine,
    _scratch: tempfile::TempDir,
    previous_propagation: PropagationSettings,
    _offline: crate::engine::download_tracker::TestOfflineScope,
}

#[cfg(test)]
impl TestEngine {
    /// Exercise changes without publishing new propagation defaults.
    pub(super) fn set_test_propagation(&mut self, settings: PropagationSettings) {
        *self.engine.propagation.get_mut().unwrap() = settings;
    }

    pub(crate) fn new() -> Self {
        let offline = crate::engine::download_tracker::TestOfflineScope::new();
        let previous_propagation = crate::engine::propagation::settings();
        let scratch = tempfile::tempdir().unwrap();
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            TerrainManagerConfig {
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let land_cover = Arc::new(LandCoverManager::new(Some(
            scratch.path().join("landcover"),
        )));
        Self {
            engine: Engine::for_profile_tests(
                scratch.path(),
                terrain,
                land_cover,
                PropagationSettings::default(),
                LandCoverConfig::default(),
            ),
            _scratch: scratch,
            previous_propagation,
            _offline: offline,
        }
    }
}

#[cfg(test)]
impl std::ops::Deref for TestEngine {
    type Target = Engine;

    fn deref(&self) -> &Engine {
        &self.engine
    }
}

#[cfg(test)]
impl Drop for TestEngine {
    fn drop(&mut self) {
        crate::engine::propagation::configure(self.previous_propagation.clone());
    }
}

impl Engine {
    #[cfg(test)]
    pub(crate) fn for_profile_tests(
        root: &Path,
        terrain: Arc<TerrainManager>,
        land_cover: Arc<LandCoverManager>,
        propagation: PropagationSettings,
        land_cover_config: LandCoverConfig,
    ) -> Self {
        Self::from_shared_managers(
            root,
            terrain,
            land_cover,
            Arc::new(PopulationManager::with_sources(
                Some(root.join("population")),
                Vec::new(),
            )),
            propagation,
            land_cover_config,
        )
    }

    /// Borrow an already configured desktop data layer for explicit CPU requests.
    /// No cache activation, workspace reads or global setting changes.
    pub fn from_shared_managers(
        root: &Path,
        terrain: Arc<TerrainManager>,
        land_cover: Arc<LandCoverManager>,
        population: Arc<PopulationManager>,
        propagation: PropagationSettings,
        land_cover_config: LandCoverConfig,
    ) -> Self {
        Self {
            terrain,
            land_cover,
            population,
            gpu: None,
            cache_layout: CacheLayout::resolve(Some(root)),
            land_cover_config: Mutex::new(land_cover_config),
            propagation: Mutex::new(propagation),
            propagation_operation: Mutex::new(()),
            model_revision: Default::default(),
            offline_locked: std::sync::atomic::AtomicBool::new(false),
            workspace: root.to_path_buf(),
            workspace_config_files: Vec::new(),
        }
    }

    /// Builds the data layer, creating cache directories if they are missing.
    ///
    /// This deliberately does not call
    /// [`crate::engine::terrain::register_main_thread`]. A registered thread
    /// skips terrain downloads and solves links serially, so a headless caller
    /// that registered would quietly produce empty results.
    pub fn new(options: EngineOptions) -> Result<Self, String> {
        let configured = crate::shared_config::load_cache_directory()
            .ok()
            .flatten()
            .map(PathBuf::from);
        let isolated = options.cache_dir.is_some();
        let cache_override = options.cache_dir.or(configured);
        let cache_layout = CacheLayout::resolve(cache_override.as_deref());
        cache_layout.create_directories().map_err(|error| {
            format!(
                "Could not prepare cache directory {}: {error}",
                cache_layout.root.display()
            )
        })?;
        if isolated {
            crate::perf_log::use_cache_root(&cache_layout.root);
        }

        let workspace = options.workspace.unwrap_or_else(|| PathBuf::from("."));
        let workspace_config = load_workspace_configuration(&workspace);
        let mut terrain_config = workspace_config.terrain;
        // A command-line switch can tighten the workspace policy. Omitting it
        // must never turn a saved Work Offline preference back into downloads.
        let offline = terrain_config.downloads_offline || options.access == NetworkAccess::Offline;
        terrain_config.downloads_offline = offline;
        let terrain = Arc::new(TerrainManager::with_config(
            Some(cache_layout.terrain.clone()),
            terrain_config,
        ));

        let land_cover = Arc::new(LandCoverManager::new(Some(cache_layout.land_cover.clone())));
        land_cover.preload_cached_tiles();

        let population_sources = crate::shared_config::load_population_sources()
            .ok()
            .flatten()
            .unwrap_or_else(crate::engine::geodata_sources::default_population_sources);
        let population = Arc::new(PopulationManager::with_sources(
            Some(cache_layout.population.clone()),
            population_sources,
        ));
        population.preload_cached_tiles();

        let propagation = crate::shared_config::load_propagation_settings()
            .ok()
            .flatten()
            .unwrap_or_default()
            .normalized();
        crate::engine::propagation::configure(propagation.clone());
        let local_control = crate::export_job::ExportControl::default();
        let _ = terrain.restore_local_sources(&local_control);
        let _ = crate::engine::local_raster::restore_surfaces(
            &propagation.itm_dsm.local_surfaces,
            &local_control,
        );
        let land_config = workspace_config.land_cover;
        if let Err(error) =
            land_cover.configure_worldcover(&land_config.worldcover_sources, &local_control)
        {
            eprintln!("Registered WorldCover sources unavailable: {error}");
        }

        // Blocking, unlike the application's background initialization: a
        // headless caller has no frames to fill while it waits, and the first
        // request should already know whether the GPU path is available.
        let gpu = if options.use_gpu {
            GpuEngine::new().map(Arc::new)
        } else {
            None
        };

        Ok(Self {
            terrain,
            land_cover,
            population,
            gpu,
            cache_layout,
            land_cover_config: Mutex::new(land_config),
            propagation: Mutex::new(propagation),
            propagation_operation: Mutex::new(()),
            model_revision: Default::default(),
            offline_locked: std::sync::atomic::AtomicBool::new(offline),
            workspace,
            workspace_config_files: workspace_config.loaded_files,
        })
    }

    /// The folder workspace configuration was read from.
    pub fn workspace(&self) -> &Path {
        &self.workspace
    }

    /// Workspace configuration files successfully parsed when this engine started.
    /// Later file creation, removal or modification does not change this snapshot.
    pub fn workspace_config_files(&self) -> Vec<PathBuf> {
        self.workspace_config_files.clone()
    }

    /// Whether downloads were disabled when the engine started, which no
    /// settings change can undo.
    pub fn offline_is_locked(&self) -> bool {
        self.offline_locked
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn lock_offline_for_tests(&self) {
        self.offline_locked
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn terrain(&self) -> &Arc<TerrainManager> {
        &self.terrain
    }

    pub fn land_cover(&self) -> &Arc<LandCoverManager> {
        &self.land_cover
    }

    pub fn population(&self) -> &Arc<PopulationManager> {
        &self.population
    }

    pub fn gpu(&self) -> Option<&Arc<GpuEngine>> {
        self.gpu.as_ref()
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_layout.root
    }

    /// The clutter model in force. Cloned because callers hand it to workers.
    pub fn land_cover_config(&self) -> LandCoverConfig {
        self.land_cover_config
            .lock()
            .map(|config| config.clone())
            .unwrap_or_default()
    }

    /// Process-local generation for validating a prepared result at publication.
    pub fn model_revision(&self) -> u64 {
        self.model_revision
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Replaces the clutter model used by later operations; a poisoned lock drops the update.
    pub fn set_land_cover_config(&self, config: LandCoverConfig) {
        if let Ok(mut held) = self.land_cover_config.lock()
            && *held != config
        {
            self.model_revision
                .fetch_add(1, std::sync::atomic::Ordering::Release);
            *held = config;
        }
    }

    /// The clutter model with `enabled` forced on.
    ///
    /// [`crate::engine::site_finder::run_site_finder`] requires this: clutter
    /// heights and attenuation rates read as zero from a disabled config, and it
    /// takes the "should clutter apply" decision as a separate flag.
    pub fn land_cover_config_forced_on(&self) -> LandCoverConfig {
        let mut config = self.land_cover_config();
        config.enabled = true;
        config
    }

    pub fn propagation(&self) -> PropagationSettings {
        self.propagation
            .lock()
            .map(|settings| settings.clone())
            .unwrap_or_default()
    }

    /// Runs `operation` with `settings` in force process-wide.
    ///
    /// Explicit workers capture these defaults and keep their model for the
    /// whole calculation. The lock also protects compatibility operations that
    /// have not yet captured a snapshot. It serializes calls on this Engine;
    /// separate Engine instances still share the process-wide defaults.
    pub fn with_propagation<T>(
        &self,
        settings: PropagationSettings,
        operation: impl FnOnce() -> T,
    ) -> T {
        let _operation = self
            .propagation_operation
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let settings = settings.normalized();
        crate::engine::propagation::configure(settings.clone());
        {
            let mut held = self.propagation.lock().unwrap_or_else(|e| e.into_inner());
            if *held != settings {
                self.model_revision
                    .fetch_add(1, std::sync::atomic::Ordering::Release);
                *held = settings.clone();
            }
        }
        let _snapshot = crate::engine::propagation::enter_settings_snapshot(settings);
        operation()
    }

    /// Whether downloads are currently suppressed.
    ///
    /// Read from the process-wide download tracker rather than the option the
    /// engine was built with, so a later `set_offline` is reflected.
    pub fn is_offline(&self) -> bool {
        crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
    }

    /// Suppresses or re-enables downloads; [`Engine::is_offline`] reflects it afterwards.
    pub fn set_offline(&self, offline: bool) {
        self.terrain
            .set_downloads_offline(offline || self.offline_is_locked());
    }
}

#[cfg(test)]
mod workspace_configuration_tests {
    use super::*;

    #[test]
    fn only_successfully_parsed_workspace_files_are_reported() {
        let workspace = tempfile::tempdir().unwrap();
        let terrain_path = workspace.path().join(TERRAIN_CONFIG_FILE);
        let land_cover_path = workspace.path().join(LAND_COVER_SOURCES_FILE);
        std::fs::write(&terrain_path, "{ invalid json").unwrap();
        let land_cover = LandCoverConfig {
            enabled: false,
            ..Default::default()
        };
        std::fs::write(&land_cover_path, serde_json::to_vec(&land_cover).unwrap()).unwrap();

        let loaded = load_workspace_configuration(workspace.path());
        assert_eq!(loaded.loaded_files, vec![land_cover_path]);
        assert!(!loaded.land_cover.enabled);
        assert_eq!(
            loaded.terrain.downloads_offline,
            TerrainManagerConfig::default().downloads_offline
        );

        std::fs::write(
            &terrain_path,
            serde_json::to_vec(&TerrainManagerConfig::default()).unwrap(),
        )
        .unwrap();
        std::fs::write(workspace.path().join(LAND_COVER_SOURCES_FILE), "invalid").unwrap();
        let loaded = load_workspace_configuration(workspace.path());
        assert_eq!(loaded.loaded_files, vec![terrain_path]);
        assert_eq!(loaded.land_cover, LandCoverConfig::default());
    }

    #[test]
    fn loaded_configuration_snapshot_survives_file_creation_and_removal() {
        let workspace = tempfile::tempdir().unwrap();
        let terrain_path = workspace.path().join(TERRAIN_CONFIG_FILE);
        let land_cover_path = workspace.path().join(LAND_COVER_SOURCES_FILE);
        let terrain = TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        };
        std::fs::write(&terrain_path, serde_json::to_vec(&terrain).unwrap()).unwrap();
        let loaded = load_workspace_configuration(workspace.path());
        assert!(loaded.terrain.downloads_offline);
        assert_eq!(loaded.loaded_files, vec![terrain_path.clone()]);

        std::fs::remove_file(&terrain_path).unwrap();
        std::fs::write(
            &land_cover_path,
            serde_json::to_vec(&LandCoverConfig::default()).unwrap(),
        )
        .unwrap();
        assert_eq!(loaded.loaded_files, vec![terrain_path]);
        assert!(loaded.terrain.downloads_offline);
        let restarted = load_workspace_configuration(workspace.path());
        assert_eq!(restarted.loaded_files, vec![land_cover_path]);
    }
}
