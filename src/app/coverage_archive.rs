//! Read-only portable RF results. No imported cell enters the map cache.
use super::{RidgeCastApp, file_commands::FileCommand};
use crate::{
    analysis::jobs::CancellationToken,
    export_job::ExportControl,
    graph::{models::NodeId, routing::NodeListIdentity},
    headless::{
        CoverageArtifact, CoverageRequest, CoverageTransmitter, Engine, Session, SessionId,
        coverage_archive::{self, ArchiveSources, AttachmentStatus},
        link::LinkEvaluationSettings,
    },
    jobs::CoverageMergeMode,
};
use eframe::egui;
use std::{
    path::PathBuf,
    sync::{Arc, Weak, mpsc},
};

#[derive(Default)]
pub(super) struct ArchiveState {
    job: Option<ArchiveJob>,
    view: Option<ArchiveView>,
    message: Option<String>,
}

/// Keep a previous inspection alive if opening another archive fails.
struct ArchiveView {
    key: Arc<ArchiveInputs>,
    artifact: Option<Arc<CoverageArtifact>>,
    status: AttachmentStatus,
    cell: usize,
    path: usize,
}

impl Drop for ArchiveView {
    fn drop(&mut self) {
        let cells = self.artifact.take();
        rayon::spawn(move || drop(cells));
    }
}

struct ArchiveJob {
    key: Arc<ArchiveInputs>,
    control: ExportControl,
    cancel: CancellationToken,
    result: mpsc::Receiver<Result<Option<ArchiveView>, String>>,
}

impl Drop for ArchiveJob {
    fn drop(&mut self) {
        self.control.cancel();
        self.cancel.cancel();
    }
}

struct ArchiveInputs {
    epoch: u64,
    run: u64,
    graph: NodeListIdentity,
    systems: Weak<std::collections::HashMap<String, crate::graph::models::SystemProfile>>,
    terrain: Weak<crate::engine::terrain::TerrainManager>,
    land: Weak<crate::engine::landcover::LandCoverManager>,
    frequency: f64,
    noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    data: ArchiveSources,
    models: LinkEvaluationSettings,
    request: CoverageRequest,
    thresholds: [f64; 2],
    all: bool,
    selected: std::collections::HashSet<NodeId>,
    order: Vec<NodeId>,
}

impl ArchiveInputs {
    fn capture(app: &RidgeCastApp) -> Self {
        Self {
            epoch: app.network_document.epoch,
            run: app.coverage_run.active_coverage_version,
            graph: app.mesh.node_list_identity(),
            systems: Arc::downgrade(&app.mesh.systems),
            terrain: Arc::downgrade(&app.terrain_manager),
            land: Arc::downgrade(&app.land_cover_manager),
            frequency: app.mesh.frequency_mhz,
            noise: app.mesh.config.ambient_noise.clone(),
            data: ArchiveSources::capture(&app.terrain_manager, &app.land_cover_manager),
            models: LinkEvaluationSettings {
                propagation: app.radio_settings.propagation_settings.clone(),
                land_cover: app.land_cover_config.clone(),
            },
            request: app.archive_request(),
            thresholds: [
                app.global_snr_threshold,
                app.mesh.config.best_unit_threshold,
            ],
            all: app.coverage_settings.all_sites,
            selected: app.selection.selected_nodes.clone(),
            order: app.selection.selected_node_recency.clone(),
        }
    }

    fn matches(&self, app: &RidgeCastApp) -> bool {
        let settings = &app.coverage_settings;
        self.epoch == app.network_document.epoch
            && self.run == app.coverage_run.active_coverage_version
            && self.graph == app.mesh.node_list_identity()
            && self.systems.as_ptr() == Arc::as_ptr(&app.mesh.systems)
            && self.terrain.as_ptr() == Arc::as_ptr(&app.terrain_manager)
            && self.land.as_ptr() == Arc::as_ptr(&app.land_cover_manager)
            && self.frequency == app.mesh.frequency_mhz
            && self.noise == app.mesh.config.ambient_noise
            && self
                .data
                .matches(&app.terrain_manager, &app.land_cover_manager)
            && self.models.propagation == app.radio_settings.propagation_settings
            && self.models.land_cover == app.land_cover_config
            && self.request.mode == settings.mode
            && self.request.algorithm == settings.algorithm
            && self.request.resolution_m == settings.hex_resolution_m
            && self.request.range_m == settings.range_m
            && self.request.angular_resolution_deg == settings.angular_resolution_deg
            && self.request.receiver == settings.test_node.resolve(None)
            && self.thresholds
                == [
                    app.global_snr_threshold,
                    app.mesh.config.best_unit_threshold,
                ]
            && self.all == settings.all_sites
            && (self.all
                || (self.selected == app.selection.selected_nodes
                    && self.order == app.selection.selected_node_recency
                    && self.request.merge_mode == app.effective_coverage_merge_mode()))
    }

