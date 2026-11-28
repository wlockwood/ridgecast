//! Builds and exports reports from the same coverage snapshot shown on the map.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};

use eframe::egui;

use super::{tool_guides, window_layout};
use crate::analysis::jobs::CancellationToken;
use crate::app::RidgeCastApp;
use crate::app::coverage_report::{CoverageReport, CoverageReportSource, Ranking, ReportHeadings};
use crate::app::units::UnitSystem;
use crate::coverage_run::CoverageRun;
use crate::engine::population::PopulationManager;
use crate::jobs::HexCell;

#[derive(Default)]
pub(crate) struct CoverageReports {
    pub(crate) open: bool,
    pending_source: Option<CoverageReportSource>,
    source: Option<Arc<CoverageReportSource>>,
    ranking: Ranking,
    headings: ReportHeadings,
    report: Option<(u64, Arc<CoverageReport>)>,
    build: Option<ReportBuild>,
    save: Option<mpsc::Receiver<Result<Option<PathBuf>, String>>>,
    status: Option<String>,
}

struct ReportBuild {
    version: u64,
    cancel: CancellationToken,
    result: mpsc::Receiver<Option<CoverageReport>>,
}

impl Drop for ReportBuild {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl CoverageReports {
    pub(crate) fn coverage_started(
        &mut self,
        run: &CoverageRun,
        all_sites: bool,
        custom_radio: bool,
    ) {
        self.pending_source =
            (!run.is_preview).then(|| CoverageReportSource::from_run(run, all_sites, custom_radio));
    }

    pub(crate) fn accepted_source(&self) -> Option<&CoverageReportSource> {
        self.source.as_deref()
    }

    pub(crate) fn coverage_finished(
        &mut self,
        update: &crate::jobs::CoverageUpdate,
        resolution_m: Option<f64>,
    ) {
        if let Some(mut source) = self
            .pending_source
            .take()
            .filter(|source| source.version == update.version)
        {
            if let Some(resolution_m) = resolution_m {
                source.grid_resolution_m = resolution_m;
            }
            source.outcome = update.outcome.unwrap_or_default();
            source.duration_ms = update.duration_ms;
            self.source = Some(Arc::new(source));
        }
    }

    fn generate(
        &mut self,
        ctx: &egui::Context,
        source: Arc<CoverageReportSource>,
        cells: Arc<Vec<HexCell>>,
        population: Arc<PopulationManager>,
    ) {
        let (tx, result) = mpsc::channel();
        let cancel = CancellationToken::default();
        self.build = Some(ReportBuild {
            version: source.version,
            cancel: cancel.clone(),
            result,
        });
        self.status = None;
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            let tiles = population.loaded_tiles();
            let report = CoverageReport::build(
                &source,
                &cells,
                |lat, lon| {
                    tiles
                        .iter()
                        .find_map(|tile| tile.population_density_at_point(lat, lon))
                },
                &cancel,
            );
            let _ = tx.send(report);
            wake.notify();
        });
    }

    fn save_html(&mut self, ctx: &egui::Context, units: UnitSystem, active_version: u64) {
        let Some((version, report)) = &self.report else {
            return;
        };
        let retained = *version != active_version;
        let report = report.clone();
        let headings = self.headings.clone();
        let ranking = self.ranking;
        let (tx, result) = mpsc::channel();
        self.save = Some(result);
        self.status = None;
        let wake = crate::app::repaint_wake(ctx);
        std::thread::spawn(move || {
            let picked = pollster::block_on(
                rfd::AsyncFileDialog::new()
                    .add_filter("HTML report", &["html"])
                    .set_file_name("ridgecast-coverage-report.html")
                    .save_file(),
            );
            let result = picked
                .map(|file| {
                    let path = file.path();
                    let html = report.html(&headings, ranking, units, retained);
                    write_html(path, &html)
                        .map(|()| path.to_path_buf())
                        .map_err(|error| format!("Could not save {}: {error}", path.display()))
                })
                .transpose();
            let _ = tx.send(result);
            wake.notify();
        });
    }

    fn poll(&mut self) {
        if let Some(build) = &self.build {
            match build.result.try_recv() {
                Ok(Some(report)) => {
                    self.report = Some((build.version, Arc::new(report)));
                    self.build = None;
                }
                Ok(None) => {
                    self.status = Some("Report generation canceled.".into());
                    self.build = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.status = Some("Report generation stopped unexpectedly.".into());
                    self.build = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(save) = &self.save {
            let status = match save.try_recv() {
                Ok(Ok(Some(path))) => Some(format!("Saved {}", path.display())),
                Ok(Ok(None)) => None,
                Ok(Err(error)) => Some(error),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Some("Report export stopped unexpectedly.".into())
                }
                Err(mpsc::TryRecvError::Empty) => return,
            };
            self.status = status;
            self.save = None;
        }
    }

    fn show_headings(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new("Customize headings")
            .show(ui, |ui| {
                egui::Grid::new("report-headings")
                    .num_columns(2)
                    .show(ui, |ui| {
                        ui.label("Report title");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.headings.title)
                                .hint_text(ReportHeadings::default().title(self.ranking))
                                .char_limit(120)
                                .desired_width(310.0),
                        )
                        .on_hover_text("Set the title shown in the preview and saved report.");
                        ui.end_row();
                        for (heading, default) in self
                            .headings
                            .columns
                            .iter_mut()
                            .zip(ReportHeadings::DEFAULT_COLUMNS)
                        {
                            ui.label(default);
                            ui.add(
                                egui::TextEdit::singleline(heading)
                                    .hint_text(default)
                                    .char_limit(60)
                                    .desired_width(310.0),
                            )
                            .on_hover_text("Rename this column in the preview and saved report.");
                            ui.end_row();
                        }
                    });
                if ui
                    .button("Reset headings")
                    .on_hover_text("Restore the standard title and column headings.")
                    .clicked()
                {
                    self.headings = ReportHeadings::default();
                }
            })
            .header_response
            .on_hover_text("Edit the report title and the four column headings.");
    }

    fn show_preview(&self, ui: &mut egui::Ui, report: &CoverageReport, units: UnitSystem) {
        ui.separator();
        ui.heading(self.headings.title(self.ranking));
        ui.small(&report.coverage_description);
        ui.small(CoverageReport::METHODOLOGY);
        for notice in report.notices() {
            ui.small(notice);
        }
        let row_height = ui.spacing().interact_size.y;
        egui::ScrollArea::vertical()
            .id_salt("report-table")
            .max_height(280.0)
            .show_rows(
                ui,
                row_height,
                report.rows(self.ranking).len() + 1,
                |ui, range| {
                    if range.contains(&0) {
                        table_row(ui, self.headings.columns(), true);
                    }
                    let rows = range.start.saturating_sub(1)..range.end.saturating_sub(1);
                    for (index, row) in report
                        .rows(self.ranking)
                        .enumerate()
                        .skip(rows.start)
                        .take(rows.len())
                    {
                        let cells = row.display(index, self.ranking, units);
                        table_row(ui, cells.each_ref().map(String::as_str), false);
                    }
                },
            );
    }
}

