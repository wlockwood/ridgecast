//! Document-local pins and cancellable Full CPU verification.
use super::RidgeCastApp;
use crate::analysis::{
    assumptions::ServiceObjective,
    build_options::PlacementStatus,
    finalists::{
        FinalistPins, FinalistRequest, FinalistSettings, FinalistSources, VerifiedOption,
        verify_finalists,
    },
    jobs::{AnalysisError, CancellationToken},
};
use crate::graph::models::NodeId;
use std::sync::{Arc, mpsc};
use std::time::Duration;

const CHECKING_CROPS: &str = "Checking land-cover data. Wait for the refresh to finish.";

#[derive(Default)]
pub(crate) struct FinalistUi {
    pub(super) pins: FinalistPins,
    selected: Vec<NodeId>,
    local: bool,
    pending: Option<FinalistJob>,
    accepted: Option<FinalistReport>,
    preview: Option<usize>,
    status: String,
}

struct FinalistJob {
    study: FinalistStudy,
    cancel: CancellationToken,
    reply: mpsc::Receiver<Result<Vec<VerifiedOption>, AnalysisError>>,
}

impl Drop for FinalistJob {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Clone)]
struct FinalistStudy {
    epoch: u64,
    request: Arc<FinalistRequest>,
}

impl FinalistStudy {
    fn current(&self, app: &RidgeCastApp, sources: &FinalistSources) -> bool {
        let r = &self.request;
        let state = &app.site_scan.site_workbench.finalists;
        app.network_document.epoch == self.epoch
            && !app.local_data.workspace_restore_pending()
            && r.selected == state.selected
            && r.pins == state.pins
            && r.settings == app.finalist_settings()
            && r.sources.current(sources)
            && r.same_network(&app.mesh)
            && match &r.placement {
                Some(input) => input.current(&app.site_settings.placement, &app.vectors.overlays),
                None => !app.site_settings.placement.active(),
            }
    }
}

struct FinalistReport {
    study: FinalistStudy,
    rows: Vec<VerifiedOption>,
    historical: bool,
}

impl FinalistReport {
    fn current(&self, app: &RidgeCastApp, sources: &FinalistSources) -> bool {
        !self.historical
            && self.study.current(app, sources)
            && self.rows.first().is_some_and(|row| {
                row.placement.as_ref().is_none_or(|p| {
                    p.current(
                        &app.site_settings.placement,
                        &app.vectors.overlays,
                        &app.terrain_manager,
                    )
                })
            })
    }
}

impl FinalistUi {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(super) fn pinned(&mut self, result: Result<NodeId, AnalysisError>) {
        match result {
            Ok(id) => {
                if self.selected.len() < 2 {
                    self.selected.push(id);
                }
                self.status = format!("Pinned #{id}. Review the shortlist before verification.");
            }
            Err(e) => self.status = e.to_string(),
        }
    }

    fn retire(&mut self) {
        self.preview = None;
        if let Some(report) = &mut self.accepted {
            report.historical = true;
        }
    }
}

impl RidgeCastApp {
    pub(crate) fn finalist_settings(&self) -> FinalistSettings {
        FinalistSettings {
            service: if self.site_scan.site_workbench.finalists.local {
                ServiceObjective::Local
            } else {
                ServiceObjective::HubConnected
            },
            direction: self.analysis.direction,
            margin_db: self.analysis.minimum_margin_db,
            receiver: self.coverage_settings.test_node.resolve(None),
            propagation: self.radio_settings.propagation_settings.clone(),
            land_cover: self.land_cover_config.clone(),
            requested_radius_m: self.coverage_settings.hex_resolution_m,
            algorithm: self.coverage_settings.algorithm,
            angular_resolution_deg: self.coverage_settings.angular_resolution_deg,
            range_m: self.coverage_settings.range_m,
        }
    }

    fn finalist_sources(&self) -> Option<FinalistSources> {
        FinalistSources::ready(
            self.active_cache_root.clone(),
            self.terrain_manager.clone(),
            self.land_cover_manager.clone(),
            self.population_manager.clone(),
        )
    }

