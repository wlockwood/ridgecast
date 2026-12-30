//! A view of the application-owned service; closing this window never cancels it.
use crate::engine::{gpu::GpuEngine, propagation::PropagationSettings};
use crate::performance::{Backend, BenchmarkRequest, PerformanceService, WorkFamily};
use std::sync::Arc;

/// Which long-running jobs are active. Any of them blocks starting a benchmark because competing
/// work would distort the measured rates.
#[derive(Clone, Copy, Default)]
pub(crate) struct ActiveCalculations {
    pub links: bool,
    pub amateur_links: bool,
    pub coverage: bool,
    pub site_finder: bool,
}

impl ActiveCalculations {
    fn is_busy(self) -> bool {
        self.links || self.amateur_links || self.coverage || self.site_finder
    }
}

/// Windows the benchmark window asks the caller to open; it cannot open them itself.
#[derive(Default)]
pub(crate) struct Navigation {
    pub calculation_progress: bool,
    pub site_finder: bool,
}

/// Draws the benchmark window on the UI thread. Starting only enqueues work on `service`, which
/// runs the measurements on its own workers; cancelling or closing never blocks.
pub(crate) fn show(
    context: &egui::Context,
    open: &mut bool,
    service: &mut PerformanceService,
    propagation: &PropagationSettings,
    gpu: Option<Arc<GpuEngine>>,
    calculations: ActiveCalculations,
) -> Navigation {
    let mut navigation = Navigation::default();
    if !*open {
        return navigation;
    }
    let can_start = !calculations.is_busy();
    let running = service.is_running();
    let mut close = false;
    super::window_layout::fit_to_contents(
        egui::Window::new("Performance & Calibration")
            .open(open)
            .default_width(550.0)
            .collapsible(false),
        context,
    )
    .show(context, |ui| {
        super::window_layout::scrolling_body(ui, |ui| {
            crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Performance);
            if ui
                .button("Close")
                .on_hover_text("Close this window. The application-wide benchmark continues; reopen it from Settings, Tools, Coverage or Site Finder to see progress.")
                .clicked()
            {
                close = true;
            }
            ui.label("Runs in about a minute and improves calculation time estimates.");
            if !can_start && !running {
                ui.group(|ui| {
                    ui.strong("Calculations are running");
                    ui.label("Benchmarking becomes available when this work finishes. Running it at the same time would distort the measurements.");
                    if calculations.links {
                        ui.label("Network links are being calculated.");
                    }
                    if calculations.amateur_links {
                        ui.label("Amateur candidate links are being calculated.");
                    }
                    if calculations.coverage {
                        ui.label("Coverage is being calculated.");
                    }
                    if calculations.site_finder {
                        ui.label("Site Finder is scanning.");
                    }
                    ui.horizontal_wrapped(|ui| {
                        if (calculations.links || calculations.amateur_links || calculations.coverage)
                            && ui
                                .button("Show calculation progress")
                                .on_hover_text("Open the progress window for the running network link and Coverage calculations. The benchmark remains open.")
                                .clicked()
                        {
                            navigation.calculation_progress = true;
                        }
                        if calculations.site_finder
                            && ui
                                .button("Show Site Finder")
                                .on_hover_text("Open Site Finder to see the active scan or stop it. The benchmark remains open.")
                                .clicked()
                        {
                            navigation.site_finder = true;
                        }
                    });
                });
            }
            if running {
                if ui.button("Cancel benchmark")
                    .on_hover_text("Stop the test and keep your previous results. Finishing the current batch can take a moment.")
                    .clicked()
                {
                    service.cancel();
                }
            } else if ui.add_enabled(can_start, egui::Button::new("Start benchmark"))
                .on_hover_text("Measure Coverage, Site Finder and LiDAR using local sample data. The test automatically tries an available GPU for supported work.")
                .on_disabled_hover_text("Wait for the active calculations to finish.")
                .clicked()
            {
                let _ = service.start(BenchmarkRequest {
                    propagation: propagation.clone(),
                    gpu: gpu.clone(),
                });
            }
            if can_start || service.is_running() {
                ui.label(&service.status().message);
            }
            if service.is_running() {
                ui.add(egui::ProgressBar::new(service.status().progress).show_percentage());
                return;
            }
            show_results(ui, service, propagation);
        })
    });
    if close {
        *open = false;
    }
    navigation
}

