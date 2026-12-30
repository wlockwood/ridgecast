//! Desktop archive workers and explicit assumption adoption.
use super::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::{
    export_job::ExportControl,
    project_bundle::{ImportedBundle, ProjectAssumptions},
};
use std::{
    path::{Path, PathBuf},
    sync::mpsc,
};

/// UI-side state for one export/import worker at a time. `pending` is an
/// extracted bundle awaiting the user's Open decision; `adoption` carries its
/// assumptions to be applied once that exact file has loaded.
#[derive(Default)]
pub(crate) struct ProjectBundleState {
    receiver: Option<mpsc::Receiver<BundleReply>>,
    control: ExportControl,
    status: Option<String>,
    pending: Option<ImportedBundle>,
    adopt: bool,
    adoption: Option<(PathBuf, ProjectAssumptions)>,
}
enum BundleReply {
    Exported(Result<Option<PathBuf>, String>),
    Imported {
        epoch: u64,
        result: Box<Result<Option<ImportedBundle>, String>>,
    },
}
impl ProjectBundleState {
    pub(crate) fn busy(&self) -> bool {
        self.receiver.is_some()
    }
}

impl RidgeCastApp {
    /// Forgets assumptions waiting to be adopted, e.g. when the open is abandoned.
    pub(crate) fn cancel_bundle_adoption(&mut self) {
        self.project_bundle.adoption = None;
    }
    /// Runs the file pickers, extraction, and validation on a worker. A
    /// canceled picker replies `Ok(None)`. Unsaved changes are checked when the
    /// user chooses to open the extracted project.
    pub(crate) fn request_bundle_import(&mut self, ctx: &eframe::egui::Context) {
        if self.project_bundle.busy() {
            return;
        }
        let epoch = self.network_document.epoch;
        let (tx, rx) = mpsc::channel();
        self.project_bundle.receiver = Some(rx);
        self.project_bundle.control = Default::default();
        let control = self.project_bundle.control.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let Some(archive) = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .add_filter("RidgeCast Project Bundle", &["rcbundle"])
                        .pick_file(),
                ) else {
                    return Ok(None);
                };
                let Some(parent) = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .set_title("Choose parent folder for extracted project")
                        .pick_folder(),
                ) else {
                    return Ok(None);
                };
                let name = archive
                    .path()
                    .file_stem()
                    .and_then(|name| name.to_str())
                    .unwrap_or("project");
                let destination = parent.path().join(format!("{name}-project"));
                crate::project_bundle::import_bundle(archive.path(), &destination, &control)
                    .map(Some)
            })();
            let _ = tx.send(BundleReply::Imported {
                epoch,
                result: Box::new(result),
            });
            ctx.request_repaint();
        });
    }
    /// Captures the document and current assumptions, then writes the archive on
    /// a worker after a save dialog. No-op while another bundle job runs.
    pub(crate) fn export_project_bundle(
        &mut self,
        ctx: &eframe::egui::Context,
        include_inventory: bool,
    ) {
        if self.project_bundle.busy() {
            return;
        }
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.flush_coverage_edit();
        let capture = self.capture_document();
        let assumptions = ProjectAssumptions {
            manifest_extensions: self.mesh.config.manifest_extensions.clone(),
            land_cover: self.land_cover_config.clone(),
            propagation: self.radio_settings.propagation_settings.clone(),
            site_finder: self.site_finder_settings(),
            terrain: crate::project_bundle::TerrainAssumptions::from_config(
                &self.terrain_manager.config(),
            ),
        };
        let (tx, rx) = mpsc::channel();
        self.project_bundle.receiver = Some(rx);
        self.project_bundle.control = Default::default();
        let control = self.project_bundle.control.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let state = capture.authored_state();
            let result = match pollster::block_on(
                rfd::AsyncFileDialog::new()
                    .set_file_name("project.rcbundle")
                    .add_filter("RidgeCast Project Bundle", &["rcbundle"])
                    .save_file(),
            ) {
                Some(file) => crate::project_bundle::export_bundle_with_inventory(
                    file.path(),
                    &state,
                    &assumptions,
                    &control,
                    include_inventory,
                )
                .map(|()| Some(file.path().to_path_buf())),
                None => Ok(None),
            };
            let _ = tx.send(BundleReply::Exported(result));
            ctx.request_repaint();
        });
    }
    /// Drains the worker reply. An import is dropped if the document was
    /// replaced (epoch changed) while it ran.
    pub(crate) fn poll_project_bundle(&mut self, ctx: &eframe::egui::Context) {
        let Some(rx) = &self.project_bundle.receiver else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.project_bundle.receiver = None;
                self.project_bundle.status = Some("Project bundle worker stopped.".into());
                return;
            }
        };
        self.project_bundle.receiver = None;
        match reply {
            BundleReply::Imported { epoch, result } if epoch == self.network_document.epoch => {
                match *result {
                    Ok(Some(imported)) => {
                        self.project_bundle.pending = Some(imported);
                        self.project_bundle.adopt = false;
                    }
                    Ok(_) => {}
                    Err(error) => self.error_dialog = Some(error),
                }
            }
            BundleReply::Imported { .. } => {}
            BundleReply::Exported(result) => {
                self.project_bundle.status = match result {
                    Ok(Some(path)) => Some(format!("Project bundle exported: {}", path.display())),
                    Ok(None) => None,
                    Err(error) => Some(error),
                }
            }
        }
    }
    /// Shows the result, progress, and "open imported project" windows as needed.
    pub(crate) fn show_bundle_adoption(&mut self, ctx: &eframe::egui::Context) {
        if self.project_bundle.receiver.is_none() && self.project_bundle.status.is_some() {
            let status = self.project_bundle.status.clone().unwrap_or_default();
            let mut open = true;
            window_layout::fit_to_contents(
                eframe::egui::Window::new("Project Bundle Result")
                    .open(&mut open)
                    .default_width(440.0),
                ctx,
            )
            .show(ctx, |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.label(status);
                    },
                    |ui| {
                        if ui
                            .button("Close")
                            .on_hover_text("Dismiss the completed project bundle result.")
                            .clicked()
                        {
                            self.project_bundle.status = None;
                        }
                    },
                );
            });
            if !open {
                self.project_bundle.status = None;
            }
        }
        if self.project_bundle.receiver.is_some() {
            let mut open = true;
            window_layout::fit_to_contents(
                eframe::egui::Window::new("Project Bundle")
                    .open(&mut open)
                    .default_width(320.0),
                ctx,
            )
            .show(ctx, |ui| {
                window_layout::scrolling_body_with_footer(
                    ui,
                    |ui| {
                        ui.spinner();
                        ui.label("Preparing project bundle…");
                    },
                    |ui| {
                        if ui
                            .button("Cancel")
                            .on_hover_text(
                                "Stop archive reading or writing and clean temporary files.",
                            )
                            .clicked()
                        {
                            self.project_bundle.control.cancel();
                        }
                    },
                );
            });
            if !open {
                self.project_bundle.control.cancel();
            }
        }
        let Some(imported) = &self.project_bundle.pending else {
            return;
        };
        let path = imported.network_path.clone();
        let can_open =
            self.network_close_rx.is_none() && self.network_document.transition.is_none();
        let mut open_project = false;
        let mut cancel = false;
        eframe::egui::Modal::new(eframe::egui::Id::new("bundle-assumptions")).show(ctx, |ui| {
            ui.heading("Open Imported Project");
            ui.label(format!("Extracted to {}", path.parent().unwrap_or_else(|| Path::new(".")).display()));
            ui.checkbox(&mut self.project_bundle.adopt, "Adopt the project's propagation, Site Finder, and terrain assumptions")
                .on_hover_text("Apply the archive's model and data-source inputs to this session. Keep application cache locations, cache budgets, download limits, Work Offline, and display preferences.");
            ui.horizontal(|ui| {
                open_project = ui.add_enabled(can_open, eframe::egui::Button::new("Open project"))
                    .on_hover_text("Open the validated native project, after any required unsaved-change decision.")
                    .on_disabled_hover_text("Finish the active document operation before opening this project.")
                    .clicked();
                cancel = ui.button("Keep current project").on_hover_text("Retain the current document. The validated extracted files remain at the chosen destination.").clicked();
            });
        });
        if cancel {
            self.project_bundle.pending = None;
        }
        if open_project {
            let Some(imported) = self.project_bundle.pending.take() else {
                return;
            };
            if self.project_bundle.adopt {
                self.project_bundle.adoption =
                    Some((imported.network_path.clone(), imported.assumptions));
            }
            self.request_open_network(ctx, Some(imported.network_path));
        }
    }
    /// Applies the adopted assumptions if `path` is the bundle project that was
    /// just opened; any other path is ignored. In-flight coverage, Site Finder
    /// and link runs are canceled first because their inputs change. Cache
    /// locations, budgets, and display preferences are deliberately not adopted.
    pub(crate) fn apply_imported_bundle_assumptions(
        &mut self,
        path: &Path,
        ctx: &eframe::egui::Context,
    ) {
        let Some((expected, assumptions)) = self.project_bundle.adoption.take() else {
            return;
        };
        if expected != path {
            return;
        }
        self.coverage_run
            .cancel_flag
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.site_scan
            .cancel_flag
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Some(cancel) = &self.link_run.cancel {
            cancel.cancel();
        }
        self.mesh.config.manifest_extensions = assumptions.manifest_extensions.clone();
        let terrain = assumptions.adopted_terrain(&self.terrain_manager.config());
        self.mesh
            .config
            .coverage_workspace
            .get_or_insert_with(Default::default)
            .land_cover = assumptions.land_cover.clone();
        self.land_cover_config = assumptions.land_cover;
        self.amateur.land_cover_revision = self.amateur.land_cover_revision.wrapping_add(1);
        (
            self.radio_settings.propagation_settings,
            self.radio_settings.p1812_recovery,
        ) = assumptions.propagation.restored_for_desktop();
        self.radio_settings.p1812_draft = self
            .radio_settings
            .propagation_settings
            .p1812_complete
            .clone();
        crate::engine::propagation::configure(self.radio_settings.propagation_settings.clone());
        self.request_local_source_restore();
        self.terrain_manager.update_config(terrain);
        let site = assumptions.site_finder;
        self.site_settings.radio = site.radio.clone();
        self.site_scan.resolution_m = site.resolution_m;
        self.site_settings.recursion = site.recursion;
        self.site_settings.jealousy = site.jealousy;
        self.site_settings.cluster_radius = site.cluster_radius;
        self.site_settings.use_land_cover = site.use_land_cover;
        self.site_settings.sample_mode = site.sample_mode;
        self.site_settings.objective = site.effective_objective();
        self.site_settings.target_scoring_mode = site.target_scoring_mode;
        self.site_settings.target_direction = site.target_direction;
        self.site_settings.target_min_fade_margin_enabled = site.target_min_fade_margin_enabled;
        self.site_settings.target_min_fade_margin_db = site.target_min_fade_margin_db;
        self.site_settings.water_weight = site.water_weight;
        self.site_settings.coastline_attenuation = site.coastline_attenuation;
        self.site_settings.water_coastline_distance_km = site.water_coastline_distance_km;
        self.site_settings.factor_in_ambient_noise = site.factor_in_ambient_noise;
        self.site_settings.skip_existing_coverage = site.skip_existing_coverage;
        self.site_settings.existing_coverage_threshold = site.existing_coverage_threshold;
        self.save_terrain_config();
        self.save_propagation_settings();
        self.save_site_finder_settings();
        self.save_local_sources();
        ctx.request_repaint();
    }
}