    fn resolve(&self, session: &Session) -> CoverageRequest {
        let mut request = self.request.clone();
        let all = self.all || request.merge_mode == CoverageMergeMode::UniqueCoverage;
        let mut ids: Vec<_> = session
            .mesh
            .nodes()
            .filter(|n| {
                super::coverage_workspace::coverage_radio_is_eligible(n)
                    && (all || self.selected.contains(&n.id))
            })
            .map(|n| n.id)
            .collect();
        if !self.all {
            let order: std::collections::HashMap<_, _> = self
                .order
                .iter()
                .enumerate()
                .map(|(i, id)| (*id, i))
                .collect();
            ids.sort_unstable_by_key(|id| (std::cmp::Reverse(order.get(id)), *id));
        }
        request.transmitters = ids.into_iter().map(CoverageTransmitter::Node).collect();
        request
    }
}

impl RidgeCastApp {
    pub(super) fn start_coverage_archive(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        save: bool,
    ) {
        if !path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("rccov"))
        {
            self.menu_files.archive.message = Some("Choose a .rccov file.".into());
            return;
        }
        let accepted = self.completed_service_coverage().map(|run| {
            (
                run.run_metadata(),
                run.facts.cutoff_db,
                self.coverage_display.cache.clone(),
            )
        });
        if save && accepted.is_none() {
            let message = if self.current_full_coverage().is_some()
                && !self.coverage_run.adaptive.published_ranges.is_empty()
            {
                "Turn off Adaptive Coverage Range and recalculate two-way coverage to save an archive tied to the project's configured radii."
            } else {
                "Calculate full two-way coverage before saving."
            };
            self.menu_files.archive.message = Some(message.into());
            return;
        }
        let key = Arc::new(ArchiveInputs::capture(self));
        let capture = key.clone();
        let session = Session {
            id: SessionId::from_client_string("desktop"),
            mesh: self.mesh.clone(),
            origin: None,
            dirty: false,
            migrated_on_load: false,
            solve_generation: 0,
        };
        let terrain = self.terrain_manager.clone();
        let land = self.land_cover_manager.clone();
        let population = self.population_manager.clone();
        let completion = self.menu_files.begin_operation(ctx);
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let control = ExportControl::default();
        let file = control.clone();
        let (tx, result) = mpsc::channel();
        self.menu_files.archive.message = None;
        self.menu_files.archive.job = Some(ArchiveJob {
            key,
            control,
            cancel,
            result,
        });
        std::thread::spawn(move || {
            let _completion = completion;
            let work = || -> Result<Option<ArchiveView>, String> {
                let root = terrain
                    .cache_dir()
                    .parent()
                    .unwrap_or(terrain.cache_dir())
                    .to_owned();
                let engine = Engine::from_shared_managers(
                    &root,
                    terrain,
                    land,
                    population,
                    capture.models.propagation.clone(),
                    capture.models.land_cover.clone(),
                );
                let request = capture.resolve(&session);
                if save {
                    let (metadata, cutoff, cells) = accepted.ok_or("No completed coverage.")?;
                    let actual = if metadata.merge == CoverageMergeMode::MaxFadeMargin {
                        capture.thresholds[0]
                    } else {
                        capture.thresholds[1]
                    };
                    if cutoff != actual {
                        return Err("Coverage cutoff changed. Recalculate before saving.".into());
                    }
                    let artifact = CoverageArtifact::from_completed_run(
                        &session,
                        &engine,
                        &request,
                        metadata.service_source(),
                        &cells,
                        &token,
                    )?;
                    coverage_archive::save(&path, &artifact, false, &file)?;
                    return Ok(None);
                }
                let artifact = coverage_archive::load(&path, &file)
                    .map_err(|e| format!("Archive rejected. {e}"))?;
                let mut status =
                    artifact.inspect_attachment(&session, &engine, Some(&request), &token);
                if let AttachmentStatus::Rejected(reason) = status {
                    return Err(format!("Archive rejected. {reason}"));
                }
                if status.is_current()
                    && let Some((run, cutoff, cells)) = accepted
                {
                    file.check()?;
                    // Synchronize pending crop events on this worker. A cold
                    // event may leave the accepted solve fully applicable.
                    let live =
                        crate::analysis::evidence::live_data(engine.terrain(), engine.land_cover());
                    let current = run.service_source();
                    let receipt = artifact
                        .provenance
                        .as_ref()
                        .and_then(|id| id.outcome?.service);
                    let mut same = current.radius_m == artifact.resolution_m
                        && current.contributors.as_ref() == artifact.node_ids
                        && current.outcome.service.zip(receipt).is_some_and(|(a, b)| {
                            a.live_data == Some(live)
                                && a.input_digest == b.input_digest
                                && a.data_digest == b.data_digest
                        })
                        && artifact
                            .provenance
                            .as_ref()
                            .and_then(|id| id.minimum_margin_db)
                            == Some(cutoff)
                        && cells.len() == artifact.cells.len();
                    for (a, b) in cells.iter().zip(&artifact.cells) {
                        file.check()?;
                        if a.polygon != b.polygon {
                            same = false;
                            break;
                        }
                    }
                    if !same {
                        status = AttachmentStatus::Historical(
                            "The accepted solve has a different grid or inputs.".into(),
                        );
                    }
                }
                file.check()?;
                Ok(Some(ArchiveView {
                    key: capture,
                    artifact: Some(Arc::new(artifact)),
                    status,
                    cell: 1,
                    path: 1,
                }))
            };
            let _ = tx.send(work());
        });
    }

    pub(super) fn poll_coverage_archive(&mut self) {
        if let Some(view) = &self.menu_files.archive.view {
            if view.key.epoch != self.network_document.epoch {
                self.menu_files.archive.view = None;
            } else if view.status.is_current()
                && !view.key.matches(self)
                && let Some(view) = &mut self.menu_files.archive.view
            {
                view.status = AttachmentStatus::Historical(
                    "Inputs changed. Reopen to check against the current network.".into(),
                );
            }
        }
        let Some(job) = &self.menu_files.archive.job else {
            return;
        };
        let current = job.key.matches(self);
        if !current {
            job.control.cancel();
            job.cancel.cancel();
        }
        let result = match job.result.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Archive worker stopped.".into()),
        };
        let canceled = job.control.canceled();
        let state = &mut self.menu_files.archive;
        state.job = None;
        state.message = match result {
            Ok(None) => Some("Coverage archive saved.".into()),
            _ if canceled || !current => Some("Archive operation canceled or superseded.".into()),
            Err(error) => Some(error),
            Ok(Some(view)) => {
                state.view = Some(view);
                None
            }
        };
    }

    pub(super) fn show_coverage_archive(&mut self, ui: &mut egui::Ui) {
        let enabled = !self.menu_files.is_busy();
        let unavailable = if !enabled {
            Some("Wait for the current file operation.")
        } else if self.current_service_coverage().is_some() {
            None
        } else if self.current_full_coverage().is_some()
            && !self.coverage_run.adaptive.published_ranges.is_empty()
        {
            Some(
                "Turn off Adaptive Coverage Range and recalculate two-way coverage to save an archive.",
            )
        } else {
            Some("Finish a full two-way calculation first.")
        };
        if let Some(command) = archive_buttons(ui, enabled, unavailable) {
            self.request_menu_file(ui.ctx(), command);
        }
        let state = &mut self.menu_files.archive;
        if let Some(job) = &state.job
            && ui
                .button("Cancel archive job")
                .on_hover_text("Stop reading or writing. Keep the previous inspection and map.")
                .clicked()
        {
            job.control.cancel();
            job.cancel.cancel();
        }
        if let Some(message) = &state.message {
            ui.small(message);
        }
        if let Some(view) = &mut state.view {
            view.show(ui);
            if ui
                .button("Close archive")
                .on_hover_text("Release this read-only result. The current map stays open.")
                .clicked()
            {
                state.view = None;
            }
        }
    }
}

