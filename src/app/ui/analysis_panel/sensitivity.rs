//! Sensitivity under Compare Builds. The editable list, the worker's
//! named snapshot and the last accepted report have independent lifetimes.
use super::reports::sensitivity_json;
use crate::{
    analysis::{
        assumptions::{AssumptionCase, Change},
        build_options::BuildObjective,
        finalists::{FinalistPins, FinalistRequest, FinalistSettings, FinalistSources},
        jobs::CancellationToken,
        sensitivity::{
            BuildChoice, ComparisonBase, MAX_CASES, PairReport, StabilityReport, estimated_solves,
            evaluate_pair_variants, evaluate_variants,
        },
    },
    app::RidgeCastApp,
    graph::models::NodeId,
};
use eframe::egui;
use std::sync::{Arc, mpsc};

#[derive(Default)]
pub(super) struct Controls {
    epoch: u64,
    pool: Vec<NodeId>,
    picks: [Vec<NodeId>; 2],
    reference: String,
    cases: Vec<AssumptionCase>,
    pending: Option<Pending>,
    accepted: Option<(Arc<Study>, Reply)>,
    status: String,
}

type Pairs = [[NodeId; 2]; 2];

struct Study {
    base: ComparisonBase,
    pairs: Option<Pairs>,
    cases: Vec<AssumptionCase>,
    epoch: u64,
}

#[derive(serde::Serialize)]
#[serde(untagged)]
enum ResultRows {
    Single(Box<StabilityReport>),
    Pairs(Box<PairReport>),
}

struct Reply {
    report: ResultRows,
    json: Arc<String>,
}

struct Pending {
    study: Arc<Study>,
    cancel: CancellationToken,
    rx: mpsc::Receiver<Result<Reply, String>>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn sources(app: &RidgeCastApp) -> Option<FinalistSources> {
    FinalistSources::ready(
        app.active_cache_root.clone(),
        app.terrain_manager.clone(),
        app.land_cover_manager.clone(),
        app.population_manager.clone(),
    )
}

fn settings(app: &RidgeCastApp) -> FinalistSettings {
    FinalistSettings {
        service: app.analysis.builds.settings.service,
        ..app.finalist_settings()
    }
}

fn shortlist(app: &RidgeCastApp) -> Result<Option<Pairs>, &'static str> {
    let controls = &app.analysis.builds;
    let ids = &app.selection.selected_nodes;
    if app.mesh.node_count() > 32 || controls.settings.objective != BuildObjective::Cells {
        return Err("Choose Cells gained on a project of at most 32 nodes.");
    }
    if controls.use_placement
        || (controls.settings.budget == 2 && app.site_settings.placement.active())
    {
        return Err(
            "Check eligibility in Compare Builds. Sensitivity requires placement screening off. Two kits also require no active Site Finder rules.",
        );
    }
    match controls.settings.budget {
        1 if ids.len() == 2 => return Ok(None),
        1 => return Err("Select two willing project repeaters for one kit."),
        2 if (3..=8).contains(&ids.len()) => {}
        2 => return Err("Select all 3–8 proposed project repeaters for two kits."),
        _ => return Err("Choose one or two kits."),
    }
    let draft = &controls.sensitivity;
    if draft.pool.len() != ids.len() || draft.pool.iter().any(|id| !ids.contains(id)) {
        return Err("The selected hosts changed. Choose both pairs again.");
    }
    let [[a, b], [c, d]] = draft.picks.each_ref().map(Vec::as_slice) else {
        return Err("Choose two sites in A and two in B.");
    };
    if a >= b || c >= d || [a, b] == [c, d] || [a, b, c, d].iter().any(|&id| !ids.contains(id)) {
        return Err("Choose different pairs. They may share one host.");
    }
    Ok(Some([[*a, *b], [*c, *d]]))
}

impl Study {
    fn current(&self, app: &RidgeCastApp, live: &FinalistSources) -> bool {
        let controls = &app.analysis.builds.sensitivity;
        let r = &self.base.request;
        let selected = &app.selection.selected_nodes;
        self.epoch == app.network_document.epoch
            && shortlist(app) == Ok(self.pairs)
            && !app.local_data.workspace_restore_pending()
            && r.selected.len() == selected.len()
            && r.selected.iter().all(|id| selected.contains(id))
            && self.cases == controls.cases
            && self.base.name == controls.reference
            && r.settings == settings(app)
            && r.sources.current(live)
            && r.same_network(&app.mesh)
    }
}