fn show_results(
    ui: &mut egui::Ui,
    service: &PerformanceService,
    propagation: &PropagationSettings,
) {
    let samples = &service.snapshot().measurements;
    if samples.is_empty() && service.snapshot().lidar_measurements.is_empty() {
        return;
    }
    let representative_time = |family| {
        samples
            .iter()
            .rev()
            .find(|sample| {
                sample.key.family == family
                    && sample.key.backend == Backend::Cpu
                    && sample
                        .key
                        .propagation
                        .matches_bare_earth_calibration(propagation)
            })
            .and_then(|sample| sample.representative_seconds())
    };
    let site_description =
        if propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete {
            "Site Finder timing is unavailable for Complete P.1812."
        } else {
            "Average CPU time to evaluate one candidate location at a 5 km radius."
        };
    ui.separator();
    ui.strong("Benchmark scores");
    ui.small("Lower times are faster.");
    egui::Grid::new("benchmark-scores").show(ui, |ui| {
        for (label, seconds, description) in [
            (
                "Coverage map (5 km, 100 m grid)",
                representative_time(WorkFamily::CoverageVertexGrid),
                "Average compute time for one site on a 100 m Vertex Grid with a 5 km radius.",
            ),
            (
                "Site Finder candidate (5 km)",
                representative_time(WorkFamily::SiteCandidates),
                site_description,
            ),
            (
                "LiDAR tile (1024 × 1024)",
                service.lidar_score(),
                "Median CPU time to prepare one sparse LiDAR tile, including writing and reopening it on the volume used for the test.",
            ),
        ] {
            ui.label(label).on_hover_text(description);
            ui.label(seconds.map_or_else(|| "Unavailable".into(), format_time))
                .on_hover_text(description);
            ui.end_row();
        }
    });
    for note in service.benchmark_notes() {
        ui.small(note);
    }
    ui.collapsing("Details", |ui| {
        show_measurement_details(ui, service);
    })
    .header_response
    .on_hover_text("View measured rates, hardware and workload scopes, and optional GPU timings.");
}

fn format_time(seconds: f64) -> String {
    if seconds < 1.0 {
        format!("{:.1} ms", seconds * 1000.0)
    } else {
        format!("{seconds:.2} s")
    }
}

fn show_measurement_details(ui: &mut egui::Ui, service: &PerformanceService) {
    let lidar_rows = service.lidar_rows();
    ui.small("Results use local sample data and warm measurements. Data downloads and cold caches can change calculation times.");
    for sample in service.snapshot().measurements.iter().rev() {
        if let Some(rate) = sample.units_per_second() {
            let backend = match sample.key.backend {
                Backend::Cpu => "CPU",
                Backend::Gpu => "GPU",
            };
            ui.label(format!(
                "{} · {backend} · {}: {:.2} {}",
                sample.key.family.label(),
                sample.key.propagation.model.label(),
                rate,
                sample.key.family.unit_label()
            ))
            .on_hover_text(format!(
                "{} complete batches in {:.2} s. Observed batch rates {:.2}–{:.2} {}. Hardware and build: {} / {}. Backend: {}.",
                sample.batches,
                sample.elapsed_seconds,
                sample.min_batch_rate,
                sample.max_batch_rate,
                sample.key.family.unit_label(),
                sample.key.machine.cpu,
                sample.key.machine.build,
                sample.key.backend_identity,
            ));
            ui.small(format!("Measured envelope · {}", sample.envelope.label()));
        }
    }
    if !service.snapshot().lidar_measurements.is_empty() && lidar_rows.is_empty() {
        ui.small("Preparing LiDAR details…");
    }
    for (row_index, row) in lidar_rows.iter().enumerate() {
        ui.separator();
        ui.label(&row.title);
        ui.label(&row.summary)
            .on_hover_text("GPU time includes CPU work, transfers, and storage validation.");
        ui.small(&row.reason);
        lidar_details(ui, row_index, &row.details)
            .header_response
            .on_hover_text("Inspect the adapter, cache volume, unavailable measurements, and individual stages.");
    }
}