fn archive_buttons(
    ui: &mut egui::Ui,
    enabled: bool,
    unavailable: Option<&str>,
) -> Option<FileCommand> {
    let mut action = None;
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(enabled, egui::Button::new("Open .rccov…"))
            .on_hover_text("Inspect a portable coverage archive without replacing the current map.")
            .on_disabled_hover_text("Wait for the current file operation.").clicked() {
            action = Some(FileCommand::OpenCoverage);
        }
        let help = "Save completed two-way coverage to a new file. Includes sensitive site names, IDs, locations and radio settings. Choose an unused filename.";
        if ui.add_enabled(unavailable.is_none(), egui::Button::new("Save .rccov…"))
            .on_hover_text(help).on_disabled_hover_text(unavailable.unwrap_or_default()).clicked() {
            action = Some(FileCommand::SaveCoverage);
        }
    });
    action
}

impl ArchiveView {
    fn show(&mut self, ui: &mut egui::Ui) {
        match &self.status {
            AttachmentStatus::Current {
                served,
                unknown,
                minimum_margin_db,
            } => {
                ui.strong("Current archive · Read only");
                ui.small(format!("{served} cells with a two-way path at ≥ {minimum_margin_db} dB · {unknown} unknown"));
            }
            AttachmentStatus::Historical(reason) => {
                ui.strong("Historical archive · Inspection only");
                ui.small(reason);
            }
            AttachmentStatus::Rejected(_) => return,
        }
        let Some(a) = &self.artifact else { return };
        ui.small(format!(
            "{} radios · {} cells · {} m cell radius · {} m range",
            a.node_ids.len(),
            a.cells.len(),
            a.resolution_m,
            a.range_m
        ));
        if let Some(id) = &a.provenance {
            let direction = match id.direction {
                crate::jobs::CoverageMode::TwoWayCoverage => "Two-way",
                crate::jobs::CoverageMode::TxCoverage => "Transmit",
                crate::jobs::CoverageMode::RxCoverage => "Receive",
            };
            let merge = match a.merge_mode {
                CoverageMergeMode::MaxFadeMargin => "Strongest margin",
                CoverageMergeMode::BestUnit => "Best site",
                CoverageMergeMode::Redundancy => "Redundancy",
                CoverageMergeMode::UniqueCoverage => "Unique coverage",
            };
            ui.small(format!(
                "{direction} · {merge} · {} dB cutoff",
                id.minimum_margin_db
                    .map_or_else(|| "unknown".into(), |v| v.to_string())
            ));
            if let Some(o) = id.outcome {
                ui.small(format!("{} unavailable paths", o.unavailable_paths));
                if let Some(r) = o.service
                    && r.radius_m != r.requested_radius_m
                {
                    ui.small(format!(
                        "Requested {} m radius. The solver used {} m to fit the cell limit.",
                        r.requested_radius_m, r.radius_m
                    ));
                }
            }
        }
        if a.cells.is_empty() {
            return;
        }
        ui.add(
            egui::DragValue::new(&mut self.cell)
                .range(1..=a.cells.len())
                .prefix("Cell "),
        )
        .on_hover_text("Drag or type a cell number to inspect the raw prediction.");
        let cell = &a.cells[self.cell - 1];
        let (lat, lon) = cell.center();
        let signal = if cell.unavailable_offline {
            "unknown".into()
        } else {
            format!("{:.1} dB", cell.snr_db)
        };
        ui.small(format!("{lat:.5}, {lon:.5} · Margin {signal}"));
        if let Some(best) = &cell.best_unit
            && !best.directional_margins.is_empty()
        {
            let count = best.directional_margins.len();
            self.path = self.path.clamp(1, count);
            ui.add(egui::DragValue::new(&mut self.path).range(1..=count).prefix("Path ").suffix(format!(" of {count}")))
                .on_hover_text("Select a recorded radio path in this cell. Unknown means the direction was unavailable.");
            let path = &best.directional_margins[self.path - 1];
            let margin =
                |v: Option<f32>| v.map_or_else(|| "unknown".into(), |v| format!("{v:.1} dB"));
            let radio = &best.nodes[path.node_index as usize];
            let name: String = radio.name.chars().take(64).collect();
            ui.small(format!(
                "Radio {} {name} · TX {} · RX {}",
                radio.id,
                margin(path.tx_margin_db),
                margin(path.rx_margin_db)
            ));
        }
    }
}