fn table_row(ui: &mut egui::Ui, cells: [&str; 4], header: bool) {
    ui.horizontal(|ui| {
        let width = (ui.available_width() - 3.0 * ui.spacing().item_spacing.x).max(0.0);
        let height = ui.spacing().interact_size.y;
        for (text, fraction) in cells.into_iter().zip([0.12, 0.29, 0.34, 0.25]) {
            let label = egui::RichText::new(text);
            let label = if header { label.strong() } else { label };
            ui.add_sized(
                [width * fraction, height],
                egui::Label::new(label).truncate(),
            )
            .on_hover_text(text);
        }
    });
}

fn write_html(path: &Path, html: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(html.as_bytes())?;
    file.persist(path).map_err(|error| error.error)?;
    Ok(())
}

impl RidgeCastApp {
    pub(crate) fn show_coverage_reports(&mut self, ctx: &egui::Context) {
        let state = &mut self.coverage_reports;
        state.poll();
        if !state.open {
            return;
        }
        let version = self.active_coverage_version;
        let source = state.source.clone().filter(|source| {
            source.version == version
                && self.coverage_cache_complete
                && !self.is_calculating_coverage
        });
        let unavailable = if self.is_calculating_coverage {
            Some("Wait for the coverage calculation to finish.")
        } else {
            match &source {
                Some(source) if !source.supports_report() => Some(
                    "For multiple evaluated radios, calculate Two-way coverage or use Best serving site, Coverage redundancy, or Unique contribution of one site when your selection supports it.",
                ),
                Some(_) => None,
                None => Some("Calculate coverage for the radios you want to rank."),
            }
        };
        let mut open = state.open;
        window_layout::fit_to_contents(
            egui::Window::new("Reports")
                .default_width(570.0)
                .open(&mut open),
            ctx,
        )
        .show(ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Rank by");
                    for ranking in [Ranking::Population, Ranking::Area] {
                        ui.selectable_value(&mut state.ranking, ranking, ranking.label())
                            .on_hover_text(format!(
                                "Rank radios by {}.",
                                ranking.label().to_lowercase()
                            ));
                    }
                    tool_guides::button(ui, tool_guides::ToolGuide::Reports);
                });
                state.show_headings(ui);

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            unavailable.is_none() && state.build.is_none() && state.save.is_none(),
                            egui::Button::new("Generate report"),
                        )
                        .on_hover_text(
                            "Calculate totals for each radio in the completed Coverage run.",
                        )
                        .on_disabled_hover_text(
                            unavailable.unwrap_or("A report operation is running."),
                        )
                        .clicked()
                        && let Some(source) = &source
                    {
                        state.generate(
                            ctx,
                            source.clone(),
                            self.coverage_cache.clone(),
                            self.population_manager.clone(),
                        );
                    }
                    if state.build.is_some() {
                        ui.spinner();
                        if ui
                            .button("Cancel")
                            .on_hover_text(
                                "Stop generating this report. The unfinished report is discarded.",
                            )
                            .clicked()
                        {
                            state.build = None;
                            state.status = Some("Report generation canceled.".into());
                        }
                    }
                    if ui
                        .add_enabled(
                            state.report.is_some() && state.save.is_none() && state.build.is_none(),
                            egui::Button::new("Save HTML…"),
                        )
                        .on_hover_text("Save the report as a standalone, printable HTML file.")
                        .on_disabled_hover_text(
                            "Generate a report and wait for any report operation to finish.",
                        )
                        .clicked()
                    {
                        state.save_html(ctx, self.unit_system, version);
                    }
                });
                if let Some(reason) = unavailable {
                    ui.small(reason);
                } else if state.report.is_none()
                    && let Some(source) = &source
                {
                    ui.small(source.description());
                }
                if state.save.is_some() {
                    ui.small("Saving report…");
                }
                if let Some(status) = &state.status {
                    ui.label(status);
                }
                if let Some((report_version, report)) = &state.report {
                    if *report_version != version {
                        ui.small("Showing a report from an earlier coverage calculation.");
                    }
                    state.show_preview(ui, report, self.unit_system);
                }
            });
        });
        state.open = open;
    }
}