    fn finalist_blocker(&self, sources_ready: bool) -> Option<&'static str> {
        if self.site_scan.site_workbench.finalists.selected.is_empty() {
            Some("Choose one or two pinned sites.")
        } else if !sources_ready {
            Some(CHECKING_CROPS)
        } else if self.link_run.is_calculating || self.analysis.running.is_some() {
            Some("Wait for the active calculation to finish.")
        } else {
            self.site_finder_busy_reason()
        }
    }

    fn start_finalists(&mut self, ctx: &egui::Context) -> Result<(), String> {
        let sources = self.finalist_sources();
        if let Some(reason) = self.finalist_blocker(sources.is_some()) {
            if sources.is_none() {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
            return Err(reason.into());
        }
        let placement = &self.site_settings.placement;
        let state = &self.site_scan.site_workbench.finalists;
        let request = Arc::new(FinalistRequest {
            // Preserve the authored inputs used to bind a saved alternative.
            mesh: self.capture_document().into_alternative_source(),
            pins: state.pins.clone(),
            selected: state.selected.clone(),
            settings: self.finalist_settings(),
            sources: sources.ok_or(CHECKING_CROPS)?,
            placement: placement
                .active()
                .then(|| {
                    crate::engine::site_finder::constraints::PlacementInput::capture(
                        placement,
                        &self.vectors.overlays,
                    )
                })
                .transpose()?,
        });
        let study = FinalistStudy {
            epoch: self.network_document.epoch,
            request: request.clone(),
        };
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let (tx, reply) = mpsc::channel();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("verify-finalists".into())
            .spawn(move || {
                let _ = tx.send(verify_finalists(&request, &token));
                ctx.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        let state = &mut self.site_scan.site_workbench.finalists;
        state.retire();
        state.pending = Some(FinalistJob {
            study,
            cancel,
            reply,
        });
        state.status = "Running independent Full CPU checks…".into();
        Ok(())
    }

    pub(crate) fn poll_finalists(&mut self, ctx: &egui::Context) {
        if !self.site_scan.show_site_finder_window {
            self.site_scan.site_workbench.finalists.preview = None;
        }
        let state = &self.site_scan.site_workbench.finalists;
        if state.pending.is_none() && state.accepted.as_ref().is_none_or(|r| r.historical) {
            return;
        }
        let Some(sources) = self.finalist_sources() else {
            ctx.request_repaint_after(Duration::from_millis(50));
            return;
        };
        if state
            .accepted
            .as_ref()
            .is_some_and(|r| !r.historical && !r.current(self, &sources))
        {
            self.site_scan.site_workbench.finalists.retire();
        }
        let Some(job) = self.site_scan.site_workbench.finalists.pending.as_ref() else {
            return;
        };
        let result = if !job.study.current(self, &sources) {
            Err("Verification discarded because study inputs changed.".to_owned())
        } else {
            match job.reply.try_recv() {
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("Verification stopped before completion.".into())
                }
                Ok(Err(error)) => Err(error.to_string()),
                Ok(Ok(rows)) => {
                    let report = FinalistReport {
                        study: job.study.clone(),
                        rows,
                        historical: false,
                    };
                    if report.current(self, &sources) && !job.cancel.is_canceled() {
                        Ok(report)
                    } else {
                        Err("Verification discarded because sources or placement changed.".into())
                    }
                }
            }
        };
        let state = &mut self.site_scan.site_workbench.finalists;
        state.pending = None;
        match result {
            Ok(report) => {
                state.accepted = Some(report);
                state.status.clear();
            }
            Err(error) => state.status = error,
        }
    }

    pub(crate) fn finalist_preview(&self) -> Option<&VerifiedOption> {
        if !self.site_scan.show_site_finder_window {
            return None;
        }
        let state = &self.site_scan.site_workbench.finalists;
        let row = state.preview?;
        let report = state.accepted.as_ref()?;
        let sources = self.finalist_sources()?;
        report
            .current(self, &sources)
            .then(|| report.rows.get(row))
            .flatten()
    }

    pub(crate) fn finalist_controls(&mut self, ui: &mut egui::Ui) -> egui::Response {
        ui.strong("Full CPU finalists (experimental)");
        ui.small("Pin a candidate below or select one proposed repeater on the map. All pinned sites stay out of baseline service, including unchecked pins.");
        let selected = &self.selection.selected_nodes;
        let state = &mut self.site_scan.site_workbench.finalists;
        if ui
            .add_enabled(
                selected.len() == 1,
                egui::Button::new("Pin selected repeater"),
            )
            .on_hover_text(
                "Keep this enabled, non-hub project repeater as a proposal. No project edits.",
            )
            .on_disabled_hover_text("Select exactly one proposed repeater on the map.")
            .clicked()
            && let Some(&id) = selected.iter().next()
        {
            let result = state.pins.manual(&self.mesh, id);
            state.pinned(result);
        }
        let mut remove = None;
        for pin in state.pins.sites() {
            let r = &pin.radio;
            let mut checked = state.selected.contains(&r.id);
            ui.push_id(r.id, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let label = format!(
                        "#{} · {:.6}, {:.6} · {} m",
                        r.id, r.lat, r.lon, r.antenna_height_agl
                    );
                    if ui
                        .add_enabled(
                            checked || state.selected.len() < 2,
                            egui::Checkbox::new(&mut checked, label),
                        )
                        .on_hover_text(
                            "Check one or two to calculate each single and the eligible pair. Unchecked proposals remain outside the baseline.",
                        )
                        .on_disabled_hover_text("Uncheck another finalist first.")
                        .changed()
                    {
                        if checked {
                            state.selected.push(r.id);
                        } else {
                            state.selected.retain(|&id| id != r.id);
                        }
                    }
                    if ui
                        .small_button("Unpin")
                        .on_hover_text("Remove this pin. A project repeater returns to the baseline.")
                        .clicked()
                    {
                        remove = Some(r.id);
                    }
                });
                if let Some(scan) = &pin.scan {
                    ui.small(format!(
                        "{} · {:.1} m scan · raw {:.2}, adjusted {:.2} · {} unavailable",
                        scan.backend, scan.radius_m, scan.raw, scan.score, scan.missing
                    ));
                }
            });
        }
        if let Some(id) = remove {
            state.pins.remove(id);
            state.selected.retain(|&v| v != id);
        }
        ui.checkbox(&mut state.local, "Local service").on_hover_text(
            "Count repeater service without requiring a path to a hub. Otherwise check fresh links to baseline hubs.",
        );
        let settings = self.finalist_settings();
        ui.small(format!(
            "Coverage receiver {} · {} · {} m radius · {} m range before overrides · Analysis {:?} · {} dB. Active placement constraints apply.",
            settings.receiver.name,
            settings.algorithm.label(),
            settings.requested_radius_m,
            settings.range_m,
            settings.direction,
            settings.margin_db,
        ));
        let sources = self.finalist_sources();
        if sources.is_none() {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
        }
        let blocker = self.finalist_blocker(sources.is_some());
        let button = ui
            .add_enabled(blocker.is_none(), egui::Button::new("Verify Full CPU"))
            .on_hover_text("Solve baseline and eligible builds independently from local data, with fixed locations and one grid. Keep the previous result as history.")
            .on_disabled_hover_text(blocker.unwrap_or_default());
        if button.clicked()
            && let Err(error) = self.start_finalists(ui.ctx())
            && error != CHECKING_CROPS
        {
            self.site_scan.site_workbench.finalists.status = error;
        }
        if self.site_scan.site_workbench.finalists.pending.is_some()
            && ui
                .button("Cancel verification")
                .on_hover_text("Discard the whole run and keep the previous result as historical.")
                .clicked()
        {
            let state = &mut self.site_scan.site_workbench.finalists;
            state.pending = None;
            state.status = "Verification canceled.".into();
        }
        let current = sources.as_ref().map(|sources| {
            self.site_scan
                .site_workbench
                .finalists
                .accepted
                .as_ref()
                .is_some_and(|r| r.current(self, sources))
        });
        let state = &mut self.site_scan.site_workbench.finalists;
        if !state.status.is_empty() {
            ui.label(&state.status);
        }
        if let Some(report) = &state.accepted {
            show_finalists(ui, report, current, &mut state.preview);
        }
        ui.separator();
        button
    }
}