#[cfg(test)]
pub(super) fn exercise_exchange(
    app: &mut RidgeCastApp,
    ctx: &egui::Context,
    root: &std::path::Path,
) {
    let path = root.join("desktop.rccov");
    let cells = app.coverage_display.cache.clone();
    let wait = |app: &mut RidgeCastApp| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while app.menu_files.archive.job.is_some() || app.menu_files.is_busy() {
            assert!(std::time::Instant::now() < deadline);
            app.poll_menu_files(ctx);
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    };
    std::fs::write(&path, b"already claimed").unwrap();
    app.start_coverage_archive(ctx, path.clone(), true);
    wait(app);
    assert_eq!(std::fs::read(&path).unwrap(), b"already claimed");
    let path = root.join("new.rccov");
    app.start_coverage_archive(ctx, path.clone(), true);
    wait(app);
    assert!(path.exists(), "{:?}", app.menu_files.archive.message);
    // A valid donor with the same cells in a different order must still
    // be compared with the accepted map when a cold crop event is pending.
    let reordered = root.join("reordered.rccov");
    Arc::make_mut(&mut app.coverage_display.cache).swap(0, 1);
    app.start_coverage_archive(ctx, reordered.clone(), true);
    wait(app);
    app.coverage_display.cache = cells.clone();
    assert!(reordered.exists(), "{:?}", app.menu_files.archive.message);
    let cold = app
        .land_cover_manager
        .cache_dir()
        .join("worldcover_n35_e139.tif");
    crate::engine::disk_cache::note_file_removed(&cold);
    app.start_coverage_archive(ctx, reordered, false);
    wait(app);
    let view = app.menu_files.archive.view.as_ref().unwrap();
    assert!(
        matches!(&view.status, AttachmentStatus::Historical(reason) if reason.contains("accepted solve")),
        "{:?}",
        view.status
    );
    assert!(Arc::ptr_eq(&cells, &app.coverage_display.cache));
    crate::engine::disk_cache::note_file_removed(&cold);
    app.start_coverage_archive(ctx, path.clone(), false);
    wait(app);
    let view = app.menu_files.archive.view.as_ref().unwrap();
    assert!(view.status.is_current(), "{:?}", view.status);
    let original = view.artifact.as_ref().unwrap().clone();
    assert_eq!(original.cells.len(), cells.len());
    app.start_coverage_archive(ctx, path, false);
    app.coverage_settings.range_m += 1.;
    wait(app);
    app.coverage_settings.range_m -= 1.;
    let view = app.menu_files.archive.view.take().unwrap();
    assert!(view.status.is_historical());
    assert!(Arc::ptr_eq(&original, view.artifact.as_ref().unwrap()));
    drop(view);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while Arc::strong_count(&original) > 1 {
        assert!(std::time::Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(Arc::ptr_eq(&cells, &app.coverage_display.cache));
}

#[cfg(test)]
#[test]
fn coverage_archive_controls() {
    use crate::app::test_frame::RunTestFrame;
    let ctx = egui::Context::default();
    ctx.set_pixels_per_point(2.);
    ctx.all_styles_mut(|s| {
        s.animation_time = 0.;
        s.interaction.tooltip_delay = 0.;
    });
    let frame = |ready: bool, events| {
        let mut action = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                time: Some(ctx.input(|i| i.time) + 0.2),
                events,
                ..Default::default()
            },
            |ui| {
                action = archive_buttons(
                    ui,
                    true,
                    (!ready).then_some("Finish a full two-way calculation first."),
                )
            },
        );
        (action, output)
    };
    frame(false, vec![]);
    let output = frame(false, vec![]).1;
    let position = |name| {
        output
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == name => {
                    Some(t.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap()
    };
    let click = |pos, ready| {
        frame(ready, vec![egui::Event::PointerMoved(pos)]);
        let mut action = None;
        for pressed in [true, false] {
            action = frame(
                ready,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            )
            .0;
        }
        action
    };
    assert!(click(position("Save .rccov…"), false).is_none());
    let pos = position("Open .rccov…");
    frame(true, vec![egui::Event::PointerMoved(pos)]);
    frame(true, vec![]);
    let output = frame(true, vec![]).1;
    assert!(output.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("portable coverage"))
    ));
    assert!(matches!(click(pos, true), Some(FileCommand::OpenCoverage)));
    let key = |key| egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    };
    frame(true, vec![key(egui::Key::Tab)]);
    frame(true, vec![]);
    assert!(frame(true, vec![key(egui::Key::Enter)]).0.is_some());
}
