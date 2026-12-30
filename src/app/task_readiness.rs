//! Immutable task snapshots inspected/prepared on one cancellable worker.
use super::RidgeCastApp;
use crate::app::ui::window_layout;
use crate::engine::download_tracker::DownloadControlState;
use crate::{
    export_job::ExportControl,
    offline_task::{self, Geometry, Point, Report, Requirements},
};
use eframe::egui;
use std::sync::mpsc;

enum ReadinessUpdate {
    Phase(&'static str),
    Finished(Box<Result<Report, String>>),
}

#[derive(Clone, Copy)]
pub(crate) enum OfflineCalculation {
    Links {
        target: Option<crate::graph::models::NodeId>,
        superseded: bool,
    },
    Coverage,
    SiteFinder(crate::engine::site_finder::SiteScanMode),
}

impl OfflineCalculation {
    fn mode(self) -> u8 {
        match self {
            Self::Links { .. } => 0,
            Self::Coverage => 1,
            Self::SiteFinder(_) => 2,
        }
    }
}
/// State of the Offline task readiness window. A report is only trusted while
/// the "stamp" (a serialization of every input it depends on) is unchanged.
pub(crate) struct TaskReadinessState {
    pub(crate) open: bool,
    /// Task kind: 0 selected link/pairs, 1 selected-node coverage, 2 Site Finder
    /// for the locked area or current viewport.
    mode: u8,
    land_cover: bool,
    population: bool,
    noise: bool,
    surfaces: bool,
    basemap: bool,
    min_zoom: u8,
    max_zoom: u8,
    spacing_m: f64,
    max_probes: usize,
    control: ExportControl,
    rx: Option<mpsc::Receiver<ReadinessUpdate>>,
    phase: &'static str,
    /// Stamp when the in-flight worker started.
    stamp: Option<String>,
    report: Option<Report>,
    report_stamp: Option<String>,
    /// Only the task explicitly checked in this document is armed for replay.
    checked: Option<(u64, Requirements)>,
    pending: Option<OfflineCalculation>,
    resuming: bool,
    error: Option<String>,
}
impl Default for TaskReadinessState {
    fn default() -> Self {
        Self {
            open: false,
            mode: 1,
            land_cover: false,
            population: false,
            noise: false,
            surfaces: false,
            basemap: false,
            min_zoom: 8,
            max_zoom: 12,
            spacing_m: 50.,
            max_probes: 10000,
            control: Default::default(),
            rx: None,
            phase: "",
            stamp: None,
            report: None,
            report_stamp: None,
            checked: None,
            pending: None,
            resuming: false,
            error: None,
        }
    }
}
impl TaskReadinessState {
    pub(crate) fn supersede_coverage(&mut self) {
        if matches!(self.pending, Some(OfflineCalculation::Coverage)) {
            self.cancel_pending();
        }
    }

    pub(crate) fn cancel_pending(&mut self) {
        if self.pending.take().is_some() && self.rx.is_some() {
            self.control.cancel();
        }
    }
    fn cache_changed(report: &Report) -> bool {
        report
            .verification
            .as_ref()
            .is_some_and(|e| !e.current(&report.requirements))
    }