impl RidgeCastApp {
    fn sensitivity_blocker(&self) -> Option<&'static str> {
        let c = &self.analysis.builds.sensitivity;
        if c.pending.is_some() || self.analysis.running.is_some() || self.link_run.is_calculating {
            Some("Finish or cancel the running calculation first.")
        } else if self.ready_service_data().is_none() {
            Some(super::readiness::CHECKING_CROPS)
        } else if let Err(reason) = shortlist(self) {
            Some(reason)
        } else if c.reference.trim().is_empty()
            || c.cases.is_empty()
            || c.cases.iter().any(|v| {
                [&v.source, &v.name, &v.rationale]
                    .iter()
                    .any(|s| s.trim().is_empty())
            })
        {
            Some("Name the reference and add at least one named case with source and rationale.")
        } else {
            self.site_finder_busy_reason()
        }
    }

    fn start_sensitivity(&mut self, ctx: &egui::Context) -> Result<(), String> {
        if let Some(reason) = self.sensitivity_blocker() {
            return Err(reason.into());
        }
        let c = &self.analysis.builds.sensitivity;
        let mut selected = self
            .selection
            .selected_nodes
            .iter()
            .copied()
            .collect::<Vec<_>>();
        selected.sort_unstable();
        let mut pins = FinalistPins::default();
        for &id in &selected {
            pins.manual(&self.mesh, id).map_err(|e| e.to_string())?;
        }
        let request = FinalistRequest {
            pins,
            selected,
            mesh: self.mesh.analysis_source_snapshot(),
            sources: sources(self).ok_or(super::readiness::CHECKING_CROPS)?,
            settings: settings(self),
            placement: None,
        };
        let study = Arc::new(Study {
            pairs: shortlist(self)?,
            base: ComparisonBase {
                name: c.reference.clone(),
                request,
            },
            cases: c.cases.clone(),
            epoch: self.network_document.epoch,
        });
        let input = study.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let ctx = ctx.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name("build-sensitivity".into())
            .spawn(move || {
                let run = || {
                    let report = match input.pairs {
                        Some(pairs) => {
                            evaluate_pair_variants(&input.base, pairs, &input.cases, &token)
                                .map(|report| ResultRows::Pairs(Box::new(report)))
                        }
                        None => evaluate_variants(&input.base, &input.cases, &token)
                            .map(|report| ResultRows::Single(Box::new(report))),
                    }
                    .map_err(|e| e.to_string())?;
                    let json = sensitivity_json(&report)?;
                    token.check().map_err(|e| e.to_string())?;
                    Ok(Reply { report, json })
                };
                let _ = tx.send(run());
                ctx.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        let c = &mut self.analysis.builds.sensitivity;
        c.pending = Some(Pending { study, cancel, rx });
        c.status.clear();
        Ok(())
    }

    pub(super) fn poll_sensitivity(&mut self) {
        let c = &mut self.analysis.builds.sensitivity;
        if c.epoch != self.network_document.epoch {
            *c = Controls {
                epoch: self.network_document.epoch,
                reference: "Nominal".into(),
                ..Default::default()
            };
        }
        let Some(job) = self.analysis.builds.sensitivity.pending.as_ref() else {
            return;
        };
        let Some(live) = sources(self) else {
            return;
        };
        let result = if !job.study.current(self, &live) || job.cancel.is_canceled() {
            Err("Inputs changed or run canceled. Previous results retained.".into())
        } else {
            match job.rx.try_recv() {
                Ok(value) => value,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(_) => Err("Sensitivity worker stopped.".into()),
            }
        };
        let study = job.study.clone();
        let c = &mut self.analysis.builds.sensitivity;
        c.pending = None;
        match result {
            Ok(report) => {
                c.accepted = Some((study, report));
                c.status.clear();
            }
            Err(error) => c.status = error,
        }
    }

    pub(super) fn sensitivity_ui(&mut self, ui: &mut egui::Ui) {
        egui::CollapsingHeader::new(match self.analysis.builds.settings.budget {
            1 => "Sensitivity • one kit",
            2 => "Sensitivity • two kits",
            _ => "Sensitivity",
        })
        .show(ui, |ui| {
            self.sensitivity_editor(ui);
        })
        .header_response
        .on_hover_text("Find assumptions that change which of two builds serves more cells.");
    }

    fn sensitivity_editor(&mut self, ui: &mut egui::Ui) -> egui::Response {
        let pairs = self.analysis.builds.settings.budget == 2;
        let ids = &self.selection.selected_nodes;
        let controls = &mut self.analysis.builds.sensitivity;
        let site = if pairs {
            ui.label("Select all 3–8 proposed hosts. None serve the baseline. Pick two different pairs to compare on one Full CPU grid. They can share one host.");
            if controls.pool.len() != ids.len() || controls.pool.iter().any(|id| !ids.contains(id))
            {
                controls.picks = Default::default();
                controls.pool.clear();
                if (3..=8).contains(&ids.len()) {
                    controls.pool.extend(ids);
                    controls.pool.sort_unstable();
                }
            }
            for (label, picks) in ['A', 'B'].into_iter().zip(&mut controls.picks) {
                ui.horizontal_wrapped(|ui| {
                    for &id in &controls.pool {
                        let picked = picks.contains(&id);
                        let name = self.mesh.get_node(id)
                            .map_or("Missing site", |n| n.name.as_str());
                        let button = crate::app::ui::selection_button(picked, format!("{label} #{id}"));
                        let response = ui.push_id((label, id), |ui| {
                            ui.add_enabled(picked || picks.len() < 2, button)
                        }).inner;
                        let help = format!("Toggle {name} (#{id}) in build {label}. Keep all proposals selected on the map.");
                        let disabled = format!("Remove one site from {label} before adding {name} (#{id}).");
                        if response.on_hover_text(help).on_disabled_hover_text(disabled).clicked() {
                            if picked {
                                picks.retain(|&v| v != id);
                            } else {
                                picks.push(id);
                                picks.sort_unstable();
                            }
                        }
                    }
                });
            }
            controls
                .picks
                .iter()
                .flatten()
                .next()
                .copied()
                .unwrap_or_default()
        } else {
            ui.label("Compare two selected sites on a common Full CPU grid. All other enabled radios form the baseline. Each case changes one assumption.");
            if ids.len() == 2 {
                ids.iter().copied().min().unwrap_or_default()
            } else {
                0
            }
        };
        edit(
            ui,
            "Reference",
            &mut controls.reference,
            "Name the unmodified reference before running.",
        );
        let mut remove = None;
        for (i, c) in controls.cases.iter_mut().enumerate() {
            ui.push_id(i, |ui| {
                ui.group(|ui| {
                    edit(
                        ui,
                        "Case",
                        &mut c.name,
                        "Choose a unique label such as Low, Nominal or High.",
                    );
                    change_editor(ui, &mut c.change, site);
                    edit(
                        ui,
                        "Source",
                        &mut c.source,
                        "Record where this value came from.",
                    );
                    edit(
                        ui,
                        "Rationale",
                        &mut c.rationale,
                        "Explain why this case could affect the decision.",
                    );
                    if ui
                        .small_button("Remove case")
                        .on_hover_text("Remove this case from the next run.")
                        .clicked()
                    {
                        remove = Some(i);
                    }
                })
            });
        }
        if let Some(i) = remove {
            controls.cases.remove(i);
        }
        let add = ui
            .add_enabled(
                controls.cases.len() < MAX_CASES,
                egui::Button::new("Add case"),
            )
            .on_hover_text("Add one independent assumption. No combinations are generated.")
            .on_disabled_hover_text("Twelve cases maximum. Remove one to add another.");
        if add.clicked() {
            controls.cases.push(AssumptionCase {
                name: String::new(),
                change: Change::MinimumMarginDb(self.analysis.minimum_margin_db + 3.),
                source: String::new(),
                rationale: String::new(),
            });
        }
        let service = self.analysis.builds.settings.service;
        let solves = estimated_solves(service, &controls.cases);
        ui.label(format!(
            "{} scenarios including the reference. At most {solves} Full CPU coverage solves. {}",
            controls.cases.len() + 1,
            service.label()
        ));
        if controls.pending.is_some() {
            ui.spinner();
            if ui
                .button("Cancel sensitivity")
                .on_hover_text("Stop this worker and keep the last accepted study.")
                .clicked()
            {
                controls.pending = None;
                controls.status = "Canceled. Previous results retained.".into();
            }
        }
        let blocker = self.sensitivity_blocker();
        let run = ui
            .add_enabled(blocker.is_none(), egui::Button::new("Run sensitivity"))
            .on_hover_text(
                "Use local data and independent Full CPU solves without changing project radios.",
            );
        if let Some(reason) = blocker {
            ui.weak(reason);
            run.on_disabled_hover_text(reason);
        } else if run.clicked()
            && let Err(error) = self.start_sensitivity(ui.ctx())
        {
            self.analysis.builds.sensitivity.status = error;
        }
        let controls = &self.analysis.builds.sensitivity;
        if !controls.status.is_empty() {
            ui.weak(&controls.status);
        }
        if let Some((study, reply)) = &controls.accepted {
            ui.separator();
            if !sources(self).is_some_and(|live| study.current(self, &live)) {
                ui.strong("Historical result — check inputs and rerun.");
            }
            match &reply.report {
                ResultRows::Single(report) => display(ui, report),
                ResultRows::Pairs(report) => {
                    ui.label(format!(
                        "Hosts excluded from baseline • {:?}",
                        report.host_pool
                    ));
                    display(ui, &report.study);
                }
            }
            if ui.add_enabled(self.analysis.clipboard_rx.is_none(),egui::Button::new("Copy sensitivity JSON"))
                .on_hover_text("Copy this result with original radios, locations, named inputs and evidence receipts.")
                .on_disabled_hover_text("Wait for the previous copy to finish.")
                .clicked()
            {
                self.copy_analysis_text(reply.json.clone(),ui.ctx());
            }
        }
        add
    }
}

fn edit(ui: &mut egui::Ui, label: &str, text: &mut String, help: &str) {
    ui.horizontal(|ui| {
        ui.label(label);
        ui.add(
            egui::TextEdit::singleline(text).char_limit(if label == "Reference" {
                128
            } else {
                256
            }),
        )
        .on_hover_text(help);
    });
}

fn change_editor(ui: &mut egui::Ui, change: &mut Change, site: NodeId) {
    use Change::*;
    let choices = [
        (
            matches!(change, MinimumMarginDb(_)),
            "Reserve",
            MinimumMarginDb(5.),
            "Set the minimum acceptable directional margin in dB.",
        ),
        (
            matches!(change, NoiseFigureDb { .. }),
            "Noise",
            NoiseFigureDb { site, value: 6. },
            "Changes incoming network links and atmospheric uplink coverage. Compatible measured floors take precedence. Inapplicable cases are omitted.",
        ),
        (
            matches!(change, HeightM { .. }),
            "Height",
            HeightM { site, value: 6. },
            "Set antenna height in metres above the existing reference.",
        ),
        (
            matches!(change, AllowEndpointTransit),
            "Role",
            AllowEndpointTransit,
            "Allow User radios to relay for connected service. Only repeaters serve cells.",
        ),
        (
            matches!(change, SiteOutage(_)),
            "Outage",
            SiteOutage(site),
            "Remove one site's service and transit on the fixed grid.",
        ),
    ];
    ui.horizontal_wrapped(|ui| {
        for (active, label, default, help) in choices {
            if ui
                .add(crate::app::ui::selection_button(active, label))
                .on_hover_text(help)
                .clicked()
                && !active
            {
                *change = default;
            }
        }
    });
    ui.horizontal_wrapped(|ui| {
        if let NoiseFigureDb { site, .. } | HeightM { site, .. } | SiteOutage(site) = change {
            ui.label("Site ID");
            ui.add(egui::DragValue::new(site))
                .on_hover_text("Enter the stable project ID of an enabled radio.");
        }
        let (value, range, unit) = match change {
            MinimumMarginDb(m) => (m, -300. ..=300., " dB reserve"),
            NoiseFigureDb { value, .. } => (value, 0. ..=100., " dB noise figure"),
            HeightM { value, .. } => (value, 0.1..=3000., " m antenna height"),
            AllowEndpointTransit => {
                ui.label("Allow User transit (connected service)");
                return;
            }
            SiteOutage(_) => return,
        };
        ui.add(
            egui::DragValue::new(value)
                .range(range)
                .speed(0.1)
                .suffix(unit),
        )
        .on_hover_text("Absolute scenario value. Enter to confirm.");
    });
}

fn display<C: BuildChoice>(ui: &mut egui::Ui, r: &StabilityReport<C>) {
    let grid = &r.evidence[0];
    ui.strong(format!(
        "{} • {} tested scenarios, including the reference",
        r.reference,
        r.scenarios.len()
    ));
    ui.label(format!(
        "{} • {:?} • {} cells • requested radius {} m, actual {:.2} m (shared grid limits)",
        r.settings.service.label(),
        r.settings.direction,
        grid.grid_cells,
        r.settings.requested_radius_m,
        grid.radius_m
    ));
    for (i, id) in r.choices.iter().enumerate() {
        ui.label(format!(
            "{} served {}–{} cells and won {} tested scenarios.",
            id.description(),
            r.min_cells[i],
            r.max_cells[i],
            r.wins[i]
        ));
    }
    ui.label(format!(
        "{} ties • {} omitted • Counts do not predict likelihood.",
        r.ties, r.omissions
    ));
    for (i, row) in r.scenarios.iter().enumerate() {
        let case = i.checked_sub(1).map(|j| &r.cases[j]);
        if let Some(c) = case {
            let change = match c.change {
                Change::MinimumMarginDb(m) => format!("Reserve {m} dB"),
                Change::HeightM { site, value } => format!("#{site} height {value} m"),
                Change::NoiseFigureDb { site, value } => format!("#{site} noise figure {value} dB"),
                Change::AllowEndpointTransit => "User transit permitted".into(),
                Change::SiteOutage(site) => format!("#{site} outage"),
            };
            ui.weak(format!("{change} • {} • {}", c.source, c.rationale));
        }
        if let Some([a, b]) = row.cells {
            let outcome = row
                .winner
                .map_or_else(|| "Tie".into(), |id| format!("{} wins", id.description()));
            let requested = match case.map(|c| c.change) {
                Some(Change::MinimumMarginDb(m)) => m,
                _ => r.settings.margin_db,
            };
            ui.label(format!(
                "{} • {} {a} cells / {} {b} cells • {outcome} • requested {requested} dB, applied {:.1} dB (0.1 dB steps)",
                row.name, r.choices[0].description(), r.choices[1].description(), row.effective_margin_db
            ));
        } else {
            ui.label(format!(
                "{} omitted • {}",
                row.name,
                row.omission.as_deref().unwrap_or("Incomplete evidence")
            ));
        }
    }
    if let Some(disagreement) = &r.disagreement {
        let [a, b] = &disagreement.cases;
        let [left, right] = disagreement.winners;
        ui.strong(format!(
            "Choices disagree • {a} favors {} • {b} favors {}",
            left.description(),
            right.description()
        ));
        ui.label(&disagreement.observation);
    } else if r.reversals.is_empty() {
        ui.label("No tested reversal of a clear reference winner.");
    }
    for rev in &r.reversals {
        ui.label(format!(
            "Smallest tested reversal for {} • {} • change {:.2}",
            rev.assumption, rev.name, rev.absolute_change
        ));
    }
}

#[cfg(test)]
pub(super) fn exercise(app: &mut RidgeCastApp, ctx: &egui::Context) {
    use crate::app::test_frame::RunTestFrame;
    use std::time::{Duration, Instant};
    ctx.set_pixels_per_point(2.);
    app.poll_sensitivity();
    let mut host = app.mesh.get_node(7).unwrap().clone();
    host.id = 81;
    host.lon -= 0.008;
    app.mesh.add_node(host.clone());
    app.selection.selected_nodes = [7, 81].into_iter().collect();
    app.analysis.builds.settings.budget = 1;
    app.analysis.builds.settings.service = crate::analysis::assumptions::ServiceObjective::Local;
    app.analysis.builds.sensitivity.reference = "Nominal".into();
    app.coverage_settings.hex_resolution_m = 100.;
    let frame = |app: &mut RidgeCastApp, events| {
        let mut add = None;
        let out = ctx.run_test_frame(
            egui::RawInput {
                time: Some(ctx.input(|i| i.time) + 0.3),
                events,
                ..Default::default()
            },
            |ui| add = Some(app.sensitivity_editor(ui)),
        );
        (add.unwrap(), out)
    };
    assert!(app.sensitivity_blocker().is_some());
    let (button, _) = frame(app, vec![]);
    let pos = button.rect.center();
    frame(app, vec![egui::Event::PointerMoved(pos)]);
    frame(app, vec![]);
    let (_, help) = frame(app, vec![]);
    assert!(help.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("No combinations"))
    ));
    for pressed in [true, false] {
        frame(
            app,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            }],
        );
    }
    assert_eq!(app.analysis.builds.sensitivity.cases.len(), 1);
    let (add, _) = frame(app, vec![]);
    add.request_focus();
    frame(
        app,
        vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }],
    );
    assert_eq!(app.analysis.builds.sensitivity.cases.len(), 2);
    let cases = &mut app.analysis.builds.sensitivity.cases;
    cases[0].name = "High".into();
    cases[0].source = "Synthetic".into();
    cases[0].rationale = "Stress reserve".into();
    cases.resize(MAX_CASES, cases[0].clone());
    assert!(!frame(app, vec![]).0.enabled());
    app.analysis.builds.sensitivity.cases.truncate(1);
    let revision = app.mesh.topology_revision();
    app.start_sensitivity(ctx).unwrap();
    let start = Instant::now();
    let mut updates = 0;
    let mut longest = Duration::ZERO;
    while app.analysis.builds.sensitivity.pending.is_some() {
        assert!(start.elapsed() < Duration::from_secs(45));
        let before = Instant::now();
        app.poll_sensitivity();
        frame(app, vec![]);
        updates += 1;
        longest = longest.max(before.elapsed());
        std::thread::sleep(Duration::from_millis(5));
    }
    if std::env::var_os("RIDGECAST_SENSITIVITY_TIMING").is_some() {
        eprintln!(
            "F3 egui {updates} frames, max {longest:?}, elapsed {:?}",
            start.elapsed()
        );
    }
    assert_eq!(app.mesh.topology_revision(), revision);
    let controls = &app.analysis.builds.sensitivity;
    assert!(controls.accepted.is_some(), "{}", controls.status);
    let (study, reply) = controls.accepted.as_ref().unwrap();
    let previous = reply.json.clone();
    let json: serde_json::Value = serde_json::from_str(&previous).unwrap();
    assert_eq!(json["cases"][0]["source"], "Synthetic");
    assert_eq!(json["scenarios"].as_array().unwrap().len(), 2);
    host.hidden = !host.hidden;
    app.mesh.update_node(81, host);
    assert!(study.current(app, &sources(app).unwrap()));
    app.start_sensitivity(ctx).unwrap();
    app.analysis.minimum_margin_db += 1.;
    app.poll_sensitivity();
    let controls = &app.analysis.builds.sensitivity;
    assert!(controls.pending.is_none());
    assert!(Arc::ptr_eq(
        &previous,
        &controls.accepted.as_ref().unwrap().1.json
    ));
    // Queue a completed study before Undo restores the saved profile.
    app.start_sensitivity(ctx).unwrap();
    let job = app.analysis.builds.sensitivity.pending.as_mut().unwrap();
    let ready = job
        .rx
        .recv_timeout(Duration::from_secs(45))
        .unwrap()
        .unwrap();
    let (tx, rx) = mpsc::channel();
    job.rx = rx;
    tx.send(Ok(ready)).unwrap();
    app.mesh.config.analysis_profile = Some(crate::analysis::assumptions::AnalysisProfile {
        minimum_margin_db: app.analysis.minimum_margin_db + 3.,
        ..Default::default()
    });
    app.poll_analysis(ctx);
    let controls = &app.analysis.builds.sensitivity;
    assert!(controls.pending.is_none());
    assert!(Arc::ptr_eq(
        &previous,
        &controls.accepted.as_ref().unwrap().1.json
    ));
    assert_eq!(json["schema"], 1);
    assert_eq!(json["choices"], serde_json::json!([7, 81]));

    app.analysis.builds.settings.budget = 2;
    app.site_settings.placement = Default::default();
    assert!(app.sensitivity_blocker().unwrap().contains("3–8"));
    for id in [4, 14] {
        let mut node = app.mesh.get_node(7).unwrap().clone();
        node.id = id;
        node.lat += f64::from(id) * 0.001;
        app.mesh.add_node(node);
        app.selection.selected_nodes.insert(id);
    }
    let rev = app.mesh.topology_revision();
    let hover = |app: &mut RidgeCastApp, label: &str, expected: &str| {
        let (_, out) = frame(app, vec![]);
        let pos = out
            .shapes
            .iter()
            .find_map(|s| {
                if let egui::Shape::Text(t) = &s.shape
                    && t.galley.text() == label
                {
                    Some(t.visual_bounding_rect().center())
                } else {
                    None
                }
            })
            .unwrap_or_else(|| panic!("Missing {label}"));
        frame(app, vec![egui::Event::PointerMoved(pos)]);
        frame(app, vec![]);
        let (_, help) = frame(app, vec![]);
        assert!(
            help.shapes.iter().any(
                |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains(expected))
            ),
            "{label} missing {expected}"
        );
        pos
    };
    let click = |app: &mut RidgeCastApp, label: &str, expected: &str| {
        let pos = hover(app, label, expected);
        for pressed in [true, false] {
            frame(
                app,
                vec![egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                }],
            );
        }
    };
    hover(app, "Run sensitivity", "Choose two sites");
    for label in ["A #7", "A #4", "B #4", "B #7"] {
        click(app, label, "Toggle");
    }
    assert!(
        app.sensitivity_blocker()
            .unwrap()
            .contains("different pairs")
    );
    click(app, "A #14", "Remove one site");
    assert_eq!(app.analysis.builds.sensitivity.picks[0], [4, 7]);
    click(app, "B #7", "Toggle");
    click(app, "B #81", "Toggle");
    assert_eq!(shortlist(app), Ok(Some([[4, 7], [4, 81]])));
    app.site_settings.placement.require_permission = true;
    assert!(app.sensitivity_blocker().unwrap().contains("Site Finder"));
    app.site_settings.placement.require_permission = false;
    click(app, "Run sensitivity", "independent Full CPU");
    let start = Instant::now();
    while app.analysis.builds.sensitivity.pending.is_some() {
        assert!(start.elapsed() < Duration::from_secs(45));
        app.poll_analysis(ctx);
        std::thread::sleep(Duration::from_millis(5));
    }
    let controls = &app.analysis.builds.sensitivity;
    let (study, reply) = controls.accepted.as_ref().unwrap();
    assert!(
        study.current(app, &sources(app).unwrap()),
        "{}",
        controls.status
    );
    let accepted = reply.json.clone();
    let json: serde_json::Value = serde_json::from_str(&accepted).unwrap();
    assert_eq!(json["schema"], 2);
    assert_eq!(json["host_pool"], serde_json::json!([4, 7, 14, 81]));
    assert_eq!(json["choices"][1]["sites"], serde_json::json!([4, 81]));
    assert_eq!(
        json["receipts"][0]["baseline"]["contributors"],
        serde_json::json!([3])
    );
    assert!(frame(app, vec![]).1.shapes.iter().any(
        |s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text().contains("B (#4 + #81)"))
    ));
    for change_pool in [false, true] {
        app.start_sensitivity(ctx).unwrap();
        let job = app.analysis.builds.sensitivity.pending.as_mut().unwrap();
        let ready = job
            .rx
            .recv_timeout(Duration::from_secs(45))
            .unwrap()
            .unwrap();
        let (tx, rx) = mpsc::channel();
        job.rx = rx;
        tx.send(Ok(ready)).unwrap();
        if change_pool {
            app.selection.selected_nodes.remove(&14);
        } else {
            click(app, "A #7", "Toggle");
            click(app, "A #14", "Toggle");
        }
        app.poll_analysis(ctx);
        let controls = &app.analysis.builds.sensitivity;
        assert!(controls.pending.is_none());
        assert!(Arc::ptr_eq(
            &accepted,
            &controls.accepted.as_ref().unwrap().1.json
        ));
        assert!(
            !controls
                .accepted
                .as_ref()
                .unwrap()
                .0
                .current(app, &sources(app).unwrap())
        );
        if !change_pool {
            click(app, "A #14", "Toggle");
            click(app, "A #7", "Toggle");
        }
    }
    frame(app, vec![]);
    assert!(
        app.analysis
            .builds
            .sensitivity
            .picks
            .iter()
            .all(Vec::is_empty)
    );
    assert_eq!(app.mesh.topology_revision(), rev);
}
