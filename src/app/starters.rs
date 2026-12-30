//! A starter has a private cache lifetime and no source file to overwrite.
//! Prepare everything on a worker and publish only after the document guard
//! accepts the load. A stale reply must never switch the live offline policy.
use super::{
    RidgeCastApp,
    network_document::{NetworkLoadRequest, loaded_document_baseline},
};
use crate::{
    engine::{
        coverage_cache::CoverageCache, landcover::LandCoverManager, population::PopulationManager,
        propagation::PropagationSettings, terrain::TerrainManager,
    },
    map::{tiles::BaseMap, water_vector::WaterVectorService},
};
use eframe::egui;
use ridgecast_engine::starter::Scenario;
use std::{
    path::PathBuf,
    sync::{Arc, Mutex, atomic::Ordering, mpsc},
};

struct Scratch(Option<tempfile::TempDir>);
impl Drop for Scratch {
    fn drop(&mut self) {
        // A stale reply can be discarded by the frame loop. Directory cleanup
        // includes TIFFs and cached coverage, so leave it to a worker.
        if let Some(dir) = self.0.take() {
            rayon::spawn(move || drop(dir));
        }
    }
}
struct Environment {
    terrain: Arc<TerrainManager>,
    land: Arc<LandCoverManager>,
    population: Arc<PopulationManager>,
    water: Arc<WaterVectorService>,
    cache: Arc<Mutex<CoverageCache>>,
    root: PathBuf,
    map_dir: PathBuf,
    propagation: PropagationSettings,
    base: BaseMap,
    amateur: bool,
    show: bool,
    opacity: f32,
}
pub(super) struct Active {
    pub(super) scenario: Scenario,
    previous: Environment,
    _scratch: Scratch,
}
struct Ready {
    mesh: crate::graph::routing::MeshNetwork,
    baseline: Arc<crate::graph::routing::MeshState>,
    active: Active,
}
pub(super) struct Loading {
    request: NetworkLoadRequest,
    rx: mpsc::Receiver<Result<Ready, String>>,
}

impl Ready {
    fn prepare(
        scenario: Scenario,
        ctx: &egui::Context,
        check: impl Fn() -> Result<(), String>,
    ) -> Result<Self, String> {
        let temp = tempfile::Builder::new()
            .prefix("ridgecast-starter-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let root = temp.path().join(scenario.slug());
        let pack = scenario.materialize(&root, &check)?;
        check()?;
        let baseline = loaded_document_baseline(&pack.mesh);
        let previous = Environment {
            terrain: pack.terrain,
            land: pack.land,
            population: Arc::new(PopulationManager::with_sources(
                Some(root.join("population")),
                vec![],
            )),
            water: Arc::new(WaterVectorService::new(
                root.clone(),
                super::repaint_wake(ctx),
            )),
            cache: Arc::new(Mutex::new(CoverageCache::new(&root))),
            map_dir: root.clone(),
            root,
            propagation: Default::default(),
            base: BaseMap::None,
            amateur: false,
            show: true,
            opacity: 1.,
        };
        Ok(Self {
            mesh: pack.mesh,
            baseline,
            active: Active {
                scenario,
                previous,
                _scratch: Scratch(Some(temp)),
            },
        })
    }
}
impl RidgeCastApp {
    pub(super) fn start_starter(&mut self, ctx: &egui::Context, scenario: Scenario) {
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        self.loading_starter = Some(Loading { request, rx });
        rayon::spawn(move || {
            let result = Ready::prepare(scenario, &ctx, || {
                if cancel.load(Ordering::Relaxed) {
                    Err("Starter cancelled.".into())
                } else {
                    Ok(())
                }
            });
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub(super) fn poll_starter(&mut self, ctx: &egui::Context) {
        let Some(job) = self.loading_starter.take() else {
            return;
        };
        if !self.network_document.is_current_load(job.request) {
            return;
        }
        let result = match job.rx.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => {
                self.loading_starter = Some(job);
                return;
            }
            Err(_) => Err("Starter preparation stopped.".into()),
        };
        if !self.network_document.finish_load(job.request) {
            self.error_dialog =
                Some("The project changed. Reopen the starter after saving your edits.".into());
            return;
        }
        self.coverage_settings.workspace_ready = true;
        match result {
            Ok(Ready {
                mesh,
                baseline,
                mut active,
            }) if !self.cache_directory_pending() => {
                self.leave_starter(ctx);
                self.swap_environment(ctx, &mut active.previous);
                self.current_network_path = None;
                self.mesh = mesh;
                self.finish_network_install(baseline, ctx, true);
                self.starter = Some(active);
            }
            Ok(_) => {
                self.error_dialog =
                    Some("Wait for the cache change before opening a starter.".into())
            }
            Err(error) => self.error_dialog = Some(error),
        }
    }

    pub(super) fn leave_starter(&mut self, ctx: &egui::Context) {
        if let Some(mut active) = self.starter.take() {
            self.swap_environment(ctx, &mut active.previous);
        }
    }

    fn swap_environment(&mut self, ctx: &egui::Context, other: &mut Environment) {
        use std::mem::swap;
        swap(&mut self.terrain_manager, &mut other.terrain);
        swap(&mut self.land_cover_manager, &mut other.land);
        swap(&mut self.population_manager, &mut other.population);
        swap(&mut self.water_vector, &mut other.water);
        swap(&mut self.active_cache_root, &mut other.root);
        swap(&mut self.coverage_display.cache_mgr, &mut other.cache);
        swap(
            &mut self.radio_settings.propagation_settings,
            &mut other.propagation,
        );
        swap(&mut self.layers.show_srtm_options, &mut other.show);
        swap(&mut self.layers.terrain_opacity, &mut other.opacity);
        swap(&mut self.map_manager.base_map, &mut other.base);
        // Real stations do not belong on the synthetic landscape and their
        // overlay prevents switching into 3D in Advanced mode.
        swap(&mut self.amateur.show_overlay, &mut other.amateur);
        self.terrain_manager.activate_runtime_config();
        crate::engine::propagation::configure(self.radio_settings.propagation_settings.clone());
        self.map_manager.srtm_tiles = Some(
            crate::map::srtm::SrtmTiles::new(self.terrain_manager.clone(), ctx.clone())
                .with_land_cover(self.land_cover_manager.clone())
                .with_water(self.water_vector.clone()),
        );
        self.map_manager.land_cover_tiles = Some(crate::map::landcover::LandCoverTiles::new(
            self.land_cover_manager.clone(),
            ctx.clone(),
        ));
        self.map_manager.dsm_tiles = Some(crate::map::dsm::DsmTiles::new(ctx.clone()));
        let previous = self.map_3d.cache_directory();
        self.map_3d
            .rebind_cache(std::mem::replace(&mut other.map_dir, previous));
        self.invalidate_link_profile_sources();
    }
}