/// Collapsing details for one LiDAR result row. The `row_index` id scope keeps each row's
/// open state independent.
fn lidar_details(
    ui: &mut egui::Ui,
    row_index: usize,
    details: &str,
) -> egui::collapsing_header::CollapsingResponse<()> {
    ui.push_id(("lidar-result", row_index), |ui| {
        ui.collapsing("Stages and storage details", |ui| {
            ui.small(details);
        })
    })
    .inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    fn window_frame(
        context: &egui::Context,
        service: &mut PerformanceService,
        calculations: ActiveCalculations,
        events: Vec<egui::Event>,
    ) -> (egui::FullOutput, Navigation) {
        let mut navigation = Navigation::default();
        let output = context.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 650.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                navigation = show(
                    ui.ctx(),
                    &mut true,
                    service,
                    &PropagationSettings::default(),
                    None,
                    calculations,
                );
            },
        );
        (output, navigation)
    }

    #[test]
    fn benchmark_blocked_navigation_works_without_starting_a_benchmark() {
        let context = egui::Context::default();
        let mut service = PerformanceService::for_ui_tests();
        let calculations = ActiveCalculations {
            coverage: true,
            site_finder: true,
            ..Default::default()
        };
        for _ in 0..3 {
            window_frame(&context, &mut service, calculations, vec![]);
        }
        let (output, _) = window_frame(&context, &mut service, calculations, vec![]);
        for (label, progress, sites) in [
            ("Show calculation progress", true, false),
            ("Show Site Finder", false, true),
            ("Start benchmark", false, false),
        ] {
            let pos = output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        Some(text.pos + text.galley.rect.center().to_vec2())
                    }
                    _ => None,
                })
                .expect("required benchmark control not painted");
            let events = vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ];
            let (_, navigation) = window_frame(&context, &mut service, calculations, events);
            assert_eq!(navigation.calculation_progress, progress, "{label}");
            assert_eq!(navigation.site_finder, sites, "{label}");
            assert!(
                !service.is_running(),
                "blocked Start launched measurement work"
            );
        }
        let (idle, _) = window_frame(
            &context,
            &mut service,
            ActiveCalculations::default(),
            vec![],
        );
        assert!(!idle.shapes.iter().any(|shape| matches!(&shape.shape, egui::Shape::Text(text) if text.galley.text() == "Calculations are running")));
    }

    fn benchmark_frame(
        context: &egui::Context,
        service: &mut PerformanceService,
        can_start: bool,
    ) -> Vec<String> {
        let output = context.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 650.0),
                )),
                ..Default::default()
            },
            |ui| {
                show(
                    ui.ctx(),
                    &mut true,
                    service,
                    &PropagationSettings::default(),
                    None,
                    ActiveCalculations {
                        links: !can_start,
                        ..Default::default()
                    },
                );
            },
        );
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn benchmark_busy_window_explains_blocker_and_offers_progress() {
        let context = egui::Context::default();
        let mut service = PerformanceService::for_ui_tests();
        for _ in 0..3 {
            benchmark_frame(&context, &mut service, false);
        }
        let text = benchmark_frame(&context, &mut service, false).join("\n");
        assert!(
            text.contains("Network links"),
            "missing concrete blocker: {text}"
        );
        assert!(
            text.contains("Show calculation progress"),
            "no route to running work: {text}"
        );
        assert!(
            !text.contains("Cancel benchmark"),
            "idle benchmark offers a disabled cancel action"
        );
        assert!(!service.is_running());
        assert!(
            !text.contains("Ready. Saved calibration loaded."),
            "idle service status contradicts the calculation blocker"
        );
    }

    #[test]
    fn benchmark_idle_window_offers_one_standard_run() {
        let context = egui::Context::default();
        let mut service = PerformanceService::for_ui_tests();
        for _ in 0..3 {
            benchmark_frame(&context, &mut service, true);
        }
        let text = benchmark_frame(&context, &mut service, true).join("\n");
        assert!(text.contains("Start benchmark"));
        assert!(text.contains("about a minute"), "missing run time: {text}");
        for option in ["Quick", "Extended", "LiDAR preparation", "CPU\n", "GPU\n"] {
            assert!(
                !text.contains(option),
                "unexpected benchmark option: {text}"
            );
        }
        assert!(
            !text.contains("Cancel benchmark"),
            "idle benchmark offers a disabled cancel action"
        );
    }
    fn frame(context: &egui::Context, events: Vec<egui::Event>) -> [(egui::Rect, bool); 2] {
        let mut results = [(egui::Rect::NOTHING, false); 2];
        let _ = context.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(600.0, 400.0),
                )),
                events,
                ..Default::default()
            },
            |ui| {
                for (index, result) in results.iter_mut().enumerate() {
                    let response = lidar_details(ui, index, "Measured stages");
                    *result = (
                        response.header_response.rect,
                        response.body_returned.is_some(),
                    );
                }
            },
        );
        results
    }
    #[test]
    fn opening_one_lidar_result_keeps_the_other_closed() {
        let context = egui::Context::default();
        let initial = frame(&context, vec![]);
        assert!(!initial[0].1 && !initial[1].1);
        let pos = initial[0].0.center();
        let _ = frame(
            &context,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let opened = frame(&context, vec![]);
        assert!(opened[0].1, "clicked details did not open");
        assert!(
            !opened[1].1,
            "opening the first result opened the second result"
        );
    }
}