    /// Drops the report if its inputs no longer match `current_stamp`.
    fn invalidate_report(&mut self, current_stamp: &str) {
        if self.report.as_ref().is_some_and(|report| {
            Self::cache_changed(report) || self.report_stamp.as_deref() != Some(current_stamp)
        }) {
            self.report = None;
            self.report_stamp = None;
            self.pending = None;
            self.error = Some(
                "Task inputs changed or cached files were replaced. Recheck the current task."
                    .into(),
            );
        }
    }
    /// Accepts a worker result only if it was not canceled and its inputs still
    /// match `current_stamp`; otherwise discards the report and says why.
    fn publish_result(&mut self, current_stamp: &str, result: Result<Report, String>) {
        self.invalidate_report(current_stamp);
        if self.control.canceled() {
            self.stamp = None;
            self.report = None;
            self.report_stamp = None;
            self.error = Some("Task work canceled; the queued report was discarded.".into());
            return;
        }
        if self
            .stamp
            .take()
            .is_some_and(|stamp| stamp != current_stamp)
        {
            self.report = None;
            self.error =
                Some("Task inputs changed while inspection ran. Recheck the current task.".into());
            return;
        }
        match result {
            Ok(report) if Self::cache_changed(&report) => {
                self.report = None;
                self.report_stamp = None;
                self.error =
                    Some("The cache changed during inspection. Check the task again.".into());
            }
            Ok(report) => {
                self.error = None;
                self.report = Some(report);
                self.report_stamp = Some(current_stamp.into());
            }
            Err(error) => self.error = Some(error),
        }
    }
}
impl RidgeCastApp {
    /// A historical check cannot authorize an offline run. Re-open the same
    /// task on the inspection worker, without gating unrelated calculations.
    pub(crate) fn recheck_before_offline_run(
        &mut self,
        ctx: &egui::Context,
        run: OfflineCalculation,
    ) -> bool {
        let state = &self.task_readiness;
        if state.resuming
            || state.mode != run.mode()
            || self.terrain_manager.download_control_state() != DownloadControlState::Offline
        {
            return false;
        }
        let Some((epoch, checked)) = &state.checked else {
            return false;
        };
        if *epoch != self.network_document.epoch
            || self.current_offline_task().as_ref().ok() != Some(checked)
        {
            self.task_readiness.cancel_pending();
            return false;
        }
        self.task_readiness.open = true;
        if self.task_readiness.rx.is_none() {
            self.start_task_readiness(ctx, false);
        }
        if self.task_readiness.stamp.as_deref() == Some(self.task_stamp().as_str()) {
            self.task_readiness.pending = Some(run);
        }
        true
    }

    fn resume_offline_run(&mut self, ctx: &egui::Context) {
        let Some(run) = self.task_readiness.pending.take() else {
            return;
        };
        self.task_readiness.resuming = true;
        match run {
            OfflineCalculation::Links { target, superseded } => {
                self.link_run.links_superseded = superseded;
                self.launch_link_worker(ctx, target, None);
            }
            OfflineCalculation::Coverage => self.trigger_coverage_for_selection(ctx, false),
            OfflineCalculation::SiteFinder(mode) => self.start_site_finder(ctx, mode, None, None),
        }
        self.task_readiness.resuming = false;
    }

