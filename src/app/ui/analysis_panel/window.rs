use super::AnalysisKindUi;
use crate::analysis::routing::RouteObjective;
use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Opens the Best 5 Routes dialog. That command only supports the fewest-hops and
    /// highest-reliability objectives, so any other stored objective is reset to fewest hops.
    pub(crate) fn open_best_paths_dialog(&mut self) {
        if !matches!(
            self.analysis.objective,
            RouteObjective::FewestHops | RouteObjective::HighestReliability
        ) {
            self.analysis.objective = RouteObjective::FewestHops;
        }
        self.analysis.show_best_paths_dialog = true;
    }

    pub(crate) fn show_best_paths_dialog(&mut self, ui: &mut egui::Ui) {
        if !self.analysis.show_best_paths_dialog {
            return;
        }

        let ctx = ui.ctx().clone();
        let mut open = true;
        let mut run = false;
        let blocker = self.analysis_blocker(AnalysisKindUi::BestPaths);
        window_layout::fit_to_contents(
            egui::Window::new("Find Best 5 Routes")
                .default_width(440.0)
                .open(&mut open)
                .collapsible(false)
                .resizable(false),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body_with_footer(
                ui,
                |ui| {
                    ui.label("Find up to five distinct routes between the two selected nodes.");
                    self.analysis_route_direction_ui(ui);
                    ui.add_space(6.0);
                    ui.label("Optimize for:");
                    ui.radio_value(
                        &mut self.analysis.objective,
                        RouteObjective::FewestHops,
                        "Fewer links",
                    )
                    .on_hover_text(
                        "Rank routes by hop count, with stable node-order tie breaking.",
                    );
                    ui.radio_value(
                    &mut self.analysis.objective,
                    RouteObjective::HighestReliability,
                    "Most reliable",
                )
                .on_hover_text(
                    "Rank routes by the product of their predicted per-link success probabilities.",
                );
                },
                |ui| {
                    ui.add_space(8.0);
                    let response = ui
                        .add_enabled(blocker.is_none(), egui::Button::new("Find Paths"))
                        .on_hover_text(
                            "Run route analysis on a background worker and show up to five routes.",
                        );
                    if response.clicked() {
                        run = true;
                    }
                    if let Some(reason) = blocker.as_ref() {
                        response.on_disabled_hover_text(reason);
                        ui.weak(reason);
                    }
                },
            )
        });

        if run {
            self.analysis.show_best_paths_dialog = false;
            self.start_analysis(&ctx, AnalysisKindUi::BestPaths);
        } else if !open {
            self.analysis.show_best_paths_dialog = false;
        }
    }

    pub(super) fn close_analysis_window(&mut self) {
        self.analysis.show_window = false;
        self.analysis.route_plan.cancel_pick();
        self.analysis.builds.selected = None;
    }

    pub(in crate::app) fn close_experimental_analysis(&mut self) {
        if self
            .analysis
            .running
            .is_some_and(AnalysisKindUi::is_experimental)
        {
            self.cancel_analysis();
        }
        if self
            .analysis
            .outcome_kind
            .is_some_and(AnalysisKindUi::is_experimental)
        {
            self.analysis.outcome = None;
            self.analysis.outcome_kind = None;
        }
        self.analysis.outage.reset();
        self.analysis.route_plan.cancel_pick();
        self.analysis.route_plan.selected = false;
        self.analysis.builds.open = false;
        self.analysis.builds.selected = None;
        self.analysis.field.open = false;
    }

    /// Draws the Analysis Results window: parameters, run status, then the last result. The
    /// result is rendered from data captured when the run finished and flagged stale if the
    /// network, propagation or land-cover settings have changed since.
    pub(crate) fn show_analysis_window(&mut self, ui: &mut egui::Ui) {
        self.show_field_evidence(ui);
        if !self.analysis.show_window {
            return;
        }
        let live = self.ready_service_data();
        let mut open = true;
        let mut rerun: Option<AnalysisKindUi> = None;
        let mut cancel_requested = false;
        let ctx = ui.ctx().clone();

        window_layout::fit_to_contents(
            egui::Window::new("Analysis Results")
                .open(&mut open)
                .default_width(560.0)
                .resizable(true),
            &ctx,
        )
        .show(&ctx, |ui| {
            window_layout::scrolling_body(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Analysis);
                    ui.menu_button("Run an analysis", |ui| self.show_analysis_calculations(ui, false))
                        .response
                        .on_hover_text("Choose a network health, routing, service, or planning calculation. Each command's help shows what you need to run it.");
                });
                self.analysis_parameters_ui(ui);
                if self.analysis.builds.open {
                    self.build_controls_ui(ui);
                    self.sensitivity_ui(ui);
                    self.alternative_controls(ui);
                }
                ui.separator();

                if let Some(kind) = self.analysis.running {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(format!("Running {}…", kind.title()));
                        if ui
                            .button("Cancel")
                            .on_hover_text("Cancel the currently running network analysis job")
                            .clicked()
                        {
                            cancel_requested = true;
                        }
                    });
                    if let Some((phase, completed, total)) = self.analysis.progress {
                        let fraction = total
                            .filter(|&t| t > 0)
                            .map(|t| completed as f32 / t as f32)
                            .unwrap_or(0.0);
                        ui.add(
                            egui::ProgressBar::new(fraction)
                                .text(match total {
                                    Some(t) => format!("{phase}: {completed} / {t}"),
                                    None => phase.to_string(),
                                })
                                .animate(total.is_none()),
                        );
                    }
                    ctx.request_repaint();
                    ui.separator();
                }

                if let Some(error) = self.analysis.error.clone() {
                    ui.colored_label(egui::Color32::from_rgb(220, 90, 60), error);
                    ui.separator();
                }

                let Some(kind) = self.analysis.outcome_kind else {
                    if self.analysis.running.is_none() {
                        ui.label("Choose a calculation from Run an analysis to prepare a table.");
                    }
                    return;
                };

                ui.horizontal(|ui| {
                    ui.heading(kind.title());
                    let Some(live) = live else {
                        ui.weak(super::readiness::CHECKING_CROPS);
                        ctx.request_repaint_after(std::time::Duration::from_millis(50));
                        return;
                    };
                    if self.study_changed(kind, self.analysis.outcome_fingerprint,
                        self.analysis.outcome_area.as_deref(), self.analysis.outcome_coverage_version, live)
                        || matches!(self.analysis.outcome.as_ref(),Some(super::AnalysisOutcome::Builds(report)) if self.build_placement_stale(report))
                        || self.analysis.outcome_propagation.as_ref() != Some(&self.radio_settings.propagation_settings)
                        || self.analysis.outcome_land_cover.as_ref() != Some(&self.land_cover_config)
                    {
                        ui.colored_label(
                            egui::Color32::from_rgb(220, 160, 60),
                            "⚠ stale — analysis inputs changed since this ran",
                        );
                    }
                });
                // The assumptions are part of the result. A connectivity answer
                // means nothing without the link policy that produced it.
                ui.label(
                    egui::RichText::new(format!(
                        "{}  ·  {} ms",
                        self.analysis.outcome_policy, self.analysis.outcome_duration_ms
                    ))
                    .weak(),
                );
                if let Some(pair) = &self.analysis.outcome_route_endpoints {
                    ui.label(pair.label());
                }
                if kind.needs_pair() {
                    ui.collapsing("Direction for next run", |ui| {
                        self.analysis_route_direction_ui(ui);
                    })
                    .header_response
                    .on_hover_text("Review or reverse the selected endpoints before running the route analysis again.");
                }

                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(live.is_some(), egui::Button::new("Re-run"))
                        .on_disabled_hover_text(super::readiness::CHECKING_CROPS)
                        .on_hover_text(
                            "Re-run the current analysis using updated network state and settings",
                        )
                        .clicked()
                    {
                        rerun = Some(kind);
                    }
                    if ui
                        .add_enabled(self.analysis.clipboard_rx.is_none(), egui::Button::new("Copy as CSV")).on_disabled_hover_text("Wait for the current clipboard operation to finish.")
                        .on_hover_text(
                            "Copy the results table as CSV so you can paste it into a spreadsheet.",
                        )
                        .clicked()
                    {
                        self.copy_analysis_text(self.analysis.outcome_csv.clone(), ui.ctx());
                    }
                    if ui
                        .button("Clear")
                        .on_hover_text("Clear current analysis results from the window")
                        .clicked()
                    {
                        self.analysis.outcome = None;
                        self.analysis.outcome_kind = None;
                        self.analysis.outcome_route_endpoints = None;
                        self.analysis.warnings.clear();
                    }
                    if ui.add_enabled(self.analysis.clipboard_rx.is_none(), egui::Button::new("Copy report JSON")).on_disabled_hover_text("Wait for the current clipboard operation to finish.").on_hover_text("Copy the full report and the settings used for this run as JSON text. Paste it into a file or another tool that reads JSON.").clicked() {
                        self.copy_analysis_text(self.analysis.outcome_json.clone(), ui.ctx());
                    }
                    if self.analysis.clipboard_rx.is_some() { ui.spinner(); }
                });

                if !self.analysis.warnings.is_empty() {
                    ui.add_space(4.0);
                    egui::CollapsingHeader::new(format!(
                        "⚠ {} assumption(s) and warning(s)",
                        self.analysis.warnings.len()
                    ))
                    .default_open(true)
                    .show(ui, |ui| {
                        for warning in &self.analysis.warnings {
                            ui.label(format!("• {warning}"));
                        }
                    })
                    .header_response
                    .on_hover_text("View analysis warnings, missing data assumptions, and estimation caveats.");
                }

                ui.separator();
                egui::ScrollArea::horizontal()
                    .auto_shrink([false, true])
                    .show(ui, |ui| self.analysis_result_ui(ui));
            });
        });

        if cancel_requested {
            self.cancel_analysis();
        }
        if let Some(kind) = rerun {
            self.start_analysis(&ctx, kind);
        }
        if !open {
            self.close_analysis_window();
        }
    }
}
