//! One bounded cancelable source worker with immutable assumptions and stale-result checks.
use super::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::engine::local_raster::{self, LocalRasterSource, LocalSurfacePair, RasterRole};
use crate::export_job::ExportControl;
use eframe::egui;
use std::sync::mpsc;
/// UI state for the local-source window. At most one worker (`rx`) runs at a time.
#[derive(Default)]
pub(crate) struct LocalDataState {
    pub(crate) open: bool,
    /// False requests a worker that re-reads and re-validates all registered sources.
    restored: bool,
    /// Whether `landcover_sources.json` has been read this session (or a restore was requested).
    loaded_manifest: bool,
    /// Import kind: 0 bare-earth DEM, 1 DSM/DTM pair, 2 WorldCover crop.
    role: u8,
    datum: String,
    control: ExportControl,
    rx: Option<mpsc::Receiver<Result<Reply, String>>>,
    status: String,
    /// Serialized settings the running worker started with; a mismatch on completion means the
    /// result was computed under stale assumptions and is dropped.
    stamp: Option<String>,
}

impl LocalDataState {
    pub(crate) fn ready_for_cache_change(&self) -> bool {
        self.restored && self.rx.is_none()
    }
}
/// A worker's result, applied on the UI thread by `poll_local_data`.
enum Reply {
    Restored(
        crate::engine::landcover::LandCoverConfig,
        Vec<String>,
        Option<crate::engine::landcover::PreparedWorldCover>,
    ),
    Dem(LocalRasterSource),
    Surface(Box<LocalSurfacePair>),
    WorldCover(LocalRasterSource),
}
impl RidgeCastApp {
    /// Cancels any running worker and schedules a fresh restore on the next poll. The manifest is
    /// not re-read (`loaded_manifest = true`), so the in-memory config is kept.
    pub(crate) fn request_local_source_restore(&mut self) {
        self.local_data.control.cancel();
        self.local_data.restored = false;
        self.local_data.loaded_manifest = true;
    }
    /// Fingerprint of every setting that changes how local sources are interpreted.
    fn local_data_stamp(&self) -> String {
        serde_json::to_string(&(
            self.terrain_manager.config(),
            &self.propagation_settings,
            &self.land_cover_config,
        ))
        .unwrap_or_default()
    }
    /// Per-frame UI-thread pump: starts the restore worker if needed, then applies at most one
    /// finished reply. File reads and decoding happen only on the spawned thread.
    pub(crate) fn poll_local_data(&mut self, ctx: &egui::Context) {
        if !self.local_data.restored && self.local_data.rx.is_none() {
            self.local_data.restored = true;
            self.local_data.control = ExportControl::default();
            self.local_data.stamp = Some(self.local_data_stamp());
            let control = self.local_data.control.clone();
            let terrain = self.terrain_manager.clone();
            let pairs = self.propagation_settings.itm_dsm.local_surfaces.clone();
            let fallback = self.land_cover_config.clone();
            let read_manifest = !self.local_data.loaded_manifest;
            self.local_data.loaded_manifest = true;
            let (tx, rx) = mpsc::channel();
            self.local_data.rx = Some(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let mut errors = terrain.restore_local_sources(&control);
                errors.extend(local_raster::restore_surfaces(&pairs, &control));
                let config = if read_manifest {
                    crate::engine::landcover::LandCoverConfig::load_local_sources_manifest(
                        std::path::Path::new("landcover_sources.json"),
                    )
                    .ok()
                    .unwrap_or(fallback)
                } else {
                    fallback
                };
                let prepared = match crate::engine::landcover::LandCoverManager::prepare_worldcover(
                    &config.worldcover_sources,
                    &control,
                ) {
                    Ok(prepared) => Some(prepared),
                    Err(e) => {
                        errors.push(e);
                        None
                    }
                };
                let _ = tx.send(Ok(Reply::Restored(config, errors, prepared)));
                ctx.request_repaint();
            });
        }
        let Some(rx) = &self.local_data.rx else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.local_data.rx = None;
                return;
            }
        };
        self.local_data.rx = None;
        if self
            .local_data
            .stamp
            .take()
            .is_some_and(|stamp| stamp != self.local_data_stamp())
        {
            self.local_data.status =
                "Source assumptions changed while the worker ran; retry with current settings."
                    .into();
            self.local_data.restored = false;
            return;
        }
        if self.local_data.control.canceled() {
            self.local_data.status = "Source operation canceled.".into();
            return;
        }
        match reply {
            Ok(Reply::Restored(config, mut errors, prepared)) => {
                // Failed current sources must not leave removed sources active.
                // Stale and canceled workers have already been rejected above.
                if let Err(e) = self
                    .land_cover_manager
                    .apply_worldcover(prepared.unwrap_or_default())
                {
                    errors.push(e);
                }
                self.land_cover_config = config;
                self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
                self.local_data.status = if errors.is_empty() {
                    "Registered sources restored and checked.".into()
                } else {
                    errors.join("\n")
                };
            }
            Ok(Reply::Dem(source)) => {
                let mut config = self.terrain_manager.config();
                if config.local_dem_sources.len() >= local_raster::MAX_SOURCES {
                    self.local_data.status = format!(
                        "At most {} local DEM sources may be registered.",
                        local_raster::MAX_SOURCES
                    );
                    return;
                }
                config
                    .local_dem_sources
                    .retain(|s| s.sha256 != source.sha256);
                config.local_dem_sources.push(source);
                self.terrain_manager.update_config(config);
                self.save_terrain_config();
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
                self.local_data.status = "Local bare-earth DEM registered.".into();
            }
            Ok(Reply::Surface(pair)) => {
                if self.propagation_settings.itm_dsm.local_surfaces.len()
                    >= local_raster::MAX_SURFACE_PAIRS
                {
                    self.local_data.status = format!(
                        "At most {} DSM/DTM pairs may be registered.",
                        local_raster::MAX_SURFACE_PAIRS
                    );
                    return;
                }
                self.propagation_settings.itm_dsm.local_surfaces.push(*pair);
                crate::engine::propagation::configure(self.propagation_settings.clone());
                self.save_propagation_settings();
                self.trigger_recalculation(ctx, None);
                self.trigger_coverage_for_selection(ctx, false);
                self.local_data.status="Aligned survey registered. Enable ITM measured blob/corridor treatment to use it.".into();
            }
            Ok(Reply::WorldCover(source)) => {
                self.land_cover_config
                    .worldcover_sources
                    .retain(|s| s.sha256 != source.sha256);
                self.land_cover_config.worldcover_sources.push(source);
                self.save_local_sources();
                self.local_data.restored = false;
                self.local_data.status =
                    "ESA WorldCover 2021 v200 crop registered; NLCD retains priority.".into();
            }
            Err(e) => self.local_data.status = e,
        }
    }
    /// Spawns the file-picker and import worker, so the native dialog never blocks the UI thread.
    fn start_local_import(&mut self, ctx: &egui::Context) {
        if self.local_data.rx.is_some() {
            return;
        }
        self.local_data.control = ExportControl::default();
        self.local_data.stamp = Some(self.local_data_stamp());
        let control = self.local_data.control.clone();
        let role = self.local_data.role;
        let datum = self.local_data.datum.clone();
        let terrain = self.terrain_manager.clone();
        let cover = self.land_cover_manager.clone();
        let cache = terrain.cache_dir().to_path_buf();
        let (tx, rx) = mpsc::channel();
        self.local_data.rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let picker =
                    rfd::AsyncFileDialog::new().add_filter("WGS84 GeoTIFF", &["tif", "tiff"]);
                let Some(file) = pollster::block_on(
                    picker
                        .set_title(if role == 1 {
                            "Select surveyed DSM"
                        } else {
                            "Select local raster"
                        })
                        .pick_file(),
                ) else {
                    return Err("Import canceled.".into());
                };
                control.check()?;
                match role {
                    1 => {
                        let Some(ground) = pollster::block_on(
                            rfd::AsyncFileDialog::new()
                                .add_filter("WGS84 DTM GeoTIFF", &["tif", "tiff"])
                                .set_title("Select matching bare-earth DTM")
                                .pick_file(),
                        ) else {
                            return Err("Import canceled.".into());
                        };
                        Ok(Reply::Surface(Box::new(local_raster::import_surface_pair(
                            file.path(),
                            ground.path(),
                            &cache,
                            "metres",
                            &datum,
                            &control,
                        )?)))
                    }
                    2 => {
                        let raster = local_raster::import(
                            file.path(),
                            cover.cache_dir(),
                            RasterRole::EsaWorldCover2021,
                            "categorical",
                            "ESA WorldCover 2021 v200",
                            &control,
                        )?;
                        Ok(Reply::WorldCover(raster.source))
                    }
                    _ => {
                        let raster = local_raster::import(
                            file.path(),
                            &cache,
                            RasterRole::BareEarthDem,
                            "metres",
                            &datum,
                            &control,
                        )?;
                        let source = raster.source.clone();
                        terrain.local_source_store().insert(raster)?;
                        Ok(Reply::Dem(source))
                    }
                }
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
    /// Draws the window. Any edit re-saves configs and invalidates cached RF results via
    /// `trigger_recalculation` and a restore.
    pub(crate) fn show_local_data(&mut self, ctx: &egui::Context) {
        if !self.local_data.open {
            return;
        }
        let mut open = true;
        let mut import = false;
        let mut changed = false;
        let cache_pending = self.cache_directory_pending();
        let mut config = self.terrain_manager.config();
        let units = self.unit_system;
        const ROLE_LABELS: [&str; 3] = [
            "Bare-earth DEM",
            "Surveyed DSM/DTM pair",
            "ESA WorldCover 2021 v200 crop",
        ];
        window_layout::fit_to_contents(
            egui::Window::new("Local Terrain and Surface Sources")
                .open(&mut open)
                .default_width(520.0),
            ctx,
        )
        .show(ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::LocalData);
                ui.label("North-up WGS84 PixelIsArea GeoTIFFs: at most 128 MiB and 16 million pixels. DEM/DTM/DSM must use metres. Imports retain a checked content copy.");
                if cache_pending {
                    ui.small("Local source editing is available after the cache folder switch finishes.");
                }
                ui.add_enabled_ui(!cache_pending && self.local_data.rx.is_none(), |ui| {
                    egui::ComboBox::from_label("Import source")
                        .selected_text(ROLE_LABELS[self.local_data.role as usize])
                        .show_ui(ui, |ui| {
                            for (i, label) in ROLE_LABELS.iter().enumerate() {
                                ui.selectable_value(&mut self.local_data.role, i as u8, *label)
                                    .on_hover_text("Declare the actual role; a DSM is never treated as bare-earth terrain.");
                            }
                        })
                        .response
                        .on_hover_text("Choose the source interpretation before opening a file.");
                    if self.local_data.role != 2 {
                        ui.horizontal(|ui| {
                            ui.label("Vertical datum:");
                            ui.text_edit_singleline(&mut self.local_data.datum)
                                .on_hover_text("Declare the survey reference, such as NAVD88 or EGM2008. No datum conversion is performed.");
                        });
                    }
                    if ui
                        .add_enabled(
                            self.local_data.role == 2
                                || !self.local_data.datum.trim().is_empty(),
                            egui::Button::new("Select GeoTIFF..."),
                        )
                        .on_hover_text("Validate files on a cancelable worker. Surface import asks for DSM then matching DTM.")
                        .clicked()
                    {
                        import = true;
                    }
                    changed |= ui
                        .checkbox(
                            &mut config.local_dem_first,
                            "Prefer local DEM before built-in terrain",
                        )
                        .on_hover_text("NoData retains the normal fallback cascade.")
                        .changed();
                    let mut remove = None;
                    let mut up = None;
                    for (i, source) in config.local_dem_sources.iter_mut().enumerate() {
                        ui.horizontal(|ui| {
                            changed |= ui
                                .checkbox(&mut source.enabled, &source.name)
                                .on_hover_text(format!(
                                    "{}; {}; SHA256 {}",
                                    source.vertical_units,
                                    source.vertical_datum,
                                    source.sha256
                                ))
                                .changed();
                            if ui
                                .add_enabled(i > 0, egui::Button::new("Earlier"))
                                .on_hover_text("Move this DEM earlier in source priority.")
                                .clicked()
                            {
                                up = Some(i);
                            }
                            if ui
                                .button("Remove")
                                .on_hover_text("Unregister and invalidate RF identity; retain the imported content copy.")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                            changed |= units
                                .height_drag(ui, &mut source.vertical_offset_m, -1000.0..=1000.0, " offset")
                                .on_hover_text("Explicit vertical offset for terrain datum alignment.")
                                .changed();
                        });
                    }
                    if let Some(i) = remove {
                        config.local_dem_sources.remove(i);
                        changed = true;
                    }
                    if let Some(i) = up {
                        config.local_dem_sources.swap(i, i - 1);
                        changed = true;
                    }
                    let mut remove = None;
                    for (i, pair) in self
                        .propagation_settings
                        .itm_dsm
                        .local_surfaces
                        .iter_mut()
                        .enumerate()
                    {
                        ui.horizontal(|ui| {
                            changed |= ui
                                .checkbox(
                                    &mut pair.enabled,
                                    format!("DSM/DTM: {} / {}", pair.dsm.name, pair.dtm.name),
                                )
                                .on_hover_text("Height is max(DSM-DTM,0). Missing pixels retain categorical clutter; the selected DEM remains authoritative.")
                                .changed();
                            if ui
                                .button("Remove pair")
                                .on_hover_text("Unregister and invalidate survey RF identity.")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        self.propagation_settings.itm_dsm.local_surfaces.remove(i);
                        changed = true;
                    }
                    let mut remove = None;
                    for (i, source) in self
                        .land_cover_config
                        .worldcover_sources
                        .iter_mut()
                        .enumerate()
                    {
                        ui.horizontal(|ui| {
                            changed |= ui
                                .checkbox(
                                    &mut source.enabled,
                                    format!("WorldCover: {}", source.name),
                                )
                                .on_hover_text("Original v200 classes retained; RF crosswalk is an approximation.")
                                .changed();
                            if ui
                                .button("Remove crop")
                                .on_hover_text("Unregister and invalidate class mapping identity.")
                                .clicked()
                            {
                                remove = Some(i);
                            }
                        });
                    }
                    if let Some(i) = remove {
                        self.land_cover_config.worldcover_sources.remove(i);
                        changed = true;
                    }
                });
                if self.local_data.rx.is_some()
                    && ui
                        .button("Cancel source work")
                        .on_hover_text("Cancel reading or decoding; authored manifests apply only after success.")
                        .clicked()
                {
                    self.local_data.control.cancel();
                }
                if !self.local_data.status.is_empty() {
                    ui.label(&self.local_data.status);
                }
            })
        });
        self.local_data.open = open;
        if changed {
            self.terrain_manager.update_config(config);
            crate::engine::propagation::configure(self.propagation_settings.clone());
            self.save_terrain_config();
            self.save_propagation_settings();
            self.save_local_sources();
            self.local_data.restored = false;
            self.trigger_recalculation(ctx, None);
            self.trigger_coverage_for_selection(ctx, false);
        }
        if import {
            self.start_local_import(ctx);
        }
    }
}