fn show_finalists(
    ui: &mut egui::Ui,
    report: &FinalistReport,
    current: Option<bool>,
    preview: &mut Option<usize>,
) {
    let Some(base) = report.rows.first() else {
        return;
    };
    let s = &base.settings;
    let current = if report.historical {
        Some(false)
    } else {
        current
    };
    ui.strong(match current {
        Some(true) => "Verified Full CPU",
        Some(false) => "Historical Full CPU · verify again before use",
        None => CHECKING_CROPS,
    });
    ui.small(format!(
        "{} · {:?} · {} MHz · {} · {} m default range · {} cells in common grid",
        s.service.label(),
        s.direction,
        base.frequency_mhz,
        s.algorithm.label(),
        s.range_m,
        base.grid.len()
    ));
    ui.small(format!("Radius requested {} m, used {} m (common grid limit). Margin requested {} dB, used {:.1} dB (nearest tenth).",s.requested_radius_m,base.coverage.radius_m,s.margin_db,base.effective_margin_db));
    ui.small("Ranked by gained cells. Scan points use different units. Overlap counts once and a disconnected site adds no connected service. Select a row for green gains, red losses and blue unchanged cells.");
    let excluded = base
        .pins
        .sites()
        .iter()
        .map(|pin| format!("#{}", pin.radio.id))
        .collect::<Vec<_>>()
        .join(", ");
    ui.small(format!("Baseline excludes {excluded}."));
    if let Some(screen) = &base.placement {
        for d in &screen.decisions {
            if d.status != PlacementStatus::Eligible {
                ui.label(format!("{:?} · {:?} · {}", d.sites, d.status, d.reason));
            }
        }
    }
    if !base
        .placement
        .as_ref()
        .is_some_and(|p| p.eligible_sites_match_hosts)
    {
        ui.small("Permission unverified.");
    }
    let mut order: Vec<_> = report.rows.iter().enumerate().collect();
    order[1..].sort_by_key(|(_, r)| std::cmp::Reverse(r.gained_cells));
    for (i, row) in order {
        let name = if row.sites.is_empty() {
            "Baseline".into()
        } else {
            row.sites
                .iter()
                .map(|r| format!("#{}", r.id))
                .collect::<Vec<_>>()
                .join(" + ")
        };
        let label = format!(
            "{name} · {} served · +{} / −{}",
            row.served_cells, row.gained_cells, row.lost_cells
        );
        let active = *preview == Some(i);
        if ui
            .add_enabled(
                current == Some(true),
                egui::Button::selectable(active, label),
            )
            .on_hover_text(
                "Toggle this Full CPU comparison on the map. The live network stays unchanged.",
            )
            .on_disabled_hover_text(if current.is_none() {
                CHECKING_CROPS
            } else {
                "Historical results have no live preview."
            })
            .clicked()
        {
            *preview = (!active).then_some(i);
        }
        let evidence = row.link_receipt.map_or_else(
            || "Local only".into(),
            |r| {
                format!(
                    "{} directions checked · cutoff {} dB",
                    r.checked_directions, r.retention_cutoff_db
                )
            },
        );
        ui.small(format!(
            "{} radios · {} in-range cells · {evidence}",
            row.contributors.len(),
            row.coverage.cells
        ));
        if !row.sites.is_empty() {
            let restored = row.reconnected.len();
            ui.small(format!("{} cells in proposed footprint · {} already served · {restored} existing radios reconnected", row.local_cells,row.overlap_cells));
        }
        for site in &row.sites {
            let outcome = if !row.connected.contains(&site.id) {
                "no qualifying hub path"
            } else if row.gained_cells == 0 {
                "no additional service"
            } else {
                "eligible for service"
            };
            ui.small(format!(
                "#{} · {}, {} · {} m {:?} · {} dBi · {outcome}",
                site.id,
                site.lat,
                site.lon,
                site.antenna_height_agl,
                site.antenna_height_reference,
                site.antenna_gain_dbi
            ));
            if let Some(score) = row
                .pins
                .sites()
                .iter()
                .find(|p| p.radio.id == site.id)
                .and_then(|p| p.scan.as_ref())
            {
                ui.small(format!(
                    "At pinning · raw {:.2} points, adjusted {:.2} · {} unavailable",
                    score.raw, score.score, score.missing
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;
    use ridgecast_engine::headless as head;
    use std::time::{Duration, Instant};

    fn frame(
        app: &mut RidgeCastApp,
        ctx: &egui::Context,
        events: Vec<egui::Event>,
    ) -> (egui::Response, egui::FullOutput) {
        let mut button = None;
        let output = ctx.run_test_frame(
            egui::RawInput {
                time: Some(ctx.input(|i| i.time) + 0.3),
                events,
                ..Default::default()
            },
            |ui| {
                button = Some(app.finalist_controls(ui));
                if let Some(result) = app.site_scan.results.get(0).cloned() {
                    app.site_origin_controls(ui, result);
                }
            },
        );
        (button.unwrap(), output)
    }

    fn click(app: &mut RidgeCastApp, ctx: &egui::Context, label: &str) {
        let pos = frame(app, ctx, vec![])
            .1
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().starts_with(label) => {
                    Some(text.visual_bounding_rect().center())
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("Missing control {label}"));
        frame(app, ctx, vec![egui::Event::PointerMoved(pos)]);
        for pressed in [true, false] {
            frame(
                app,
                ctx,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    }

    fn finish_verification(app: &mut RidgeCastApp, ctx: &egui::Context) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.site_scan.site_workbench.finalists.busy() {
            app.poll_finalists(ctx);
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn finish_scan(app: &mut RidgeCastApp, ctx: &egui::Context, lon: f64, overlay: bool) {
        use crate::engine::site_assumptions::{
            EvaluatedSiteOrigin, SiteOriginReference, test_snapshot,
        };
        let mut scan = test_snapshot();
        scan.refinement_depth = 0;
        scan.resolution_m = if overlay { 50. } else { 100. };
        let mut result = crate::jobs::SiteFinderResult {
            lat: 43.25,
            lon: lon + 0.0001,
            resolution_m: scan.resolution_m,
            score: 50.,
            base_score: 60.,
            count_good: 10,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            explanation: Default::default(),
        };
        result.evaluated_origin = Some(EvaluatedSiteOrigin {
            lat: 43.25,
            lon,
            elevation_m: 120.,
            reference: SiteOriginReference::Terrain,
        });
        app.site_scan.scan_is_overlay = overlay;
        app.site_scan.tx.send(crate::jobs::SiteFinderUpdate {
            snapshot: Some(Arc::new(vec![result].into())),
            refinement_seeds: Vec::new(),
            assumptions: Some(scan),
            results: Vec::new(),
            evaluated_cells: 1,
            total_cells: 1,
            is_finished: true,
            phase: None,
        });
        app.process_background_messages(ctx);
    }

    #[test]
    fn pinned_finalists_full_cpu_desktop() {
        const CHILD: &str = "RIDGECAST_FINALISTS_CHILD";
        let Some(root) = std::env::var_os(CHILD) else {
            let dir = tempfile::tempdir().unwrap();
            let result = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path())
                .env(CHILD, dir.path())
                .args([
                    "--exact",
                    "app::site_workflows::finalists::tests::pinned_finalists_full_cpu_desktop",
                    "--nocapture",
                ])
                .output()
                .unwrap();
            assert!(
                result.status.success()
                    && String::from_utf8_lossy(&result.stdout).contains("1 passed"),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
            return;
        };
        let root = std::path::PathBuf::from(root).canonicalize().unwrap();
        assert!(root.starts_with(std::env::temp_dir().canonicalize().unwrap()));
        assert_eq!(
            root,
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        crate::shared_config::TEST_STORAGE
            .set(root.join("cache"))
            .unwrap();
        std::fs::write(
            "terrain_config.json",
            serde_json::to_vec(&crate::engine::terrain::TerrainManagerConfig {
                downloads_offline: true,
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
        app.stop_calculations();
        let engine = head::Engine::new(head::EngineOptions {
            workspace: Some(root.clone()),
            cache_dir: Some(root.join("source")),
            access: head::NetworkAccess::Offline,
            ..Default::default()
        })
        .unwrap();
        let mut session = head::Session {
            id: head::SessionId::from_client_string("test"),
            origin: None,
            dirty: false,
            migrated_on_load: false,
            solve_generation: 0,
            mesh: crate::graph::routing::MeshNetwork::new(),
        };
        crate::analysis::fixtures::service_report_network(&mut session, &engine);
        app.mesh = session.mesh;
        let mut proposal = app.mesh.get_node(7).unwrap().clone();
        proposal.lon += 0.008;
        app.mesh.update_node(7, proposal.clone());
        app.terrain_manager = engine.terrain().clone();
        app.land_cover_manager = engine.land_cover().clone();
        app.population_manager = engine.population().clone();
        app.land_cover_config = engine.land_cover_config();
        app.radio_settings.propagation_settings = engine.propagation();
        app.coverage_settings.algorithm = crate::jobs::CoverageAlgorithm::VertexGrid;
        app.coverage_settings.range_m = 1000.;
        app.coverage_settings.angular_resolution_deg = 1.;
        app.coverage_settings.hex_resolution_m = 100.;
        app.analysis.minimum_margin_db = 0.;
        app.site_scan.show_site_finder_window = true;
        app.site_settings.placement.kits = Some(1);
        let original = app.mesh.topology_revision();
        ctx.set_pixels_per_point(2.);
        app.selection.selected_nodes.clear();
        assert!(!frame(&mut app, &ctx, vec![]).0.enabled());
        app.selection.selected_nodes.insert(7);
        click(&mut app, &ctx, "Pin selected repeater");
        click(&mut app, &ctx, "Local service");
        assert!(app.site_scan.site_workbench.finalists.local);
        let (button, _) = frame(&mut app, &ctx, vec![]);
        assert!(
            button.enabled(),
            "{:?}",
            app.finalist_blocker(app.finalist_sources().is_some())
        );
        frame(
            &mut app,
            &ctx,
            vec![egui::Event::PointerMoved(button.rect.center())],
        );
        let mut tooltip = false;
        for _ in 0..8 {
            let (hovered, help) = frame(&mut app, &ctx, vec![]);
            assert!(hovered.hovered());
            tooltip |= help.shapes.iter().any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("eligible builds independently")));
        }
        assert!(tooltip);
        button.request_focus();
        frame(
            &mut app,
            &ctx,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        assert!(app.site_scan.site_workbench.finalists.busy());
        assert!(!frame(&mut app, &ctx, vec![]).0.enabled());
        app.selection.selected_nodes.clear();
        finish_verification(&mut app, &ctx);
        let state = &app.site_scan.site_workbench.finalists;
        assert!(state.accepted.is_some(), "{}", state.status);
        assert_eq!(app.mesh.topology_revision(), original);
        assert!(app.selection.selected_nodes.is_empty());
        let count = state.accepted.as_ref().unwrap().rows[1].served_cells;
        click(&mut app, &ctx, &format!("#7 · {count} served"));
        assert!(app.build_preview().is_some());
        let land = app.land_cover_manager.clone();
        let unloaded_crop = land.cache_dir().join("worldcover_n36_e139.tif");
        let wait_for_refresh = || {
            let deadline = Instant::now() + Duration::from_secs(10);
            while land.ready_data_revision().is_none() {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        crate::engine::disk_cache::note_file_removed(&unloaded_crop);
        assert!(app.build_preview().is_none(), "wait to show the preview");
        wait_for_refresh();
        assert!(app.build_preview().is_some());
        crate::engine::disk_cache::note_file_removed(&unloaded_crop);
        assert!(app.start_finalists(&ctx).is_err(), "wait to start a solve");
        wait_for_refresh();
        assert!(app.build_preview().is_some());

        app.start_finalists(&ctx).unwrap();
        let pending = app
            .site_scan
            .site_workbench
            .finalists
            .pending
            .as_mut()
            .unwrap();
        let completed = pending.reply.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(completed.is_ok());
        let (tx, reply) = mpsc::channel();
        tx.send(completed).unwrap();
        pending.reply = reply;
        app.site_scan.show_site_finder_window = false;
        crate::engine::disk_cache::note_file_removed(&unloaded_crop);
        app.poll_finalists(&ctx);
        assert!(app.site_scan.site_workbench.finalists.busy());
        wait_for_refresh();
        app.poll_finalists(&ctx);
        assert!(!app.site_scan.site_workbench.finalists.busy());
        app.site_scan.show_site_finder_window = true;
        click(&mut app, &ctx, &format!("#7 · {count} served"));
        assert!(app.build_preview().is_some());

        let loaded_crop = land.cache_dir().join("worldcover_n35_e139.tif");
        std::fs::create_dir_all(land.cache_dir()).unwrap();
        crate::engine::landcover::write_test_crop(
            &mut std::fs::File::create(&loaded_crop).unwrap(),
            &vec![10; 3600 * 3600],
        );
        assert!(land.load_cached_tile_for_point_arc(35.5, 139.5).is_some());
        // A fresh result now binds the decoded crop before we remove it.
        app.start_finalists(&ctx).unwrap();
        finish_verification(&mut app, &ctx);
        click(&mut app, &ctx, &format!("#7 · {count} served"));
        assert!(app.build_preview().is_some());
        std::fs::remove_file(&loaded_crop).unwrap();
        crate::engine::disk_cache::note_file_removed(&loaded_crop);
        app.poll_finalists(&ctx);
        assert!(
            !app.site_scan
                .site_workbench
                .finalists
                .accepted
                .as_ref()
                .unwrap()
                .historical
        );
        wait_for_refresh();
        app.poll_finalists(&ctx);
        assert!(
            app.site_scan
                .site_workbench
                .finalists
                .accepted
                .as_ref()
                .unwrap()
                .historical
        );
        assert!(app.build_preview().is_none());
        app.start_finalists(&ctx).unwrap();
        finish_verification(&mut app, &ctx);
        click(&mut app, &ctx, &format!("#7 · {count} served"));
        assert!(app.build_preview().is_some());
        proposal.hidden = true;
        app.mesh.update_node(7, proposal);
        app.selection.selected_nodes.insert(3);
        app.poll_finalists(&ctx);
        assert!(app.build_preview().is_some());
        app.coverage_settings.hex_resolution_m = 200.;
        app.poll_finalists(&ctx);
        assert!(app.build_preview().is_none());
        assert!(
            app.site_scan
                .site_workbench
                .finalists
                .accepted
                .as_ref()
                .unwrap()
                .historical
        );
        app.start_finalists(&ctx).unwrap();
        app.site_settings.placement.kits = Some(0);
        app.poll_finalists(&ctx);
        assert!(!app.site_scan.site_workbench.finalists.busy());
        app.start_finalists(&ctx).unwrap();
        click(&mut app, &ctx, "Cancel verification");
        let state = &app.site_scan.site_workbench.finalists;
        assert!(!state.busy());
        assert!(state.accepted.as_ref().unwrap().historical);
        app.site_settings.placement.kits = Some(1);
        app.land_cover_config.enabled = true;
        app.start_finalists(&ctx).unwrap();
        finish_verification(&mut app, &ctx);
        let state = &app.site_scan.site_workbench.finalists;
        assert!(state.status.contains("land cover"), "{}", state.status);
        let old = state.accepted.as_ref().unwrap();
        assert!(old.historical);
        assert_eq!(old.rows[1].served_cells, count);
        assert!(app.build_preview().is_none());
        app.land_cover_config.enabled = false;
        app.site_scan.site_workbench.reset_for_document();
        assert!(
            app.site_scan
                .site_workbench
                .finalists
                .pins
                .sites()
                .is_empty()
        );
        finish_scan(&mut app, &ctx, -78.75555555, false);
        click(&mut app, &ctx, "Pin finalist");
        let pin = app.site_scan.site_workbench.finalists.pins.sites()[0].clone();
        assert_eq!(pin.radio.lon, -78.75555555);
        finish_scan(&mut app, &ctx, -78.756, true);
        assert_eq!(
            app.site_scan.overlay_results[0]
                .evaluated_origin
                .unwrap()
                .lon,
            -78.756
        );
        finish_scan(&mut app, &ctx, -78.752, false);
        assert_eq!(
            app.site_scan.results[0].evaluated_origin.unwrap().lon,
            -78.752
        );
        let state = &app.site_scan.site_workbench.finalists;
        assert_eq!(state.pins.sites(), &[pin]);
    }
}
