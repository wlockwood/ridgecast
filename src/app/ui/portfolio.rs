//! Desktop portfolio worker. The UI only selects among completed reports.
use super::{drag_value, window_layout};
use crate::{
    analysis::jobs::CancellationToken,
    app::{NetworkCommand, RidgeCastApp},
    graph::{models::NodeType, routing::MeshNetwork},
    portfolio::{self, Constraints, Prepared, Report, Request, Resources},
};
use std::sync::{
    Arc,
    mpsc::{self, Receiver, TryRecvError},
};
type Point = (f64, f64);
type Stamp = (u64, u64, u64, u64, u64, usize, usize);

pub(crate) struct Preview {
    points: Vec<Point>,
    links: Vec<[Point; 2]>,
    gained: Vec<Point>,
}
impl Preview {
    pub(super) fn paint(
        &self,
        painter: &egui::Painter,
        project: impl Fn(Point) -> Option<egui::Pos2>,
    ) {
        let green = egui::Color32::from_rgb(30, 220, 130);
        for &cell in &self.gained {
            if let Some(p) = project(cell) {
                painter.circle_filled(p, 2., green);
            }
        }
        for &[a, b] in &self.links {
            if let (Some(a), Some(b)) = (project(a), project(b)) {
                painter.line_segment([a, b], egui::Stroke::new(2., egui::Color32::YELLOW));
            }
        }
        for &site in &self.points {
            if let Some(p) = project(site) {
                painter.circle_filled(p, 6., egui::Color32::YELLOW);
                painter.circle_stroke(p, 6., egui::Stroke::new(2., egui::Color32::BLACK));
            }
        }
    }
}

struct Output {
    matrix: Arc<Prepared>,
    report: Result<Report, String>,
    previews: Vec<Arc<Preview>>,
}
struct Job {
    cancel: CancellationToken,
    rx: Receiver<Result<Output, String>>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(crate) struct Window {
    pub open: bool,
    request: Request,
    markers: bool,
    extra: String,
    index: usize,
    stamp: Option<Stamp>,
    result: Option<Output>,
    job: Option<Job>,
    message: String,
}

impl Window {
    pub(super) fn preview(&self) -> Option<Arc<Preview>> {
        if !self.open || self.job.is_some() {
            return None;
        }
        self.result.as_ref()?.previews.get(self.index).cloned()
    }
    pub(crate) fn invalidate(&mut self) {
        if let Some(job) = &self.job {
            job.cancel.cancel();
        }
        if let Some(output) = self.result.take() {
            // The sparse rows can own millions of entries. Release those
            // allocations outside the frame loop, including on Close.
            rayon::spawn(move || drop(output));
        }
        self.request.constraints.pin.clear();
        self.request.constraints.ban.clear();
        self.index = 0;
    }
    fn start(&mut self, ctx: &egui::Context, mesh: MeshNetwork, res: Resources, stamp: Stamp) {
        if self.job.is_some() {
            return;
        }
        // Do not allow Apply on a canceled re-solve with old constraints.
        let prepared = self.result.take().map(|o| o.matrix);
        let mut request = self.request.clone();
        let extra = self.extra.clone();
        let markers = self.markers;
        let ctx = ctx.clone();
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        self.stamp = Some(stamp);
        self.message.clear();
        self.index = 0;
        let (tx, rx) = mpsc::sync_channel(1);
        let worker = std::thread::Builder::new()
            .name("network-portfolio".into())
            .spawn(move || {
                let work = || -> Result<Output, String> {
                    let matrix = if let Some(p) = prepared {
                        p
                    } else {
                        if !extra.trim().is_empty() {
                            let mut value =
                                serde_json::to_value(&request).map_err(|e| e.to_string())?;
                            let options: serde_json::Value =
                                serde_json::from_str(&extra).map_err(|e| e.to_string())?;
                            for (k, v) in options.as_object().ok_or("Expected a JSON object.")? {
                                if k == "constraints" {
                                    return Err("Use the constraint controls above.".into());
                                }
                                value[k] = v.clone();
                            }
                            request = serde_json::from_value(value).map_err(|e| e.to_string())?;
                        }
                        if markers {
                            request.inventory_nodes = mesh
                                .nodes()
                                .filter(|n| n.node_type == NodeType::Marker)
                                .take(501)
                                .map(|n| n.id)
                                .collect();
                            if request.inventory_nodes.is_empty() {
                                return Err("Place at least one marker first.".into());
                            }
                        }
                        Arc::new(portfolio::prepare(&mesh, &res, &request, &token)?)
                    };
                    let report = matrix.solve(&request.constraints, &token);
                    let mut previews = vec![];
                    let coords = |i: usize| {
                        let node = &matrix.sites[i].node;
                        (node.lat, node.lon)
                    };
                    if let Ok(report) = &report {
                        for p in &report.portfolios {
                            let points = p.sites.iter().map(|s| coords(s.index)).collect();
                            let links = p
                                .links
                                .iter()
                                .filter(|l| {
                                    p.sites.iter().any(|s| s.index == l.a || s.index == l.b)
                                })
                                .map(|l| [coords(l.a), coords(l.b)])
                                .collect();
                            // Bound per-frame draw and terrain lookup costs at every zoom.
                            let gained = p
                                .gained
                                .iter()
                                .step_by(p.gained.len().div_ceil(800).max(1))
                                .copied()
                                .collect();
                            previews.push(Arc::new(Preview {
                                points,
                                links,
                                gained,
                            }));
                        }
                    }
                    Ok(Output {
                        matrix,
                        report,
                        previews,
                    })
                };
                let _ = tx.send(work());
                ctx.request_repaint();
            });
        match worker {
            Ok(_) => self.job = Some(Job { rx, cancel }),
            Err(e) => self.message = e.to_string(),
        }
    }

    fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let value = job.rx.try_recv();
        if matches!(value, Err(TryRecvError::Empty)) {
            return;
        }
        let canceled = job.cancel.is_canceled();
        self.job = None;
        if canceled {
            self.message = "Optimization canceled.".into();
            return;
        }
        match value {
            Ok(Ok(output)) => self.result = Some(output),
            Ok(Err(error)) => self.message = error,
            Err(_) => self.message = "Optimization worker stopped.".into(),
        }
    }
}

fn settings(ui: &mut egui::Ui, w: &mut Window) -> (bool, bool) {
    let mut rebuild = false;
    let mut changed = false;
    let r = &mut w.request;
    ui.horizontal_wrapped(|ui| {
        rebuild |= ui
            .checkbox(&mut w.markers, "Use markers")
            .on_hover_text(
                "Use map markers as candidates in place of the automatic terrain peak scan.",
            )
            .changed();
        rebuild |= ui
            .checkbox(&mut r.population, "WorldPop")
            .on_hover_text("Weight cells by population on cached WorldPop tiles.")
            .changed();
        rebuild |= ui
            .checkbox(&mut r.subtract_existing, "Fill gaps")
            .on_hover_text(
                "Count only new service above the specified threshold as a coverage gain.",
            )
            .changed();
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Range m");
        rebuild |= ui
            .add(drag_value(&mut r.range_m).range(100.0..=200000.))
            .on_hover_text("Coverage radius for each transmitter, in metres.")
            .changed();
        ui.label("Margin dB");
        rebuild |= ui
            .add(drag_value(&mut r.minimum_margin_db).range(-100.0..=100.))
            .on_hover_text("Minimum receiver fade margin that counts as service.")
            .changed();
        ui.label("Link dB");
        rebuild |= ui
            .add(drag_value(&mut r.link_margin_db).range(-100.0..=100.))
            .on_hover_text("Required backbone margin in both directions.")
            .changed();
    });
    let c = &mut r.constraints;
    ui.horizontal_wrapped(|ui| {
        ui.label("Sites");
        changed |= ui
            .add(drag_value(&mut c.max_sites).range(1..=16))
            .on_hover_text("Maximum number of additions, including relays.")
            .changed();
        ui.label("Budget");
        changed |= ui
            .add(drag_value(&mut c.budget).range(0.001..=1e12))
            .on_hover_text("Total available cost units. The default mast costs one unit.")
            .changed();
        ui.label("Spacing m");
        changed |= ui
            .add(drag_value(&mut c.spacing_m).range(0.0..=100000.))
            .on_hover_text("Minimum ground separation between new sites.")
            .changed();
    });
    ui.horizontal_wrapped(|ui| {
        ui.label("Hops");
        changed |= ui
            .add(drag_value(&mut c.max_hops).range(1..=16))
            .on_hover_text("Maximum hops to the existing network via selected sites.")
            .changed();
        ui.label("Backup bonus");
        changed |= ui
            .add(
                drag_value(&mut c.redundancy_bonus)
                    .range(0.0..=10.)
                    .speed(0.05),
            )
            .on_hover_text("Extra weight for a second serving radio.")
            .changed();
    });
    ui.collapsing("Target polygon, facilities and inventory",|ui|{
        rebuild|=ui.add(egui::TextEdit::multiline(&mut w.extra).char_limit(65536).desired_rows(3).hint_text(r#"{"configurations":[{"height_m":15,"cost":2}]}"#)).on_hover_text("Optional request fields as JSON, using latitude and longitude pairs. These override preparation controls.").changed();
    }).header_response.on_hover_text("Supply a study boundary, priorities, height tiers, costs or exclusions.");
    (rebuild, changed)
}

fn toggle(ui: &mut egui::Ui, label: &str, list: &mut Vec<String>, id: &str, tip: &str) -> bool {
    let mut selected = list.iter().any(|s| s == id);
    if !ui
        .checkbox(&mut selected, label)
        .on_hover_text(tip)
        .changed()
    {
        return false;
    }
    if selected {
        list.push(id.into());
    } else {
        list.retain(|s| s != id);
    }
    true
}
fn results(ui: &mut egui::Ui, output: &Output, index: &mut usize, c: &mut Constraints) -> bool {
    let mut changed = false;
    match &output.report {
        Err(e) => {
            ui.label(e);
        }
        Ok(report) => {
            ui.small(format!("{} targets • {:.0} m grid • {:.0} ms preparation • {:.1} ms search • {:.1} ms verification",report.demand_count,report.resolution_m,report.preparation_ms,report.solver_ms,report.verification_ms));
            ui.label(format!(
                "Existing {:.2} km² • {:.0} people • {:.2} weighted",
                report.before.area_km2, report.before.people, report.before.covered
            ));
            for (i, p) in report.portfolios.iter().enumerate() {
                let s = &p.after;
                let text = format!(
                    "{}   +{:.2} km²   +{:.0} people   +{:.2} weighted\n{} sites • cost {:.2} • {} hops • N-1 loss {:.2}",
                    p.objective,
                    p.added_km2,
                    p.added_people,
                    p.added_weight,
                    p.sites.len(),
                    s.cost,
                    s.hops,
                    s.worst_loss
                );
                if ui.selectable_label(i==*index,text).on_hover_text("Preview these sites and links in yellow and a sample of gained coverage in green.").clicked(){*index=i;}
            }
            if let Some(selected) = report.portfolios.get(*index) {
                for s in &selected.sites {
                    let site = &output.matrix.sites[s.index];
                    ui.label(format!(
                        "{} • {:.1} m • unique {:.2} km² / {:.0} people • backup {:.2} {}",
                        site.id,
                        site.node.antenna_height_agl.unwrap_or_default(),
                        s.unique_km2,
                        s.unique_people,
                        s.backup_weight,
                        if s.bridge { "• bridge" } else { "" }
                    ));
                }
            }
        }
    }
    let candidates = output.matrix.candidates();
    ui.label("Candidate constraints");
    egui::ScrollArea::vertical().max_height(136.).show_rows(
        ui,
        ui.spacing().interact_size.y,
        candidates.len(),
        |ui, range| {
            for site in &candidates[range] {
                ui.horizontal(|ui| {
                    let id = &site.id;
                    if toggle(
                        ui,
                        "Pin",
                        &mut c.pin,
                        id,
                        "Require this candidate and re-solve using the prepared RF matrix.",
                    ) {
                        c.ban.retain(|s| s != id);
                        changed = true;
                    }
                    if toggle(
                        ui,
                        "Ban",
                        &mut c.ban,
                        id,
                        "Exclude all configurations at this location and re-solve.",
                    ) {
                        c.pin.retain(|s| s != id);
                        changed = true;
                    }
                    ui.label(format!(
                        "{}  {:.4}, {:.4}  • {:.1} m",
                        id,
                        site.node.lat,
                        site.node.lon,
                        site.node.antenna_height_agl.unwrap_or_default()
                    ));
                });
            }
        },
    );
    changed
}

impl RidgeCastApp {
    pub(crate) fn show_portfolios(&mut self, ctx: &egui::Context) {
        let stamp = (
            self.network_document.epoch,
            self.network_document.revision,
            self.terrain_manager.configuration_revision(),
            self.terrain_manager.local_source_store().revision(),
            self.terrain_manager.scene_deletion_revision(),
            self.land_cover_manager.data_revision(),
            self.population_manager.data_revision(),
        );
        let local = !self.is_online_network() && self.can_edit_shared_nodes();
        let w = &mut self.portfolios;
        w.poll();
        if w.stamp.is_some_and(|s| s != stamp) {
            w.invalidate();
            w.stamp = None;
            w.message = "Study inputs changed. Prepare again.".into();
        }
        if !w.open {
            return;
        }
        let mut open = true;
        let mut run = false;
        let mut apply = false;
        let mut cancel = false;
        let mut rebuild = false;
        let mut changed = false;
        let busy = w.job.is_some();
        let can_apply = !busy
            && local
            && w.result
                .as_ref()
                .and_then(|r| r.report.as_ref().ok())
                .is_some_and(|r| w.index < r.portfolios.len());
        let window = egui::Window::new("Optimize Network Sites (experimental)")
            .default_width(505.)
            .open(&mut open);
        window_layout::fit_to_contents(window, ctx).show(ctx, |ui| {
            window_layout::scrolling_body_with_footer(ui, |ui| {
                ui.small("Uses cached terrain and existing radios as the backbone. Green dots sample coverage gain. Population is counted only with WorldPop.");
                if busy {
                    ui.spinner();
                    ui.label("Calculating portfolios…");
                } else {
                    (rebuild, changed) = settings(ui, w);
                    if let Some(output) = &w.result {
                        changed |= results(ui, output, &mut w.index, &mut w.request.constraints);
                    }
                }
                if !w.message.is_empty() {
                    ui.label(&w.message);
                }
            }, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if busy {
                        cancel = ui.button("Cancel")
                            .on_hover_text("Stop preparation or search and discard the pending result.")
                            .clicked();
                    } else {
                        run = ui.button("Optimize")
                            .on_hover_text("Prepare the RF matrix if needed and compare feasible portfolios.")
                            .clicked();
                    }
                    apply = ui.add_enabled(can_apply, egui::Button::new("Apply Portfolio"))
                        .on_hover_text("Add every site in the selected portfolio as a single undoable edit.")
                        .on_disabled_hover_text("Select a verified portfolio in an editable local network.")
                        .clicked();
                });
            });
        });
        w.open = open;
        if rebuild || !open {
            w.invalidate();
            return;
        }
        if cancel && let Some(job) = &w.job {
            job.cancel.cancel();
        }
        if run || (changed && w.result.is_some()) {
            let res = Resources {
                terrain: self.terrain_manager.clone(),
                land_cover: self.land_cover_manager.clone(),
                population: self.population_manager.clone(),
                clutter: self.land_cover_config.clone(),
                propagation: self.radio_settings.propagation_settings.clone(),
                cache: self.coverage_display.cache_mgr.clone(),
            };
            // The worker only needs the shared graph and noise settings.
            // Avoid cloning link evidence or the analysis catalog per pin.
            let mut mesh = self.mesh.graph_edit_snapshot();
            mesh.config.ambient_noise = self.mesh.config.ambient_noise.clone();
            w.start(ctx, mesh, res, stamp);
        } else if apply
            && can_apply
            && let Some(output) = &w.result
            && let Ok(report) = &output.report
            && let Some(p) = report.portfolios.get(w.index)
        {
            match output.matrix.apply(&mut self.mesh, p) {
                Err(e) => w.message = e,
                Ok(nodes) => {
                    w.invalidate();
                    w.open = false;
                    self.push_command(NetworkCommand::MultipleNodesAdded(nodes));
                    self.save_network();
                    self.trigger_recalculation(ctx, None);
                    self.trigger_coverage_for_selection(ctx, false);
                }
            }
        }
    }
}

#[cfg(test)]
impl Window {
    pub(crate) fn matrix_id(&self) -> Option<(usize, usize, usize)> {
        Some((
            Arc::as_ptr(&self.result.as_ref()?.matrix) as usize,
            self.request.constraints.pin.len(),
            self.request.constraints.ban.len(),
        ))
    }
    pub(crate) fn set_radius(&mut self) {
        self.request.range_m = 1200.;
    }
}