    /// Builds the requirements for the chosen task kind from the live selection.
    /// `Err` is a user-facing reason it cannot be built. Link pairs are limited
    /// to 23 nodes (253 pairs) because the task must cover every pair.
    fn current_offline_task(&self) -> Result<Requirements, String> {
        let state = &self.task_readiness;
        let geometry = match state.mode {
            0 => {
                let mut pairs = Vec::new();
                if let Some((a, b)) = self.link_inspection.selected_link
                    && let (Some(a), Some(b)) = (self.mesh.get_node(a), self.mesh.get_node(b))
                {
                    pairs.push([
                        Point {
                            lat: a.lat,
                            lon: a.lon,
                        },
                        Point {
                            lat: b.lat,
                            lon: b.lon,
                        },
                    ]);
                }
                if pairs.is_empty() {
                    let mut nodes: Vec<_> = self
                        .selection
                        .selected_nodes
                        .iter()
                        .filter_map(|&id| self.mesh.get_node(id))
                        .take(24)
                        .collect();
                    if nodes.len() > 23 {
                        return Err("Select at most 23 nodes (253 link pairs), or select one link. The offline task must include every selected pair.".into());
                    }
                    nodes.sort_unstable_by_key(|node| node.id);
                    for i in 0..nodes.len() {
                        for j in i + 1..nodes.len() {
                            pairs.push([
                                Point {
                                    lat: nodes[i].lat,
                                    lon: nodes[i].lon,
                                },
                                Point {
                                    lat: nodes[j].lat,
                                    lon: nodes[j].lon,
                                },
                            ]);
                        }
                    }
                }
                Geometry::Links {
                    pairs,
                    spacing_m: state.spacing_m,
                }
            }
            1 => {
                let eligible = super::coverage_workspace::coverage_radio_is_eligible;
                let unique = self.effective_coverage_merge_mode()
                    == super::CoverageMergeMode::UniqueCoverage
                    && self.selection.selected_nodes.len() == 1;
                let mut sources: Vec<_> = if unique {
                    self.mesh
                        .nodes()
                        .filter(|node| eligible(node))
                        .take(257)
                        .map(|node| {
                            (
                                node.id,
                                Point {
                                    lat: node.lat,
                                    lon: node.lon,
                                },
                                node.coverage_range_m,
                            )
                        })
                        .collect()
                } else {
                    self.selection
                        .selected_nodes
                        .iter()
                        .filter_map(|&id| self.mesh.get_node(id).filter(|node| eligible(node)))
                        .take(257)
                        .map(|node| {
                            (
                                node.id,
                                Point {
                                    lat: node.lat,
                                    lon: node.lon,
                                },
                                node.coverage_range_m,
                            )
                        })
                        .collect()
                };
                if sources.len() <= 256 && self.amateur.selected_location_count() <= 256 {
                    sources.extend(self.selected_ham_coverage_nodes().into_iter().map(|node| {
                        (
                            node.id,
                            Point {
                                lat: node.lat,
                                lon: node.lon,
                            },
                            node.coverage_range_m,
                        )
                    }));
                } else {
                    return Err("Coverage readiness checks at most 256 eligible radios. Narrow the selection or choose a different merge mode.".into());
                }
                if sources.is_empty() || sources.len() > 256 {
                    return Err(
                        "Choose between 1 and 256 eligible radios for coverage readiness.".into(),
                    );
                }
                sources.sort_unstable_by_key(|(id, _, _)| *id);
                let (centers, source_ranges_m) = sources
                    .into_iter()
                    .map(|(_, point, radius)| {
                        (point, radius.unwrap_or(self.coverage_settings.range_m))
                    })
                    .unzip();
                Geometry::Coverage {
                    centers,
                    range_m: self.coverage_settings.range_m,
                    source_ranges_m,
                    resolution_m: self.coverage_settings.hex_resolution_m,
                }
            }
            _ => {
                let (west, south, east, north) = self
                    .site_scan
                    .site_workbench
                    .locked_bounds
                    .or(self.visible_bounds)
                    .ok_or("Choose a Site Finder search area on the map first.")?;
                let is_target_points = self.site_settings.objective
                    == crate::engine::site_assumptions::SiteScoringObjective::TargetPoints;
                let targets = if is_target_points {
                    let targets: Vec<_> = self
                        .resolve_site_targets()
                        .into_iter()
                        .map(|target| Point {
                            lat: target.lat,
                            lon: target.lon,
                        })
                        .collect();
                    if targets.is_empty() {
                        return Err("Choose at least one valid Site Finder target before checking readiness.".into());
                    }
                    targets
                } else {
                    Vec::new()
                };
                Geometry::SiteFinder {
                    bounds: crate::engine::terrain::RasterBounds {
                        west,
                        south,
                        east,
                        north,
                    },
                    range_m: self.coverage_settings.range_m,
                    resolution_m: self.site_scan.resolution_m,
                    refinement: self.site_settings.recursion as u8,
                    targets,
                    target_sampling: is_target_points.then_some(self.site_settings.sample_mode),
                }
            }
        };
        use crate::engine::propagation::PropagationModel;
        let is_site_finder = matches!(geometry, Geometry::SiteFinder { .. });
        let site_water_classification = is_site_finder && self.site_settings.exclude_fully_water;
        let uses_clutter = if is_site_finder {
            self.site_settings
                .sample_mode
                .needs_land_cover(self.site_settings.use_land_cover)
        } else {
            self.radio_settings.propagation_settings.model == PropagationModel::ItuRP1812Complete
                || (self.radio_settings.propagation_settings.model
                    == PropagationModel::ItmLongleyRice
                    && self.land_cover_config.enabled)
        };
        Ok(Requirements {
            geometry,
            land_cover: state.land_cover || uses_clutter || site_water_classification,
            population: state.population
                || (is_site_finder
                    && self.site_settings.objective
                        == crate::engine::site_assumptions::SiteScoringObjective::Population),
            ambient_noise: state.noise
                || (is_site_finder && self.site_settings.factor_in_ambient_noise),
            measured_surfaces: state.surfaces && !is_site_finder,
            site_water_classification,
            basemap_source: self.map_manager.base_map,
            basemap_zooms: state.basemap.then_some([state.min_zoom, state.max_zoom]),
            max_probes: state.max_probes,
        })
    }
    /// Serialized fingerprint of everything a readiness report depends on.
    fn task_stamp(&self) -> String {
        use crate::engine::disk_cache::{CacheCategory, clear_revision};
        serde_json::to_string(&(
            self.network_document.epoch,
            self.network_document.authored_revision(),
            &self.active_cache_root,
            [
                clear_revision(CacheCategory::Terrain),
                clear_revision(CacheCategory::LandCover),
                clear_revision(CacheCategory::Population),
                clear_revision(CacheCategory::MapTiles),
                clear_revision(CacheCategory::LidarSurfaces),
            ],
            self.current_offline_task().ok(),
            (self.task_readiness.mode == 2).then_some((
                self.site_settings.objective,
                self.site_settings.target_direction,
                self.site_settings.sample_mode,
                self.site_settings.use_land_cover,
            )),
            self.terrain_manager.config(),
            self.terrain_manager.configuration_revision(),
            self.land_cover_manager.worldcover_configuration_revision(),
            self.population_manager.source_identity(),
            self.population_manager.sources(),
            &self.land_cover_config,
            &self.radio_settings.propagation_settings,
        ))
        .unwrap_or_default()
    }
    /// Starts a disk-only check, or with `prepare` a bounded download followed
    /// by a recheck, on a worker. No-op while one is running.
    fn start_task_readiness(&mut self, ctx: &egui::Context, prepare: bool) {
        if self.task_readiness.rx.is_some() {
            return;
        }
        if prepare && self.terrain_manager.download_control_state() != DownloadControlState::Running
        {
            return;
        }
        let request = match self.current_offline_task() {
            Ok(r) => r,
            Err(e) => {
                self.task_readiness.error = Some(e);
                return;
            }
        };
        self.task_readiness.checked = Some((self.network_document.epoch, request.clone()));
        self.task_readiness.pending = None;
        self.task_readiness.control = ExportControl::default();
        let control = self.task_readiness.control.clone();
        self.task_readiness.stamp = Some(self.task_stamp());
        self.task_readiness.error = None;
        self.task_readiness.report = None;
        self.task_readiness.report_stamp = None;
        self.task_readiness.phase = if prepare {
            "Planning the source checks…"
        } else {
            "Checking source data on disk…"
        };
        let terrain = self.terrain_manager.clone();
        let cover = self.land_cover_manager.clone();
        let population = self.population_manager.clone();
        let propagation = self.radio_settings.propagation_settings.clone();
        let (tx, rx) = mpsc::channel();
        self.task_readiness.rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _propagation = crate::engine::propagation::enter_settings_snapshot(propagation);
            let result = if prepare {
                offline_task::prepare_with_progress(
                    &request,
                    &terrain,
                    &cover,
                    &population,
                    &control,
                    |phase| {
                        let _ = tx.send(ReadinessUpdate::Phase(phase));
                        ctx.request_repaint();
                    },
                )
            } else {
                ridgecast_engine::offline_verification::OfflineAreaManifest::new(
                    &request,
                    &terrain,
                    &cover,
                    &population,
                )
                .check_saved(&control)
            };
            let result = result.and_then(|report| {
                if let Some(proof) = &report.verification
                    && proof.current(&report.requirements)
                {
                    proof
                        .persist(&terrain, &control)
                        .map_err(|e| format!("Could not save the offline check. {e}"))?;
                }
                Ok(report)
            });
            let _ = tx.send(ReadinessUpdate::Finished(Box::new(result)));
            ctx.request_repaint();
        });
    }
    /// Collects the worker result on the UI thread.
    pub(crate) fn poll_task_readiness(&mut self, ctx: &egui::Context) {
        let Some(rx) = &self.task_readiness.rx else {
            return;
        };
        let result = loop {
            match rx.try_recv() {
                Ok(ReadinessUpdate::Phase(phase)) => self.task_readiness.phase = phase,
                Ok(ReadinessUpdate::Finished(result)) => break *result,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.task_readiness.rx = None;
                    self.task_readiness.pending = None;
                    self.task_readiness.error = Some("Readiness worker ended; retry.".into());
                    return;
                }
            }
        };
        self.task_readiness.rx = None;
        let stamp = self.task_stamp();
        self.task_readiness.publish_result(&stamp, result);
        match &self.task_readiness.report {
            Some(report) if report.ready => self.resume_offline_run(ctx),
            None => self.task_readiness.pending = None,
            _ => {}
        }
    }
    pub(crate) fn show_task_readiness(&mut self, ctx: &egui::Context) {
        if !self.task_readiness.open {
            return;
        }
        let mut open = true;
        let mut check = false;
        let mut prepare = false;
        let mut proceed = false;
        let busy = self.task_readiness.rx.is_some();
        window_layout::fit_to_contents(egui::Window::new("Offline task readiness").open(&mut open).default_width(520.0), ctx).show(ctx,|ui| window_layout::scrolling_body(ui, |ui|{
        crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Readiness);
        ui.label("Checks sample required source data on disk. Preparation downloads missing data and checks again. Previously saved RF results are inspected separately.");
        crate::app::ui::enabled_group(ui,!busy,"Wait for the current offline check or preparation to finish before changing tasks.",|ui|{
            let tasks = ["Selected link/pairs", "Selected-node coverage", "Current Site Finder task"];
            egui::ComboBox::from_label("Task").selected_text(tasks[self.task_readiness.mode as usize]).show_ui(ui,|ui|{for(i,label)in tasks.into_iter().enumerate(){ui.selectable_value(&mut self.task_readiness.mode,i as u8,label).on_hover_text("Freeze the selected pairs or coverage geometry, or Site Finder's locked area or current view and any selected target paths.");}}).response.on_hover_text("Choose which calculation to prepare for offline use.");
            if self.task_readiness.mode==0{self.unit_system.height_drag(ui,&mut self.task_readiness.spacing_m,1.0..=5000.0," profile spacing").on_hover_text("The required terrain samples along selected link paths.");}
            ui.add(crate::app::ui::drag_value(&mut self.task_readiness.max_probes).range(1..=50000).prefix("Probe cap ")).on_hover_text("Limit how many locations the check samples. If capped, the check cannot confirm readiness. Narrow the area or use coarser sampling.");
            ui.checkbox(&mut self.task_readiness.land_cover,"Also check land-cover categories").on_hover_text("Require valid categories from NLCD, registered crops or automatic fallback sources in addition to the task's automatic requirements.");
            ui.checkbox(&mut self.task_readiness.population,"Population grading").on_hover_text("Inspect constrained population files and sampled NoData coverage.");
            ui.checkbox(&mut self.task_readiness.noise,"Ambient noise inputs").on_hover_text("Requires categorical and population dependencies; missing inputs are reported separately.");
            let supports_surfaces = self.task_readiness.mode != 2;
            let mut selected_surfaces = supports_surfaces && self.task_readiness.surfaces;
            if ui.add_enabled(supports_surfaces, egui::Checkbox::new(&mut selected_surfaces, "Measured obstruction surfaces"))
                .on_hover_text("Check local surveys and prepared public LiDAR. Online link preparation uses the selected corridors.")
                .on_disabled_hover_text("Site Finder uses categorical land-cover heights when clutter is enabled. Measured surfaces apply to links and coverage.")
                .changed()
            {
                self.task_readiness.surfaces = selected_surfaces;
            }
            ui.checkbox(&mut self.task_readiness.basemap,"Check active basemap tiles").on_hover_text("Decode cached tiles for the selected basemap and zooms. Topographic can prepare a small area online. Road and Satellite use existing cached tiles.");
            if self.task_readiness.basemap{ui.label(format!("Selected basemap · {}", self.map_manager.base_map.label()));ui.add(crate::app::ui::drag_value(&mut self.task_readiness.min_zoom).range(0..=23).prefix("Min zoom ")).on_hover_text("Smallest explicitly requested basemap zoom.");ui.add(crate::app::ui::drag_value(&mut self.task_readiness.max_zoom).range(0..=23).prefix("Max zoom ")).on_hover_text("Largest requested zoom; does not claim all other zooms are prepared.");}
            check=ui.button("Check task from disk").on_hover_text("Check which data for this task is already on disk. Nothing is downloaded.").clicked();
            let state = self.terrain_manager.download_control_state();
            prepare=ui.add_enabled(state == DownloadControlState::Running,egui::Button::new("Prepare selected requirements online")).on_hover_text("Download missing data for the selected requirements, then check again.").on_disabled_hover_text(match state {
                DownloadControlState::Offline => "Turn off Work Offline to prepare missing data.",
                DownloadControlState::Paused => "Resume downloads in the Downloads window to prepare missing data.",
                DownloadControlState::Running => "Wait for the current task to finish.",
            }).clicked();
        });
        if busy {
            let canceled = self.task_readiness.control.canceled();
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(if canceled { "Canceling task work…" } else { self.task_readiness.phase });
                if ui.add_enabled(!canceled, egui::Button::new("Cancel task work")).on_disabled_hover_text("Cancellation has been requested. Waiting for the current work to stop.").on_hover_text("Stop this check or preparation. Unrelated downloads continue.").clicked() {
                    self.task_readiness.control.cancel();
                }
            });
        }
        if self.task_readiness.report.is_some() {
            let stamp = self.task_stamp();
            self.task_readiness.invalidate_report(&stamp);
        }
        if let Some(report) = &self.task_readiness.report {
            ui.label(if report.ready {
                "Required data was verified from disk at the checked locations. Recheck before disconnecting."
            } else {
                "Use the verified layers only. Missing inputs can leave results incomplete."
            });
            if self.task_readiness.pending.is_some() {
                proceed = ui.button("Run with available data")
                    .on_hover_text("Continue the offline calculation with the gaps shown below. Results can be incomplete where there are missing inputs.")
                    .clicked();
            }
            for row in &report.rows {
                let name = match row.dataset.as_str() {
                    "terrain" => "Terrain elevation",
                    "modeled_global_obstruction" => "Modeled clutter fallback",
                    "categorical_land_cover" => "Land-cover categories",
                    "population" => "Population",
                    "measured_surfaces" => "Measured LiDAR surfaces",
                    "site_water_classification" => "Site Finder water exclusion",
                    "basemap" => "Basemap",
                    other => other,
                };
                let stale = report.verification.as_ref().is_some_and(|e|
                    e.layers.get(&row.dataset) == Some(&ridgecast_engine::offline_verification::State::Stale));
                let status = match row.status {
                    _ if stale => "Stale",
                    crate::offline_task::Status::Ready => "Verified",
                    crate::offline_task::Status::Missing => "Missing",
                    crate::offline_task::Status::Partial => "Partial",
                    crate::offline_task::Status::Unsupported => "Unavailable",
                    crate::offline_task::Status::Capped => "Check limit reached",
                };
                if row.optional {
                    if row.requested_probes > 0 {
                        ui.label(format!("{name} · {status} · {}/{} tiles ready", row.valid_probes, row.requested_probes));
                    } else {
                        ui.label(format!("{name} · {status}"));
                    }
                    ui.small(&row.note);
                    if let Some(issue) = &row.preparation_issue { ui.small(format!("Preparation issue · {issue}")); }
                    continue;
                }
                let estimate = row.estimated_prepare_bytes
                    .filter(|&n| n > 0 && row.status != crate::offline_task::Status::Ready)
                    .map(|n| format!(" · about {:.0} MiB to prepare", n as f64 / 1_048_576.0))
                    .unwrap_or_default();
                ui.label(format!("{name} · {status} · {}/{} locations ready{estimate}", row.valid_probes, row.requested_probes))
                    .on_hover_text(&row.note);
                if let Some(issue) = &row.preparation_issue { ui.small(issue); }
                if row.status != crate::offline_task::Status::Ready {
                    ui.small(&row.note);
                    if !stale { ui.small(match row.dataset.as_str() {
                        "population" => "Restore the constrained WorldPop country file or prepare it online. For a radio-only check, omit population grading and ambient noise.",
                        "terrain" => "Enable a terrain source for this area. Restore or replace damaged elevation tiles and recheck.",
                        "categorical_land_cover" => "Restore the registered crop or prepare land-cover tiles for these locations.",
                        "measured_surfaces" => "Restore the survey or prepare the selected corridors or coverage areas online.",
                        _ => "Review the source settings and prepare missing files while online.",
                    }); }
                }
            }
        }
        if let Some(error)=&self.task_readiness.error{ui.colored_label(egui::Color32::YELLOW,error);}
    }));
        self.task_readiness.open = open;
        if !open {
            self.task_readiness.cancel_pending();
        } else if proceed {
            self.resume_offline_run(ctx);
        }
        if check {
            self.start_task_readiness(ctx, false);
        }
        if prepare {
            self.start_task_readiness(ctx, true);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn report(max_probes: usize) -> Report {
        Report {
            observations: Default::default(),
            verification: None,
            requirements: Requirements {
                max_probes,
                ..Default::default()
            },
            bounds: crate::engine::terrain::RasterBounds {
                west: 0.,
                south: 0.,
                east: 1.,
                north: 1.,
            },
            requirements_sha256: "fixture".into(),
            rows: Vec::new(),
            ready: true,
            capped: false,
            checked_source_data: true,
            calculation_cache_reuse: false,
        }
    }
    #[test]
    fn newer_coverage_revokes_a_queued_ready_run_without_canceling_links() {
        let (_tx, rx) = mpsc::channel();
        let mut state = TaskReadinessState {
            pending: Some(OfflineCalculation::Links {
                target: None,
                superseded: false,
            }),
            rx: Some(rx),
            stamp: Some("same".into()),
            ..Default::default()
        };
        state.supersede_coverage();
        assert!(state.pending.is_some() && !state.control.canceled());
        state.pending = Some(OfflineCalculation::Coverage);
        state.supersede_coverage();
        state.publish_result("same", Ok(report(12)));
        assert!(state.pending.is_none() && state.report.is_none());
        assert!(state.control.canceled());
    }

    #[test]
    fn task_readiness_discards_late_cache_generation() {
        let mut state = TaskReadinessState {
            stamp: Some("unchanged".into()),
            ..Default::default()
        };
        let mut late = report(17);
        late.verification = Some(ridgecast_engine::offline_verification::Evidence {
            schema: 1,
            requirements_sha256: late.requirements_sha256.clone(),
            source_identity: "fixture".into(),
            cache_generation: [[u64::MAX; 2]; 5],
            expected_files: Vec::new(),
            layers: Default::default(),
        });
        state.publish_result("unchanged", Ok(late));
        assert!(state.report.is_none());
        assert!(state.error.unwrap().contains("cache changed"));
    }
    #[test]
    fn cancel_after_successful_worker_reply_discards_report() {
        let mut state = TaskReadinessState {
            stamp: Some("same inputs".into()),
            report: Some(report(17)),
            report_stamp: Some("same inputs".into()),
            ..Default::default()
        };
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(report(41))).unwrap();
        state.control.cancel();
        state.publish_result("same inputs", receiver.try_recv().unwrap());
        assert!(state.report.is_none());
        assert!(state.error.as_ref().unwrap().contains("canceled"));
        state.control = ExportControl::default();
        state.stamp = Some("same inputs".into());
        state.publish_result("same inputs", Ok(report(41)));
        assert_eq!(state.report.as_ref().unwrap().requirements.max_probes, 41);
    }
    #[test]
    fn completed_report_is_invalidated_when_inputs_change_between_frames() {
        let mut state = TaskReadinessState {
            stamp: Some("original sources".into()),
            ..Default::default()
        };
        state.publish_result("original sources", Ok(report(41)));
        assert!(state.report.as_ref().unwrap().ready);
        assert!(state.rx.is_none());
        state.invalidate_report("original sources");
        assert!(state.report.is_some());
        state.invalidate_report("edited network or sources");
        assert!(state.report.is_none());
        assert!(state.report_stamp.is_none());
        assert!(state.error.as_ref().unwrap().contains("changed"));
    }
}
