//! A view of the application-owned service; closing this window never cancels it.
use crate::engine::{gpu::GpuEngine, propagation::PropagationSettings};
use crate::performance::{Backend, BenchmarkMode, BenchmarkRequest, PerformanceService};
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
///
/// Mode and backend/workload choices live in egui temp data (not app state) so they survive
/// closing the window but are not persisted across runs.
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
    let mode_id = egui::Id::new("application-benchmark-mode");
    let mut mode =
        context.data_mut(|data| data.get_temp::<BenchmarkMode>(mode_id).unwrap_or_default());
    let backend_id = egui::Id::new("application-benchmark-backends");
    let (mut cpu_selected, mut gpu_selected) = context.data_mut(|data| {
        data.get_temp::<(bool, bool)>(backend_id)
            .unwrap_or((true, true))
    });
    let workload_id = egui::Id::new("application-benchmark-workloads");
    let (mut propagation_selected, mut lidar_selected) = context.data_mut(|data| {
        data.get_temp::<(bool, bool)>(workload_id)
            .unwrap_or((true, true))
    });
    let lidar_rows = service.lidar_rows();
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
            ui.label("Measure propagation and LiDAR preparation on this computer.");
            ui.small("Uses local synthetic terrain and compressed LiDAR. No downloads. Selected workload families share the measurement budget; admitted work and setup can extend it.");
            if !can_start && !service.is_running() {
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
            ui.horizontal(|ui| {
                ui.add_enabled(
                    !service.is_running(),
                    egui::Checkbox::new(&mut propagation_selected, "Propagation"),
                )
                .on_hover_text("Measure CPU Coverage and supported CPU/GPU Site Finder work using normal engine jobs. Keep these rates separate from LiDAR preparation.")
                .on_disabled_hover_text("Wait for the current benchmark to finish before changing its workloads.");
                ui.add_enabled(
                    !service.is_running(),
                    egui::Checkbox::new(&mut lidar_selected, "LiDAR preparation"),
                )
                .on_hover_text("Measure compressed point-cloud decoding, CPU/GPU surface compilation, support, writes and validation on the active cache volume. Requires CPU as the comparison baseline.")
                .on_disabled_hover_text("Wait for the current benchmark to finish before changing its workloads.");
            });
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!service.is_running(), |ui| {
                    ui.selectable_value(&mut mode, BenchmarkMode::Quick, "Quick · ~30s")
                        .on_hover_text("About 30 seconds of measurements split across applicable workloads, plus fixture setup and separate warmup. A running batch can finish after the budget.")
                        .on_disabled_hover_text("Wait for the benchmark to finish before changing its budget.");
                    ui.selectable_value(&mut mode, BenchmarkMode::Extended, "Extended · ~2min")
                        .on_hover_text("About two minutes of measurements for a steadier warm-terrain rate, plus fixture setup and warmup. Workloads and backends run sequentially.")
                        .on_disabled_hover_text("Wait for the benchmark to finish before changing its budget.");
                });
            });
            ui.horizontal(|ui| {
                ui.add_enabled(
                    !service.is_running(),
                    egui::Checkbox::new(&mut cpu_selected, "CPU"),
                )
                .on_hover_text("Measure selected CPU workloads. LiDAR needs this production CPU baseline before comparing GPU execution.")
                .on_disabled_hover_text("Wait for the current benchmark to finish before changing its backends.");
                ui.add_enabled(
                    !service.is_running()
                        && gpu.is_some()
                        && (lidar_selected || propagation.supports_gpu()),
                    egui::Checkbox::new(&mut gpu_selected, "GPU"),
                )
                .on_hover_text("Compare actual GPU surface compilation and supported Site Finder work. LiDAR eligibility is independent of the propagation model; normal full Coverage remains CPU.")
                .on_disabled_hover_text("Requires an initialized adapter and a selected compatible workload; wait for an active benchmark to finish.");
            });
            ui.horizontal(|ui| {
                // LiDAR comparisons need the CPU run as baseline; propagation needs CPU, or a GPU
                // that exists and supports the current model.
                let available = (!lidar_selected || cpu_selected)
                    && (lidar_selected && cpu_selected
                        || propagation_selected
                            && (cpu_selected
                                || gpu_selected && gpu.is_some() && propagation.supports_gpu()));
                if ui
                    .add_enabled(
                        can_start && !service.is_running() && available,
                        egui::Button::new("Start benchmark"),
                    )
                    .on_hover_text("Measure the selected production workloads, splitting the Quick or Extended budget between them. Save complete results for this machine, build, worker allowance and cache volume.")
                    .on_disabled_hover_text("Select a workload and available backend, keep CPU selected for LiDAR, and finish active calculations or benchmarking.")
                    .clicked()
                {
                    let _ = service.start(BenchmarkRequest {
                        mode,
                        propagation: propagation.clone(),
                        gpu: gpu.clone(),
                        measure_cpu: cpu_selected,
                        measure_gpu: gpu_selected,
                        measure_propagation: propagation_selected,
                        measure_lidar: lidar_selected,
                    });
                }
                if service.is_running()
                    && ui
                        .button("Cancel benchmark")
                        .on_hover_text("Cancel the benchmark after the current batch; cooperative Coverage cancellation can stop sooner. Keep all previous successful calibration. Closing a window does not cancel.")
                        .clicked()
                {
                    service.cancel();
                }
            });
            if gpu.is_none() {
                ui.small("GPU is unavailable or still initializing. CPU calibration remains available.");
            } else if !propagation.supports_gpu() {
                ui.small("Propagation GPU work is unsupported for these settings. Selected LiDAR GPU comparisons remain available.");
            }
            if propagation_selected
                && propagation.model == crate::engine::propagation::PropagationModel::ItuRP1812Complete
            {
                ui.small("Full P.1812 calibration covers normal Coverage; its Site Finder compatibility evaluator is unsupported.");
            }
            if can_start || service.is_running() {
                ui.label(&service.status().message);
            }
            if lidar_selected && !cpu_selected {
                ui.small("Select CPU to provide the LiDAR comparison baseline.");
            }
            if service.is_running() {
                ui.add(egui::ProgressBar::new(service.status().progress).show_percentage());
            }
            ui.separator();
            ui.small("Propagation calibration estimates warm bare-earth work with captured model settings inside the observed range/grid envelope, using pooled throughput from three probes. Outside that envelope and for other grading, the measured rate is a rough baseline. Measured surfaces, cold caches and downloads use fallback estimates. Synthetic rates estimate computation time; they do not validate RF predictions.");
            let samples = &service.snapshot().measurements;
            if samples.is_empty() && service.snapshot().lidar_measurements.is_empty() {
                ui.label("No successful calibration for this machine and build yet.");
            } else {
                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for sample in samples.iter().rev() {
                            if let Some(rate) = sample.units_per_second() {
                                let backend = match sample.key.backend {
                                    Backend::Cpu => "CPU",
                                    Backend::Gpu => "GPU",
                                };
                                ui.label(format!(
                                    "{} · {backend} · {:?}: {:.2} {}",
                                    sample.key.family.label(),
                                    sample.key.propagation.model,
                                    rate,
                                    sample.key.family.unit_label()
                                ))
                                .on_hover_text(format!(
                                    "Three validated probes; {} complete batches measured for {:.2}s; warmup excluded. Batch rate range {:.2}–{:.2} {} reflects observed variation across probes, not a confidence interval. Hardware/build scope: {} / {}. GPU identity: {}",
                                    sample.batches,
                                    sample.elapsed_seconds,
                                    sample.min_batch_rate,
                                    sample.max_batch_rate,
                                    sample.key.family.unit_label(),
                                    sample.key.machine.cpu,
                                    sample.key.machine.build,
                                    sample.key.backend_identity
                                ));
                                ui.small(format!("Measured envelope: {}", sample.envelope.label()));
                            }
                        }
                        if !service.snapshot().lidar_measurements.is_empty()
                            && lidar_rows.is_empty()
                        {
                            ui.small("Preparing LiDAR result details in the background...");
                        }
                        for (row_index, row) in lidar_rows.iter().enumerate() {
                            ui.separator();
                            ui.label(&row.title);
                            ui.label(&row.summary).on_hover_text("Measured complete-pipeline wall times. GPU time includes mandatory CPU work, transfers and storage validation.");
                            ui.small(&row.reason);
                            lidar_details(ui, row_index, &row.details)
                                .header_response
                                .on_hover_text("Inspect adapter and volume scope, cache state, buffered write semantics, unavailable reasons and per-trial stages. Stage durations may overlap; they are not added to wall time.");
                        }
                    });
            }
        })
        });
    if close {
        *open = false;
    }
    context.data_mut(|data| data.insert_temp(mode_id, mode));
    context.data_mut(|data| data.insert_temp(backend_id, (cpu_selected, gpu_selected)));
    context.data_mut(|data| data.insert_temp(workload_id, (propagation_selected, lidar_selected)));
    navigation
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
    fn benchmark_idle_window_does_not_offer_cancel_without_a_job() {
        let context = egui::Context::default();
        let mut service = PerformanceService::for_ui_tests();
        for _ in 0..3 {
            benchmark_frame(&context, &mut service, true);
        }
        let text = benchmark_frame(&context, &mut service, true).join("\n");
        assert!(text.contains("Start benchmark"));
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
