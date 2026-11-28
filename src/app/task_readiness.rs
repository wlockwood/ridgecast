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
    Finished(Result<Report, String>),
}
/// State of the Offline task readiness window. A report is only trusted while
/// the "stamp" (a serialization of every input it depends on) is unchanged.
pub(crate) struct TaskReadinessState {
    pub(crate) open: bool,
    /// Task kind: 0 selected link/pairs, 1 selected-node coverage, 2 Site Finder
    /// over the current viewport.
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
            error: None,
        }
    }
}
impl TaskReadinessState {
    /// Drops the report if its inputs no longer match `current_stamp`.
    fn invalidate_report(&mut self, current_stamp: &str) {
        if self.report.is_some() && self.report_stamp.as_deref() != Some(current_stamp) {
            self.report = None;
            self.report_stamp = None;
            self.error = Some("Task inputs changed. Recheck the current task.".into());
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
    /// Builds the requirements for the chosen task kind from the live selection.
    /// `Err` is a user-facing reason it cannot be built. Link pairs are limited
    /// to 23 nodes (253 pairs) because the task must cover every pair.
    fn current_offline_task(&self) -> Result<Requirements, String> {
        let state = &self.task_readiness;
        let geometry = match state.mode {
            0 => {
                let mut pairs = Vec::new();
                if let Some((a, b)) = self.selected_link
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
                    && self.selected_nodes.len() == 1;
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
                    self.selected_nodes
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
                    .map(|(_, point, radius)| (point, radius.unwrap_or(self.coverage_range_m)))
                    .unzip();
                Geometry::Coverage {
                    centers,
                    range_m: self.coverage_range_m,
                    source_ranges_m,
                    resolution_m: self.coverage_hex_resolution_m,
                }
            }
            _ => {
                let (west, south, east, north) = self
                    .visible_bounds
                    .ok_or("The map has no visible bounds yet.")?;
                Geometry::SiteFinder {
                    bounds: crate::engine::terrain::RasterBounds {
                        west,
                        south,
                        east,
                        north,
                    },
                    range_m: self.coverage_range_m,
                    resolution_m: self.site_finder_resolution_m,
                    refinement: self.site_finder_recursion as u8,
                }
            }
        };
        use crate::engine::propagation::PropagationModel;
        let is_site_finder = matches!(geometry, Geometry::SiteFinder { .. });
        let site_water_classification = is_site_finder && self.site_finder_exclude_fully_water;
        let uses_clutter = self.propagation_settings.model == PropagationModel::ItuRP1812Complete
            || (self.propagation_settings.model == PropagationModel::ItmLongleyRice
                && if is_site_finder {
                    self.site_finder_use_land_cover
                } else {
                    self.land_cover_config.enabled
                });
        Ok(Requirements {
            geometry,
            land_cover: state.land_cover || uses_clutter || site_water_classification,
            population: state.population
                || (is_site_finder && self.site_finder_grade_by_population),
            ambient_noise: state.noise
                || (is_site_finder && self.site_finder_factor_in_ambient_noise),
            measured_surfaces: state.surfaces,
            site_water_classification,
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
                clear_revision(CacheCategory::LidarSurfaces),
            ],
            self.current_offline_task().ok(),
            self.terrain_manager.config(),
            self.population_manager.sources(),
            &self.land_cover_config,
            &self.propagation_settings,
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
        let propagation = self.propagation_settings.clone();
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
                offline_task::check(&request, &terrain, &cover, &population, &control)
            };
            let _ = tx.send(ReadinessUpdate::Finished(result));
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
                Ok(ReadinessUpdate::Finished(result)) => break result,
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.task_readiness.rx = None;
                    self.task_readiness.error = Some("Readiness worker ended; retry.".into());
                    return;
                }
            }
        };
        self.task_readiness.rx = None;
        let stamp = self.task_stamp();
        self.task_readiness.publish_result(&stamp, result);
    }
    pub(crate) fn show_task_readiness(&mut self, ctx: &egui::Context) {
        if !self.task_readiness.open {
            return;
        }
        let mut open = true;
        let mut check = false;
        let mut prepare = false;
        let busy = self.task_readiness.rx.is_some();
        window_layout::fit_to_contents(egui::Window::new("Offline task readiness").open(&mut open).default_width(520.0), ctx).show(ctx,|ui| window_layout::scrolling_body(ui, |ui|{
        crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Readiness);
        ui.label("Checks sample required source data on disk. Preparation downloads missing data and checks again. Previously saved RF results are inspected separately.");
        ui.add_enabled_ui(!busy,|ui|{
            egui::ComboBox::from_label("Task").selected_text(["Selected link/pairs","Selected-node coverage","Site Finder in current viewport"][self.task_readiness.mode as usize]).show_ui(ui,|ui|{for(i,label)in ["Selected link/pairs","Selected-node coverage","Site Finder in current viewport"].iter().enumerate(){ui.selectable_value(&mut self.task_readiness.mode,i as u8,*label).on_hover_text("Freeze selected pairs or scan/coverage geometry together with range and sampling inputs.");}}).response.on_hover_text("Choose which actual calculation to prepare for offline use.");
            if self.task_readiness.mode==0{self.unit_system.height_drag(ui,&mut self.task_readiness.spacing_m,1.0..=5000.0," profile spacing").on_hover_text("The required terrain samples along selected link paths.");}
            ui.add(crate::app::ui::drag_value(&mut self.task_readiness.max_probes).range(1..=50000).prefix("Probe cap ")).on_hover_text("Limit how many locations the check samples. If capped, the check cannot confirm readiness. Narrow the area or use coarser sampling.");
            ui.checkbox(&mut self.task_readiness.land_cover,"Also check categorical clutter").on_hover_text("Require valid NLCD or registered WorldCover classes in addition to the task's automatic requirements.");
            ui.checkbox(&mut self.task_readiness.population,"Population grading").on_hover_text("Inspect constrained population files and sampled NoData coverage.");
            ui.checkbox(&mut self.task_readiness.noise,"Ambient noise inputs").on_hover_text("Requires categorical and population dependencies; missing inputs are reported separately.");
            ui.checkbox(&mut self.task_readiness.surfaces,"Measured obstruction surfaces").on_hover_text("Check local surveys and prepared public LiDAR, without promising global coverage. Online link preparation uses the selected corridors.");
            ui.checkbox(&mut self.task_readiness.basemap,"Report optional basemap zoom range").on_hover_text("Include the requested map-background zoom levels in the report. Offline availability for those tiles cannot be verified here.");
            if self.task_readiness.basemap{ui.add(crate::app::ui::drag_value(&mut self.task_readiness.min_zoom).range(0..=19).prefix("Min zoom ")).on_hover_text("Smallest explicitly requested basemap zoom.");ui.add(crate::app::ui::drag_value(&mut self.task_readiness.max_zoom).range(0..=19).prefix("Max zoom ")).on_hover_text("Largest requested zoom; does not claim all other zooms are prepared.");}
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
                if ui.add_enabled(!canceled, egui::Button::new("Cancel task work")).on_hover_text("Stop this check or preparation. Unrelated downloads continue.").clicked() {
                    self.task_readiness.control.cancel();
                }
            });
        }
        if self.task_readiness.report.is_some() {
            let stamp = self.task_stamp();
            self.task_readiness.invalidate_report(&stamp);
        }
        if let Some(report)=&self.task_readiness.report{ui.label(if report.ready{"Required data was available at the checked samples."}else{"Required data was missing, partial, unsupported, or capped at the checked samples."});for row in &report.rows{
            if row.optional {
                ui.small(format!("{} · {}", row.dataset, row.note));
            } else {
                ui.label(format!("{}: {:?}; {}/{} valid probes; estimated download {}",row.dataset,row.status,row.valid_probes,row.requested_probes,row.estimated_prepare_bytes.map(|n|format!("{:.0} MiB",n as f64/1048576.)).unwrap_or_else(||"unknown".into()))).on_hover_text(&row.note);
            }
        }}
        if let Some(error)=&self.task_readiness.error{ui.colored_label(egui::Color32::YELLOW,error);}
    }));
        self.task_readiness.open = open;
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
