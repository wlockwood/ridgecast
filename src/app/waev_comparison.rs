//! Transient Waev observation comparison workbench.
mod matching;
mod overrides;
use super::RidgeCastApp;
use crate::analysis::waev::{self, Comparison, Dataset};
use crate::analysis::waev_solver::{
    self, HeightSearch, Inputs as SolverInputs, PrepareInputs, PrepareSummary, Proposal, RadioFit,
    Range, Settings as SolverSettings, SolveFailure, UnavailableLink,
};
use crate::graph::models::NodeId;
use matching::{MatchLists, MatchView};
use overrides::Overrides;
use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc,
    },
};

#[derive(Default)]
pub(crate) struct WaevState {
    pub open: bool,
    dataset: Option<Arc<Dataset>>,
    result: Option<Comparison>,
    mappings: HashMap<String, NodeId>,
    before_batch: Option<HashMap<String, NodeId>>,
    match_lists: MatchLists,
    match_view: MatchView,
    candidates: Vec<(NodeId, String)>,
    labels: HashMap<String, String>,
    comparable_links: Vec<usize>,
    comparable_noise: Vec<usize>,
    show_all_links: bool,
    show_all_noise: bool,
    selected: Option<String>,
    tab: usize,
    status: String,
    cancel: Option<Arc<AtomicBool>>,
    rx: Option<mpsc::Receiver<Reply>>,
    generation: u64,
    stamp: Option<Stamp>,
    solver_settings: SolverSettings,
    overrides: Overrides,
    solver_result: Option<Arc<Proposal>>,
    solver_progress: Option<Arc<AtomicUsize>>,
    /// Measured directions the last solve excluded, whether it succeeded or not.
    unavailable_links: Option<Arc<Vec<UnavailableLink>>>,
    /// Paths prepared so far, and how many were requested.
    prepare_progress: Option<(Arc<AtomicUsize>, usize)>,
    applying: bool,
    show_map_stations: bool,
}
#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    epoch: u64,
    revision: u64,
    topology: u64,
    links: Option<String>,
    noise_identity: usize,
    /// Only the network's own identity: geodata revisions also move when tiles
    /// are merely loaded into memory, including by the solver itself.
    frequency_bits: u64,
}
fn may_publish_waev_edits(
    editable: bool,
    blocked: bool,
    expected: Option<&Stamp>,
    current: &Stamp,
) -> bool {
    editable && !blocked && expected.is_some_and(|stamp| stamp == current)
}
fn waev_job_expired(expected: Option<&Stamp>, current: &Stamp) -> bool {
    expected.is_some_and(|stamp| stamp != current)
}
struct ComparisonReply {
    match_lists: MatchLists,
    batch: Option<HashMap<String, NodeId>>,
    comparison: Comparison,
    nodes: Vec<(NodeId, String)>,
    labels: HashMap<String, String>,
    comparable_links: Vec<usize>,
    comparable_noise: Vec<usize>,
}
struct PreparedWaevEdits {
    mesh: crate::graph::routing::MeshNetwork,
    changes: Vec<(
        crate::graph::models::NodeProfile,
        crate::graph::models::NodeProfile,
    )>,
}
struct PreparedWaevNodes {
    mesh: crate::graph::routing::MeshNetwork,
    nodes: Vec<crate::graph::models::NodeProfile>,
    skipped: usize,
    held: usize,
}
enum Reply {
    Loaded(Result<Option<Dataset>, String>),
    Compared(Result<ComparisonReply, String>),
    Solved(Result<Proposal, SolveFailure>),
    PathsPrepared(PrepareSummary),
    ApplyPrepared(Box<PreparedWaevEdits>),
    NodesPrepared(Result<Box<PreparedWaevNodes>, String>),
}
impl WaevState {
    pub(crate) fn map_preview(&self) -> Option<Arc<Dataset>> {
        self.show_map_stations
            .then(|| self.dataset.clone())
            .flatten()
    }
    fn cancel(&mut self) {
        if let Some(c) = self.cancel.take() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(rx) = self.rx.take() {
            rayon::spawn(move || drop(rx));
        }
        self.generation = self.generation.wrapping_add(1);
        self.applying = false;
        self.solver_progress = None;
        self.prepare_progress = None;
    }
    pub(crate) fn reset(&mut self) {
        self.cancel();
        let previous = std::mem::take(self);
        rayon::spawn(move || drop(previous));
    }
    fn invalidate(&mut self) {
        self.cancel();
        if let Some(result) = self.result.take() {
            rayon::spawn(move || drop(result));
        }
        self.stamp = None;
        if let Some(result) = self.solver_result.take() {
            rayon::spawn(move || drop(result));
        }
        self.unavailable_links = None;
    }
    pub(crate) fn invalidate_model_inputs(&mut self) {
        if self.stamp.is_some() {
            self.invalidate();
            self.status = "Model inputs changed. Compare or solve again.".into();
        }
    }
    fn solver_settings_changed(&mut self) {
        if self.solver_progress.is_some() || self.prepare_progress.is_some() || self.applying {
            self.cancel();
            self.status = "Solver settings changed; operation canceled.".into();
        }
        if let Some(old) = self.solver_result.take() {
            rayon::spawn(move || drop(old));
        }
        self.unavailable_links = None;
    }
}
fn page(ui: &mut egui::Ui, id: egui::Id, rows: usize) -> std::ops::Range<usize> {
    let pages = rows.div_ceil(100).max(1);
    let mut current = ui
        .data(|d| d.get_temp::<usize>(id))
        .unwrap_or(0)
        .min(pages - 1);
    ui.horizontal(|ui| {
        if ui
            .add_enabled(current > 0, egui::Button::new("Previous page"))
            .on_hover_text(
                "Show the previous page of rows; paging does not change the results or summary.",
            )
            .on_disabled_hover_text("You are already on the first page.")
            .clicked()
        {
            current -= 1;
        }
        ui.label(format!("Page {} of {pages} · {rows} rows", current + 1));
        if ui
            .add_enabled(current + 1 < pages, egui::Button::new("Next page"))
            .on_hover_text(
                "Show the next page of rows; paging does not change the results or summary.",
            )
            .on_disabled_hover_text("You are already on the last page.")
            .clicked()
        {
            current += 1;
        }
    });
    ui.data_mut(|d| d.insert_temp(id, current));
    current * 100..((current + 1) * 100).min(rows)
}
fn value(v: Option<f64>) -> String {
    v.map(|n| format!("{n:.1}")).unwrap_or_else(|| "—".into())
}
fn node_with_waev_proposal(
    before: &crate::graph::models::NodeProfile,
    resolved: &crate::graph::models::ResolvedNodeProfile,
    site: &waev_solver::ProposedSite,
    pin: bool,
) -> crate::graph::models::NodeProfile {
    let mut after = before.clone();
    if pin || resolved.antenna_height_agl != site.candidate.height_m {
        after.antenna_height_agl = Some(site.candidate.height_m);
    }
    if pin || resolved.antenna_height_reference != site.candidate.height_reference {
        after.antenna_height_reference = Some(site.candidate.height_reference);
    }
    if site.fit.power_fitted
        && site.outgoing > 0
        && (pin || resolved.tx_power_dbm != site.candidate.tx_dbm)
    {
        after.tx_power_dbm = Some(site.candidate.tx_dbm);
    }
    if site.fit.gain_fitted && (pin || resolved.antenna_gain_dbi != site.candidate.gain_dbi) {
        after.antenna_gain_dbi = Some(site.candidate.gain_dbi);
    }
    after
}

fn prepare_waev_nodes(
    mut mesh: crate::graph::routing::MeshNetwork,
    stations: &[crate::analysis::waev::MapStation],
    mappings: &HashMap<String, NodeId>,
    selected: Option<&str>,
    cancel: &AtomicBool,
) -> Result<PreparedWaevNodes, String> {
    // Check against the original graph even when Compare has not been run.
    // Do not let a station added in this batch block another co-located ID.
    let matches = waev::station_matches(stations, &mesh, mappings, cancel)?;
    let by_id: HashMap<_, _> = matches.iter().map(|m| (m.waev_id.as_str(), m)).collect();
    let mut held = 0;
    let mut nodes = Vec::new();
    let mut skipped = 0;
    for station in stations {
        if cancel.load(Ordering::Relaxed) {
            return Err("Node conversion canceled.".into());
        }
        if selected.is_some_and(|id| id != station.id) {
            continue;
        }
        let Some(row) = by_id.get(station.id.as_str()) else {
            return Err("Station matching was incomplete.".into());
        };
        if !matches!(
            row.status,
            waev::MatchStatus::Unmatched | waev::MatchStatus::Nearby | waev::MatchStatus::Review
        ) {
            skipped += 1;
            continue;
        }
        if selected.is_none()
            && row
                .candidates
                .first()
                .is_some_and(|c| c.distance_m <= waev::MAX_MATCH_METRES)
        {
            held += 1;
            continue;
        }
        let id = mesh
            .try_generate_node_id()
            .map_err(|error| error.to_string())?;
        let mut node = crate::graph::models::NodeProfile {
            id,
            name: format!("Waev {}", station.id),
            lat: station.lat,
            lon: station.lon,
            ..Default::default()
        };
        node.attributes.insert("waev_id".into(), station.id.clone());
        if !station.role.is_empty() {
            node.attributes
                .insert("waev_role".into(), station.role.clone());
        }
        mesh.add_node(node.clone());
        nodes.push(node);
    }
    if !nodes.is_empty() {
        mesh.clear_links();
    }
    Ok(PreparedWaevNodes {
        mesh,
        nodes,
        skipped,
        held,
    })
}
/// Build graph edits off the UI thread; cancellation never publishes a partial edit.
fn prepare_waev_edits(
    mut mesh: crate::graph::routing::MeshNetwork,
    proposal: &Proposal,
    overrides: &Overrides,
    cancel: &AtomicBool,
) -> Option<PreparedWaevEdits> {
    let mut changes = Vec::new();
    for site in &proposal.sites {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if !overrides.includes(site) {
            continue;
        }
        let before = mesh.get_node(site.id)?.clone();
        let resolved = mesh.resolve_node(site.id)?;
        let after = node_with_waev_proposal(&before, &resolved, site, overrides.pin);
        if before != after {
            changes.push((before, after));
        }
    }
    for (_, after) in &changes {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        mesh.update_node(after.id, after.clone());
    }
    // Applying always starts a full link solve. Retire the old edges on this
    // worker so the UI does not have to clear a potentially large graph.
    if !changes.is_empty() {
        mesh.clear_links();
    }
    (!cancel.load(Ordering::Relaxed)).then_some(PreparedWaevEdits { mesh, changes })
}
fn solver_range(ui: &mut egui::Ui, label: &str, range: &mut Range) -> bool {
    let mut changed = false;
    ui.horizontal(|ui| {
        ui.label(label);
        for (name, val) in [("Minimum", &mut range.min), ("Maximum", &mut range.max), ("Step", &mut range.step)] {
            ui.label(name);
            let meaning = match name {
                "Minimum" => "First value in this range.",
                "Maximum" => "Upper limit of this range. The last step can fall below it.",
                _ => "Spacing between tested values. Smaller steps test more combinations and can make the search much slower.",
            };
            let effect = if label.starts_with("Mounting height") {
                "Height is measured in meters using the radio's height reference, ground or surface. Changing it changes the antenna ray and terrain clearance. Allowed: 0.1–1,000 m."
            } else if label.starts_with("Transmit") {
                "Transmit power is the radio's output in dBm before antenna gain and losses; changing it affects signals sent from this site. Allowed: −30 to 80 dBm."
            } else {
                "Antenna gain affects signals sent and received. The solver accepts 0 to 60 dBi."
            };
            changed |= ui.add(crate::app::ui::drag_value(val).speed(0.5)).on_hover_text(format!("{label}: {meaning} {effect} Each range allows up to 64 replacement values. Fixed settings stay unchanged. Changing a range clears the proposal and cancels an active search.")).changed();
        }
    });
    changed
}
impl RidgeCastApp {
    fn waev_calculation_blocker(&self) -> Option<&'static str> {
        (self.link_run.is_calculating || self.coverage_run.is_calculating_coverage)
            .then_some("Wait for the current calculation to finish.")
    }

    fn start_waev_node_conversion(&mut self, ctx: &egui::Context, selected: Option<String>) {
        if !self.can_edit_shared_nodes() || self.waev_calculation_blocker().is_some() {
            return;
        }
        let Some(dataset) = self.waev_comparison.dataset.clone() else {
            return;
        };
        let mappings = self.waev_comparison.mappings.clone();
        self.waev_comparison.invalidate();
        self.waev_comparison.stamp = Some(self.waev_stamp());
        let mesh = self.mesh.graph_edit_snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.waev_comparison.cancel = Some(cancel.clone());
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.applying = true;
        self.waev_comparison.status = "Preparing Waev nodes…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = prepare_waev_nodes(
                mesh,
                dataset.map_stations(),
                &mappings,
                selected.as_deref(),
                &cancel,
            )
            .map(Box::new);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Reply::NodesPrepared(result));
                ctx.request_repaint();
            }
        });
    }
    fn start_waev_solver(&mut self, ctx: &egui::Context) {
        if let Err(error) = self.waev_comparison.solver_settings.candidates() {
            self.waev_comparison.status = error;
            return;
        }
        if let Some(reason) = self.waev_calculation_blocker() {
            self.waev_comparison.status = reason.into();
            return;
        }
        let Some(dataset) = self.waev_comparison.dataset.clone() else {
            return;
        };
        self.waev_comparison.cancel();
        if let Some(old) = self.waev_comparison.solver_result.take() {
            rayon::spawn(move || drop(old));
        }
        self.waev_comparison.unavailable_links = None;
        self.waev_comparison.stamp = Some(self.waev_stamp());
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let inputs = SolverInputs {
            mesh: self.mesh.analysis_source_snapshot(),
            dataset,
            mappings: self.waev_comparison.mappings.clone(),
            terrain: self.terrain_manager.clone(),
            land_cover: self.land_cover_manager.clone(),
            land_cover_config: self.land_cover_config.clone(),
            propagation: self.radio_settings.propagation_settings.clone(),
            settings: self.waev_comparison.solver_settings,
        };
        self.waev_comparison.cancel = Some(cancel.clone());
        self.waev_comparison.solver_progress = Some(progress.clone());
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.status = if inputs.settings.validate_fit {
            "Searching settings and validating measured paths…"
        } else {
            "Searching network configurations…"
        }
        .into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = waev_solver::solve(inputs, &cancel, &progress);
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Reply::Solved(result));
                ctx.request_repaint();
            }
        });
    }

    /// Download and prepare the data behind the excluded measured paths that
    /// preparation could fix. The current proposal and list stay on screen.
    fn start_waev_path_preparation(&mut self, ctx: &egui::Context) {
        if let Some(reason) = self.waev_calculation_blocker() {
            self.waev_comparison.status = reason.into();
            return;
        }
        let Some(links) = self.waev_comparison.unavailable_links.clone() else {
            return;
        };
        let directions: Vec<_> = links
            .iter()
            .filter(|link| link.preparable)
            .map(|link| (link.source_id, link.target_id))
            .collect();
        if directions.is_empty() {
            return;
        }
        self.waev_comparison.cancel();
        let total = directions.len();
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(AtomicUsize::new(0));
        let (tx, rx) = mpsc::channel();
        let inputs = PrepareInputs {
            mesh: self.mesh.analysis_source_snapshot(),
            directions,
            terrain: self.terrain_manager.clone(),
            land_cover: self.land_cover_manager.clone(),
            land_cover_config: self.land_cover_config.clone(),
            propagation: self.radio_settings.propagation_settings.clone(),
        };
        self.waev_comparison.cancel = Some(cancel.clone());
        self.waev_comparison.prepare_progress = Some((progress.clone(), total));
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.status = "Preparing measured paths…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(summary) = waev_solver::prepare_paths(inputs, &cancel, &progress)
                && !cancel.load(Ordering::Relaxed)
            {
                let _ = tx.send(Reply::PathsPrepared(summary));
                ctx.request_repaint();
            }
        });
    }

    fn apply_waev_proposal(&mut self, ctx: &egui::Context) {
        if !may_publish_waev_edits(
            self.can_edit_shared_nodes(),
            self.waev_calculation_blocker().is_some(),
            self.waev_comparison.stamp.as_ref(),
            &self.waev_stamp(),
        ) {
            return;
        }
        let Some(proposal) = self.waev_comparison.solver_result.clone() else {
            return;
        };
        self.waev_comparison.cancel();
        let mesh = self.mesh.graph_edit_snapshot();
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        self.waev_comparison.cancel = Some(cancel.clone());
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.applying = true;
        let overrides = self.waev_comparison.overrides.clone();
        self.waev_comparison.status = "Preparing proposed node changes…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let Some(edits) = prepare_waev_edits(mesh, &proposal, &overrides, &cancel) {
                let _ = tx.send(Reply::ApplyPrepared(Box::new(edits)));
                ctx.request_repaint();
            }
        });
    }
    fn waev_stamp(&self) -> Stamp {
        let modeled = self.analysis_link_graph_blocker().is_none();
        Stamp {
            epoch: self.network_document.epoch,
            revision: self.network_document.authored_revision(),
            topology: self.mesh.topology_revision(),
            links: if modeled {
                self.mesh.links_inputs.clone()
            } else {
                None
            },
            noise_identity: if modeled {
                Arc::as_ptr(&self.link_run.ambient_noise_results) as usize
            } else {
                0
            },
            frequency_bits: self.mesh.frequency_mhz.to_bits(),
        }
    }
    fn waev_load(&mut self, ctx: &egui::Context) {
        self.waev_comparison.invalidate();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.waev_comparison.cancel = Some(cancel);
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.status = "Choose a Waev JSON file…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            #[cfg(test)]
            let file = crate::shared_config::TEST_STORAGE
                .get()
                .and_then(|p| p.parent())
                .map(|dir| dir.join("waev.json"));
            #[cfg(not(test))]
            let file = pollster::block_on(
                rfd::AsyncFileDialog::new()
                    .add_filter("Waev JSON", &["json"])
                    .pick_file(),
            )
            .map(|file| file.path().to_path_buf());
            let result = match file {
                Some(f) if !worker_cancel.load(Ordering::Relaxed) => {
                    Dataset::load(&f, &worker_cancel).map(Some)
                }
                _ => Ok(None),
            };
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Reply::Loaded(result));
                ctx.request_repaint();
            }
        });
    }
    fn waev_compare(&mut self, ctx: &egui::Context, accept_radius: Option<f64>) {
        if let Some(reason) = self.waev_calculation_blocker() {
            self.waev_comparison.status = reason.into();
            return;
        }
        let Some(dataset) = self.waev_comparison.dataset.clone() else {
            return;
        };
        if accept_radius.is_some()
            && self.waev_comparison.stamp.as_ref() != Some(&self.waev_stamp())
        {
            self.waev_comparison.invalidate();
            self.waev_comparison.status =
                "Network changed. Compare again before accepting matches.".into();
            return;
        }
        self.waev_comparison.cancel();
        let stamp = self.waev_stamp();
        let mesh = self.mesh.analysis_source_snapshot();
        let noise = stamp
            .links
            .is_some()
            .then(|| Arc::clone(&self.link_run.ambient_noise_results));
        let mut mappings = self.waev_comparison.mappings.clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_cancel = cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.waev_comparison.cancel = Some(cancel);
        self.waev_comparison.rx = Some(rx);
        self.waev_comparison.stamp = Some(stamp);
        let previous = self.waev_comparison.result.take();
        self.waev_comparison.status = "Comparing observations…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            if let (Some(radius), Some(result)) = (accept_radius, previous.as_ref()) {
                matching::accept_pairs(&mut mappings, &result.matches, radius);
            }
            drop(previous);
            let result =
                waev::compare(&dataset, &mesh, noise.as_deref(), &mappings, &worker_cancel).map(
                    |comparison| {
                        let mut nodes: Vec<_> = mesh
                            .nodes()
                            .filter(|n| n.enabled)
                            .map(|n| (n.id, n.name.clone()))
                            .collect();
                        nodes.sort_by(|a, b| a.1.cmp(&b.1));
                        let labels = comparison
                            .matches
                            .iter()
                            .filter_map(|m| {
                                m.node_name.as_ref().map(|name| {
                                    (m.waev_id.clone(), format!("{name} ({})", m.waev_id))
                                })
                            })
                            .collect();
                        let comparable_links = comparison
                            .links
                            .iter()
                            .enumerate()
                            .filter_map(|(i, row)| {
                                row.observed_rssi_dbm.zip(row.modeled_rsl_dbm).map(|_| i)
                            })
                            .collect();
                        let comparable_noise = comparison
                            .noise
                            .iter()
                            .enumerate()
                            .filter_map(|(i, row)| row.modeled_dbm.map(|_| i))
                            .collect();
                        ComparisonReply {
                            match_lists: MatchLists::new(&comparison.matches),
                            batch: accept_radius.map(|_| mappings),
                            comparable_links,
                            comparable_noise,
                            comparison,
                            nodes,
                            labels,
                        }
                    },
                );
            if !worker_cancel.load(Ordering::Relaxed) {
                let _ = tx.send(Reply::Compared(result));
                ctx.request_repaint();
            }
        });
    }
    pub(crate) fn poll_waev_comparison(&mut self, ctx: &egui::Context) {
        if waev_job_expired(self.waev_comparison.stamp.as_ref(), &self.waev_stamp()) {
            self.waev_comparison.invalidate();
            self.waev_comparison.status = "Network changed. Compare or solve again.".into();
        }
        let Some(rx) = &self.waev_comparison.rx else {
            return;
        };
        match rx.try_recv() {
            Ok(reply) => {
                self.waev_comparison.rx = None;
                self.waev_comparison.cancel = None;
                self.waev_comparison.applying = false;
                match reply {
                    Reply::Loaded(Ok(Some(dataset))) => {
                        if let Some(previous) =
                            self.waev_comparison.dataset.replace(Arc::new(dataset))
                        {
                            rayon::spawn(move || drop(previous));
                        }
                        self.waev_comparison.mappings.clear();
                        self.waev_comparison.before_batch = None;
                        self.waev_comparison.match_view = MatchView::default();
                        self.waev_comparison.show_map_stations = true;
                        self.waev_comparison.selected = None;
                        self.waev_comparison.status =
                            "Loaded. Choose Compare to inspect matches.".into();
                    }
                    Reply::Loaded(Ok(None)) => {
                        self.waev_comparison.status = "File selection canceled.".into()
                    }
                    Reply::Loaded(Err(e)) | Reply::Compared(Err(e)) => {
                        self.waev_comparison.status = format!("Error: {e}")
                    }
                    Reply::Solved(result) => {
                        self.waev_comparison.solver_progress = None;
                        match result {
                            Ok(mut proposal) => {
                                let unavailable = std::mem::take(&mut proposal.unavailable_links);
                                self.waev_comparison.unavailable_links =
                                    (!unavailable.is_empty()).then(|| Arc::new(unavailable));
                                self.waev_comparison.status = if proposal.changed_sites == 0 {
                                    "The fit matches the current values. You can still pin inherited values as node overrides."
                                } else {
                                    "Search complete. Review the proposed settings."
                                }.into();
                                self.waev_comparison.overrides = Overrides::default();
                                self.waev_comparison.solver_result = Some(Arc::new(proposal));
                            }
                            Err(failure) => {
                                self.waev_comparison.unavailable_links =
                                    (!failure.unavailable.is_empty())
                                        .then(|| Arc::new(failure.unavailable));
                                self.waev_comparison.status =
                                    format!("Solver: {}", failure.message);
                            }
                        }
                    }
                    Reply::PathsPrepared(summary) => {
                        self.waev_comparison.prepare_progress = None;
                        let PrepareSummary {
                            prepared,
                            attempted,
                        } = summary;
                        let failed = attempted - prepared;
                        self.waev_comparison.status = if failed == 0 {
                            format!(
                                "Prepared all {attempted} measured path(s). Solve again to include them."
                            )
                        } else {
                            format!(
                                "Prepared {prepared} of {attempted} measured path(s); {failed} still lack data that could be downloaded (check the download log). Solve again to include the prepared paths."
                            )
                        };
                    }
                    Reply::NodesPrepared(result) => match result {
                        Err(error) => {
                            self.waev_comparison.status =
                                format!("Could not add Waev nodes: {error}")
                        }
                        Ok(prepared) => {
                            if !may_publish_waev_edits(
                                self.can_edit_shared_nodes(),
                                self.waev_calculation_blocker().is_some(),
                                self.waev_comparison.stamp.as_ref(),
                                &self.waev_stamp(),
                            ) {
                                rayon::spawn(move || drop(prepared));
                                self.waev_comparison.status = "Network or edit permissions changed; no Waev nodes were added.".into();
                            } else if prepared.nodes.is_empty() {
                                let skipped = prepared.skipped;
                                let held = prepared.held;
                                rayon::spawn(move || drop(prepared));
                                self.waev_comparison.status = format!(
                                    "No nodes added. {skipped} existing or conflicting identities. {held} nearby stations held for review. Choose Compare to check matches."
                                );
                            } else {
                                let PreparedWaevNodes {
                                    mesh,
                                    nodes,
                                    skipped,
                                    held,
                                } = *prepared;
                                let count = nodes.len();
                                self.mesh.next_node_id = mesh.next_node_id;
                                self.mesh.adopt_prepared_graph(mesh);
                                self.mesh.links_inputs = None;
                                let old_cache = self.mesh.network_link_cache.take();
                                if old_cache.is_some() {
                                    self.document_save.note_link_cache_change();
                                    rayon::spawn(move || drop(old_cache));
                                }
                                self.link_run.links_superseded = false;
                                self.push_command(crate::app::NetworkCommand::MultipleNodesAdded(
                                    nodes,
                                ));
                                self.save_network();
                                self.waev_comparison.invalidate();
                                self.waev_comparison.status = format!(
                                    "Added {count} nodes. Skipped {skipped} existing or conflicting identities. Held {held} nearby stations for review. Choose Compare to check matches."
                                );
                            }
                        }
                    },
                    Reply::ApplyPrepared(edits) => {
                        // Recheck the entire publication guard after the worker finishes.
                        if !may_publish_waev_edits(
                            self.can_edit_shared_nodes(),
                            self.waev_calculation_blocker().is_some(),
                            self.waev_comparison.stamp.as_ref(),
                            &self.waev_stamp(),
                        ) {
                            rayon::spawn(move || drop(edits));
                            self.waev_comparison.status =
                                "Network or edit permissions changed; proposal was not applied."
                                    .into();
                        } else if edits.changes.is_empty() {
                            rayon::spawn(move || drop(edits));
                            self.waev_comparison.status = "The proposed values already match the node settings; nothing was changed.".into();
                        } else {
                            let edited = edits.changes.len();
                            self.mesh.adopt_prepared_graph(edits.mesh);
                            self.push_command(crate::app::NetworkCommand::MultipleNodesEdited(
                                edits.changes,
                            ));
                            self.save_network();
                            self.waev_comparison.invalidate();
                            self.trigger_recalculation(ctx, None);
                            self.waev_comparison.status = format!(
                                "Applied overrides to {edited} node(s). Recalculating links. Recalculate coverage separately."
                            );
                        }
                    }
                    Reply::Compared(Ok(ComparisonReply {
                        match_lists,
                        batch,
                        comparison: result,
                        nodes,
                        labels,
                        comparable_links,
                        comparable_noise,
                    })) => {
                        let state = &mut self.waev_comparison;
                        state.match_lists = match_lists;
                        if let Some(mappings) = batch {
                            state.publish_batch(mappings);
                        }
                        if let Some(previous) = self.waev_comparison.result.replace(result) {
                            rayon::spawn(move || drop(previous));
                        }
                        let old_links = std::mem::replace(
                            &mut self.waev_comparison.comparable_links,
                            comparable_links,
                        );
                        let old_noise = std::mem::replace(
                            &mut self.waev_comparison.comparable_noise,
                            comparable_noise,
                        );
                        rayon::spawn(move || drop((old_links, old_noise)));
                        let old_labels =
                            std::mem::replace(&mut self.waev_comparison.labels, labels);
                        rayon::spawn(move || drop(old_labels));
                        let previous =
                            std::mem::replace(&mut self.waev_comparison.candidates, nodes);
                        rayon::spawn(move || drop(previous));
                        self.waev_comparison.status = if self.analysis_link_graph_blocker().is_none() {
                            "Comparison complete."
                        } else {
                            "Station matching complete. Recalculate All Links to show modeled signal and noise."
                        }.into();
                    }
                }
            }
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(250))
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.waev_comparison.rx = None;
                self.waev_comparison.cancel = None;
                self.waev_comparison.applying = false;
                self.waev_comparison.solver_progress = None;
                self.waev_comparison.prepare_progress = None;
                self.waev_comparison.status = "Worker stopped before returning a result.".into();
            }
        }
    }
    pub(crate) fn show_waev_comparison(&mut self, ui: &mut egui::Ui) {
        if !self.waev_comparison.open {
            return;
        }
        let ctx = ui.ctx().clone();
        let mut open = true;
        let mut load = false;
        let mut run = false;
        let mut cancel = false;
        let mut solve = false;
        let mut apply = false;
        let mut prepare_paths = false;
        let mut solver_settings_changed = false;
        let mut match_action = None;
        let mut fit_stations = false;
        let mut show_selected_station = false;
        let mut add_stations = false;
        let mut add_selected_station = false;
        let can_add_stations = self.can_edit_shared_nodes()
            && self.waev_comparison.rx.is_none()
            && self.waev_calculation_blocker().is_none();
        let unavailable_reason = if self.waev_comparison.dataset.is_none() {
            "Load a Waev JSON dataset first."
        } else if self.waev_comparison.rx.is_some() {
            "Wait for the current operation or choose Cancel."
        } else {
            self.waev_calculation_blocker().unwrap_or("Ready.")
        };
        crate::app::ui::window_layout::fit_to_contents(egui::Window::new("Waev Comparison (experimental)").id(egui::Id::new("waev_comparison_window")).open(&mut open).default_width(1000.0).default_height(700.0), &ctx).show(&ctx, |ui| {
          crate::app::ui::window_layout::scrolling_body(ui, |ui| {
            ui.horizontal(|ui| { crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::WaevComparison);
                if ui.button("Load Waev JSON…").on_hover_text("Choose a local Waev observation dataset. Loading runs in the background; starting a new load cancels current work and clears the comparison and proposal.").clicked() { load = true; }
                if ui.add_enabled(self.waev_comparison.dataset.is_some() && self.waev_comparison.rx.is_none() && self.waev_calculation_blocker().is_none(), egui::Button::new("Compare")).on_hover_text("Review station matches. When the network has a completed link calculation, also compare observed signal and noise with modeled values.").on_disabled_hover_text(unavailable_reason).clicked() { run = true; }
                if ui.add_enabled(self.waev_comparison.rx.is_some(), egui::Button::new("Cancel")).on_hover_text("Stop the current file load, comparison, solver search, measured-path preparation, or preparation of proposed changes. Any unfinished result is discarded.").on_disabled_hover_text("There is no operation running.").clicked() { cancel = true; } });
            ui.label(&self.waev_comparison.status);
            if ui.button("Field Evidence…").on_hover_text("Open a separate read-only study. Select the recording again to review private station bindings and export options.").clicked() {
                self.open_field_evidence();
            }
            if let Some(d) = &self.waev_comparison.dataset {
                ui.label(format!("{}{} · generated {} · {} nodes · {} directional observations · {} observers", d.region, if d.prototype { " · prototype" } else { "" }, d.generated_at, d.node_count, d.direction_count, d.observer_count));
                if d.skipped_records > 0 { ui.colored_label(egui::Color32::YELLOW, format!("{} malformed or contradictory record(s) were skipped: links to unknown stations or with unreadable channels, readings where both ends disagree, and unreadable noise series.", d.skipped_records)); }
                ui.label(format!("Link dates: {} to {} · Noise dates: {} to {}", d.link_dates.first().map(String::as_str).unwrap_or("unknown"), d.link_dates.last().map(String::as_str).unwrap_or("unknown"), d.first_noise_date.as_deref().unwrap_or("unknown"), d.last_noise_date.as_deref().unwrap_or("unknown")));
                ui.horizontal_wrapped(|ui| {
                    ui.checkbox(&mut self.waev_comparison.show_map_stations, "Show Waev stations on map").on_hover_text("Show imported stations as orange preview dots. They are not network nodes until added; closing this window leaves the preview visible.");
                    if ui.add_enabled(d.map_bounds().is_some(), egui::Button::new("Fit Waev stations")).on_hover_text("Center and zoom the map to show the imported station locations.").on_disabled_hover_text("The dataset contains no station locations.").clicked() { fit_stations = true; }
                    if ui.add_enabled(self.waev_comparison.selected.is_some(), egui::Button::new("Show selected on map")).on_hover_text("Center the map on the selected imported station and show its preview dot.").on_disabled_hover_text("Select an imported station under Nodes first.").clicked() { show_selected_station = true; }
                    if ui.add_enabled(can_add_stations, egui::Button::new("Add unmatched stations as nodes")).on_hover_text("Skip existing matches and hold stations within 100 m of an available node for review under Nodes. Other stations are added together as one undoable edit. Recalculate links afterward.").on_disabled_hover_text("Open an editable network and wait for current calculations or operations to finish.").clicked() { add_stations = true; }
                    if ui.add_enabled(can_add_stations && self.waev_comparison.selected.is_some(), egui::Button::new("Add selected station as node")).on_hover_text("Add this station as a separate node even when another radio is nearby. Existing or conflicting identities are skipped.").on_disabled_hover_text("Select a station under Nodes; the network must be editable and idle.").clicked() { add_selected_station = true; }
                });
                ui.label("Orange dots are imported station previews. Added nodes use assumed repeater and radio defaults; review those settings before analysis.");
                if !d.caveats.is_empty() {
                    egui::CollapsingHeader::new("Dataset caveats").show(ui, |ui| {
                        let id = egui::Id::new("waev_caveat_page");
                        let mut index = ui.data(|data| data.get_temp::<usize>(id)).unwrap_or(0).min(d.caveats.len() - 1);
                        ui.horizontal(|ui| {
                            if ui.add_enabled(index > 0, egui::Button::new("Previous caveat")).on_hover_text("Show the previous warning supplied by the dataset.").on_disabled_hover_text("This is the first source caveat.").clicked() { index -= 1; }
                            ui.label(format!("{} of {}", index + 1, d.caveats.len()));
                            if ui.add_enabled(index + 1 < d.caveats.len(), egui::Button::new("Next caveat")).on_hover_text("Show the next warning supplied by the dataset.").on_disabled_hover_text("This is the last source caveat.").clicked() { index += 1; }
                        });
                        ui.data_mut(|data| data.insert_temp(id, index));
                        let mut chars = d.caveats[index].chars();
                        let excerpt: String = chars.by_ref().take(1000).collect();
                        ui.label(excerpt);
                        if chars.next().is_some() { ui.label("Caveat truncated after 1,000 characters; see the source file for the full text."); }
                    }).header_response.on_hover_text("Read the source's own warnings about these measurements and their reliability.");
                }
            }
            ui.label("Measurements describe received packets; observed links do not represent failed links. Noise measurement bandwidth is unknown. Model values come from the last completed link calculation; recalculate All Links after terrain or settings changes.");
            ui.horizontal(|ui| { for (i,label,help) in [
                (0, "Nodes", "Review station identities and match Waev stations to the radios in this network. Suggested nearby locations are not automatically accepted."),
                (1, "Links", "Compare measured signal strength with predicted received level for each matched direction, channel and evidence type."),
                (2, "Noise", "Compare observer noise readings with RidgeCast's modeled and effective receiver noise floors."),
                (3, "Solver", "Search ranges of height, power and gain to fit matched signal readings; inspect the suggested settings before applying them."),
            ] { ui.selectable_value(&mut self.waev_comparison.tab, i, label).on_hover_text(help); } });
            if self.waev_comparison.tab == 0 && self.waev_comparison.result.is_none() && let Some(dataset) = &self.waev_comparison.dataset {
                ui.label("Select a station to add it individually. Choose Compare to review matches.");
                egui::ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    let stations = dataset.map_stations();
                    let rows = page(ui, egui::Id::new("waev_preview_nodes_page"), stations.len());
                    for station in &stations[rows] {
                        let selected = self.waev_comparison.selected.as_deref() == Some(station.id.as_str());
                        if ui.selectable_label(selected, format!("{} · {} · {:.5}, {:.5}", station.id, if station.role.is_empty() { "unknown role" } else { &station.role }, station.lat, station.lon)).on_hover_text("Select this imported station. It remains a map preview until you add it as a node.").clicked() { self.waev_comparison.selected = Some(station.id.clone()); }
                    }
                });
            }
            if let Some(result) = &self.waev_comparison.result { egui::ScrollArea::both().max_height(550.0).show(ui, |ui| { match self.waev_comparison.tab {
                0 => {
                    match_action = self.waev_comparison.match_view.show(ui, &self.waev_comparison.match_lists, &result.matches,
                        &mut self.waev_comparison.selected, &self.waev_comparison.candidates, self.waev_comparison.before_batch.is_some());
                }
                1 => { ui.label(format!("Matched sample: {} comparisons · median delta {} dB · mean absolute delta {} dB. Observed links are selection-biased.", result.rssi_residuals.count, value(result.rssi_residuals.median_db), value(result.rssi_residuals.mean_absolute_db))); ui.label("RSSI delta = observed minus modeled (dB). Observed SNR and modeled margin are different quantities. Channel lists frequency, bandwidth and spreading factor; comparison checks frequency only. Equipment, bandwidth and modulation can differ."); let mut comparable = !self.waev_comparison.show_all_links;
                if ui.checkbox(&mut comparable, "Only comparable").on_hover_text("Show only rows with both measured RSSI and a modeled received level. Clear this to inspect unmatched or unavailable rows; summary counts stay the same.").changed() { self.waev_comparison.show_all_links = !comparable; } let count = if comparable { self.waev_comparison.comparable_links.len() } else { result.links.len() };
                if count == 0 { ui.label("No comparable links; clear the filter to inspect all observations."); } let rows = page(ui, egui::Id::new("waev_links_page"), count); egui::Grid::new("waev_links_grid").striped(true).show(ui, |ui| { for h in ["Source → receiver", "Channel", "Evidence", "Observed RSSI (dBm)", "Modeled RSL (dBm)", "Delta (dB)", "Observed SNR (dB)", "Modeled margin (dB)", "Status"] { ui.strong(h); } ui.end_row(); for row in rows { let r = &result.links[if comparable { self.waev_comparison.comparable_links[row] } else { row }]; ui.label(format!("{} → {}", self.waev_comparison.labels.get(&r.source).unwrap_or(&r.source), self.waev_comparison.labels.get(&r.target).unwrap_or(&r.target))); ui.label(&r.channel); ui.label(format!("{} / {}", r.evidence, r.observation_source)); ui.label(value(r.observed_rssi_dbm)); ui.label(value(r.modeled_rsl_dbm)); ui.label(value(r.observed_rssi_dbm.zip(r.modeled_rsl_dbm).map(|(a,b)| a-b))); ui.label(value(r.observed_snr_db)); ui.label(value(r.modeled_snr_db)); ui.label(r.status.label()); ui.end_row(); } }); },
                2 => { ui.label(format!("Matched sample: {} comparisons · median delta {} dB · mean absolute delta {} dB. Observer locations are selection-biased.", result.noise_residuals.count, value(result.noise_residuals.median_db), value(result.noise_residuals.mean_absolute_db))); ui.label("Observed noise is a heartbeat-weighted daily mean; modeled and effective floors may use different bandwidths."); let mut comparable = !self.waev_comparison.show_all_noise;
                if ui.checkbox(&mut comparable, "Only comparable").on_hover_text("Show only observations with a modeled noise floor. Clear this to inspect unmatched or unavailable rows; summary counts stay the same.").changed() { self.waev_comparison.show_all_noise = !comparable; } let count = if comparable { self.waev_comparison.comparable_noise.len() } else { result.noise.len() };
                if count == 0 { ui.label("No comparable noise observations; clear the filter to inspect all observations."); } let rows = page(ui, egui::Id::new("waev_noise_page"), count); egui::Grid::new("waev_noise_grid").striped(true).show(ui, |ui| { for h in ["Waev ID", "Observed dBm", "Modeled dBm", "Delta dB", "Effective dBm", "Modeled bandwidth Hz", "Days", "Heartbeat weight", "Effective source"] { ui.strong(h); } ui.end_row(); for row in rows { let r = &result.noise[if comparable { self.waev_comparison.comparable_noise[row] } else { row }]; ui.label(self.waev_comparison.labels.get(&r.waev_id).unwrap_or(&r.waev_id)); ui.label(value(Some(r.observed_dbm))); ui.label(value(r.modeled_dbm)); ui.label(value(r.modeled_dbm.map(|v| r.observed_dbm - v))); ui.label(value(r.effective_dbm)); ui.label(value(r.modeled_bandwidth_hz)); ui.label(r.contributing_days.to_string()); ui.label(format!("{:.0}",r.heartbeat_weight)); ui.label(r.noise_source.unwrap_or("—")); ui.end_row(); } }); }
                _ => {}
            } }); }
            if self.waev_comparison.tab == 3 {
                ui.separator();
                ui.label("Every site with usable readings participates. TX power can vary only where a peer heard the site transmit.");
                let s = &mut self.waev_comparison.solver_settings;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Mounting heights");
                    solver_settings_changed |= ui.selectable_value(&mut s.height_search, HeightSearch::RoofsAndTowers, "Roofs and towers").on_hover_text("Tests more closely spaced heights near the ground and roofline, plus towers up to 150 ft (45.7 m). The solver also checks nearby heights in 0.5 m steps. Taller mounts need stronger evidence, especially from sites with few measured peers.").changed();
                    solver_settings_changed |= ui.selectable_value(&mut s.height_search, HeightSearch::Custom, "Custom range").on_hover_text("Set your own height range and spacing. The solver applies no preference for shorter mounts in this mode.").changed();
                });
                if s.height_search == HeightSearch::Custom {
                    solver_settings_changed |= solver_range(ui, "Mounting height (m)", &mut s.height);
                }
                solver_settings_changed |= ui.checkbox(&mut s.try_surface_mount, "Test above-surface mounts where height is unknown").on_hover_text("The height range uses each radio's current reference, ground or surface. Where a radio has no saved height, height reference, or system, also test its existing default height above the modeled local surface. This can approximate a roof mount. If local surface data is unavailable, the model uses a land-cover estimate.").changed();
                let mut assume_roofs = s.provisional_roof_m.is_some();
                if ui.checkbox(&mut assume_roofs, "Try provisional roof mounts at sparsely measured sites").on_hover_text("For sites with one or two measured peers and no saved mounting settings or radio system, fix the height above the modeled surface in developed areas as a possible roof. The preview labels these assumptions, and applying the proposal writes them as height overrides.").changed() {
                    s.provisional_roof_m = assume_roofs.then_some(waev_solver::DEFAULT_PROVISIONAL_ROOF_M);
                    solver_settings_changed = true;
                }
                if let Some(mast_height) = &mut s.provisional_roof_m {
                    ui.horizontal(|ui| {
                        ui.label("Provisional mast above surface (m)");
                        solver_settings_changed |= ui.add(crate::app::ui::drag_value(mast_height).range(0.1..=10.0).speed(0.1)).on_hover_text("Enter the height above the modeled surface for these provisional mounts. Eligible sites use developed land cover and a modeled surface between ground level and 20 m above ground.").changed();
                    });
                }
                ui.horizontal_wrapped(|ui| {
                    ui.label("Radio settings to fit");
                    for (mode, label, tooltip) in [
                        (RadioFit::PowerAndGain, "Power and gain", "Fit transmit power and antenna gain together at each tested height. Incoming readings help estimate gain. With only outgoing readings, several power and gain combinations can fit equally well."),
                        (RadioFit::Fixed, "Keep power and gain", "Fit antenna heights with all current radio power and gain settings fixed."),
                        (RadioFit::Power, "Transmit power", "Fit transmit power using the configured gains. Choose this when you know the antenna gains."),
                        (RadioFit::Gain, "Antenna gain", "Fit antenna gain using the configured transmit powers. Choose this when you know the radio output powers."),
                    ] {
                        solver_settings_changed |= ui.selectable_value(&mut s.radio_fit, mode, label).on_hover_text(tooltip).changed();
                    }
                });
                if s.radio_fit != RadioFit::Fixed {
                    solver_settings_changed |= ui.checkbox(&mut s.allow_exceptions, "Allow exceptions to preferred radio ranges")
                        .on_hover_text("Favor the listed power and gain ranges. Also try lower settings down to 10 dBm and 0 dBi, and keep existing values available except negative fitted gain. Clear to require the listed steps for every adjustable radio setting.").changed();
                    if !s.allow_exceptions {
                        ui.small("Only listed radio values can be fitted. Watch for heights pushed to the search limits.");
                    }
                }
                if matches!(s.radio_fit, RadioFit::Power | RadioFit::PowerAndGain) {
                    solver_settings_changed |= solver_range(ui, "Transmit power (dBm)", &mut s.power);
                }
                if matches!(s.radio_fit, RadioFit::Gain | RadioFit::PowerAndGain) {
                    solver_settings_changed |= solver_range(ui, "Antenna gain (dBi)", &mut s.gain);
                }
                solver_settings_changed |= ui.checkbox(&mut s.validate_fit, "Validate on withheld paths").on_hover_text("Repeat the fit five times while leaving out different station pairs. Both directions of a pair stay together. Shows prediction error, receiver and attenuation comparisons, and how consistently the fits choose each proposed height. Validation takes extra time.").changed();
                ui.horizontal(|ui| { ui.label("Maximum passes"); solver_settings_changed |= ui.add(crate::app::ui::drag_value(&mut s.passes).range(1..=20)).on_hover_text("How many times to revisit every site's candidate settings. More passes can improve the fit but take longer; the search stops sooner when no site improves. Changing this cancels an active search and clears its proposal.").changed(); });
                let roof_scenario_active = s.provisional_roof_m.is_some();
                let joint_fit = s.radio_fit == RadioFit::PowerAndGain;
                if ui.add_enabled(self.waev_comparison.dataset.is_some() && self.waev_comparison.rx.is_none() && self.waev_calculation_blocker().is_none(), egui::Button::new("Solve network settings")).on_hover_text("Search the specified heights and adjustable radio settings using measured paths between matched sites. Runs in the background and reads cached terrain and enabled surface data.").on_disabled_hover_text(unavailable_reason).clicked() { solve = true; }
                if let Some(progress) = &self.waev_comparison.solver_progress { ui.label(format!("Checked {} candidate paths…", progress.load(Ordering::Relaxed))).on_hover_text("Paths checked so far, including ones with unavailable inputs. The total depends on the search and is not known in advance."); }
                if let Some((progress, total)) = &self.waev_comparison.prepare_progress { ui.label(format!("Prepared {} of {total} measured paths…", progress.load(Ordering::Relaxed).min(*total))).on_hover_text("Paths whose terrain, land-cover and surface data have been downloaded and prepared so far. Paths that need large downloads take longer."); }
                if let Some(links) = &self.waev_comparison.unavailable_links {
                    let preparable = links.iter().filter(|link| link.preparable).count();
                    ui.colored_label(egui::Color32::YELLOW, format!("{} measured direction(s) were excluded from the fit.", links.len()));
                    ui.horizontal(|ui| {
                        if ui.add_enabled(preparable > 0 && self.waev_comparison.rx.is_none() && self.waev_calculation_blocker().is_none(), egui::Button::new(format!("Prepare measured paths ({preparable})"))).on_hover_text("Download and prepare terrain, land-cover and surface data for the excluded paths that are missing data, then solve again to include them. Runs in the background and may download large files; paths that cannot be modeled are skipped.").on_disabled_hover_text(if preparable == 0 { "None of the excluded paths can be fixed by preparing data; see each reason below." } else { unavailable_reason }).clicked() { prepare_paths = true; }
                    });
                    egui::CollapsingHeader::new("Excluded measured links").show(ui, |ui| {
                        ui.label("Each direction lists why it was excluded. Prepare measured paths can help where the model needs more terrain or surface data.");
                        let rows = page(ui, egui::Id::new("waev_solver_unavailable_page"), links.len());
                        for link in &links[rows] { ui.label(format!("{} → {}: {}.", link.source, link.target, link.reason)); }
                    }).header_response.on_hover_text("Show measured directions omitted because RidgeCast could not make a complete prediction, with the reason for each. The fitted error covers only the included directions.");
                }
                if let Some(proposal) = &self.waev_comparison.solver_result {
                    ui.label(format!("{} of {} sites with proposed changes · {} directions · {} passes · mean absolute error {:.1} → {:.1} dB", proposal.changed_sites, proposal.sites.len(), proposal.observations, proposal.passes, proposal.initial_mean_absolute_error_db, proposal.mean_absolute_error_db));
                    ui.label("Error compares current and proposed settings on the same measurements used for fitting.");
                    if joint_fit && proposal.outgoing_only_sites > 0 {
                        ui.colored_label(egui::Color32::YELLOW, format!("{} sites have outgoing readings only. Several power and gain combinations can fit equally well.", proposal.outgoing_only_sites));
                    }
                    if proposal.screened_observations > 0 {
                        ui.label(format!("{} observed directions exceeded the free-space budget.", proposal.screened_observations));
                    }
                    if proposal.upper_height_sites > 0 {
                        ui.label(format!("{} proposed sites reached the highest searched mounting height.", proposal.upper_height_sites));
                    }
                    if proposal.lower_height_sites > 0 {
                        ui.label(format!("{} proposed sites reached the lowest searched mounting height.", proposal.lower_height_sites));
                    }
                    if proposal.provisional_roof_sites > 0 {
                        ui.label(format!("{} sites use the provisional roof assumption.", proposal.provisional_roof_sites)).on_hover_text("These heights use the assumed mast and the modeled local surface. The estimate depends on the roof assumption and the local terrain or surface data.");
                    } else if roof_scenario_active {
                        ui.label("No measured sites qualified for the provisional roof assumption.");
                    }
                    if let Some(terrain_only) = proposal.terrain_only_baseline_mae_db {
                        ui.label(format!("Current settings with terrain alone: {terrain_only:.1} dB mean absolute error on the same directions.")).on_hover_text("This comparison removes the modeled clutter attenuation and keeps the current physical antenna heights. The proposal uses the active propagation model. A lower terrain-only error points to possible discrepancies in surface heights, clutter, or antenna placement.");
                    }
                    if let Some(validation) = &proposal.validation {
                        match validation {
                            Ok(report) => {
                                ui.label(format!("Withheld paths · {} directions · mean absolute error {:.1} → {:.1} dB", report.directions, report.current_mae_db, report.fitted_mae_db));
                                if report.fitted_mae_db > report.current_mae_db {
                                    ui.colored_label(egui::Color32::YELLOW, "The fitted settings predicted withheld paths less accurately. Check the proposed changes before applying.");
                                }
                                if let Some(error) = report.receiver_adjusted_mae_db {
                                    ui.label(format!("With receiver residual estimates · {error:.1} dB mean absolute error")).on_hover_text("Estimates a correction from a receiver's other measured links. This score describes Waev observations at receivers with enough training data. Network settings use the physical fit.");
                                }
                                if let Some(error) = report.attenuation_mae_db {
                                    ui.label(format!("With estimated terrain and clutter factors at current radio settings · {error:.1} dB mean absolute error")).on_hover_text("Tests shared loss factors against withheld detected links, keeping the current antenna heights and equipment fixed. This comparison can flag a mismatch in propagation assumptions. Network calculations continue to use your selected model.");
                                }
                            }
                            Err(reason) => { ui.label(reason); }
                        }
                    }
                    let blocked = if !self.can_edit_shared_nodes() {
                        Some("Open an editable network to apply the proposal.")
                    } else if self.waev_comparison.rx.is_some() || self.waev_calculation_blocker().is_some() {
                        Some(unavailable_reason)
                    } else {None};
                    apply = self.waev_comparison.overrides.show(ui, proposal, self.unit_system, blocked);
                }
            }
          });
        });
        if !open {
            self.waev_comparison.open = false;
            self.waev_comparison.cancel();
        }
        if cancel {
            self.waev_comparison.cancel();
            self.waev_comparison.status = "Canceled.".into();
        }
        let mut accept_radius = None;
        if let Some(action) = match_action {
            accept_radius = self.waev_comparison.change_match(action);
            run = true;
        }
        if load {
            self.waev_load(&ctx);
        }
        if fit_stations
            && let Some((w, e, s, n)) = self
                .waev_comparison
                .dataset
                .as_ref()
                .and_then(|d| d.map_bounds())
        {
            self.waev_comparison.show_map_stations = true;
            self.set_map_dimension(super::ui::map_3d::MapDimension::TwoD, &ctx);
            self.fit_bounds(w, e, s, n);
        }
        if show_selected_station
            && let Some((lat, lon)) = self
                .waev_comparison
                .selected
                .as_ref()
                .and_then(|id| self.waev_comparison.dataset.as_ref()?.station_position(id))
        {
            self.waev_comparison.show_map_stations = true;
            self.set_map_dimension(super::ui::map_3d::MapDimension::TwoD, &ctx);
            self.apply_map_view(super::ui::map_3d::MapViewCommand::Center {
                position: walkers::Position::new(lon, lat),
                zoom: Some(self.map_manager.memory.zoom().max(11.0)),
            });
        }
        if add_stations {
            self.start_waev_node_conversion(&ctx, None);
        }
        if add_selected_station && let Some(id) = self.waev_comparison.selected.clone() {
            self.start_waev_node_conversion(&ctx, Some(id));
        }
        if run {
            self.waev_compare(&ctx, accept_radius);
        }
        if solver_settings_changed {
            self.waev_comparison.solver_settings_changed();
        }
        if solve {
            self.start_waev_solver(&ctx);
        }
        if apply && !solver_settings_changed {
            self.apply_waev_proposal(&ctx);
        }
        if prepare_paths && !solver_settings_changed {
            self.start_waev_path_preparation(&ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fresh_network_keeps_waev_worker_with_no_link_graph() {
        let stamp = Stamp {
            epoch: 1,
            revision: 0,
            topology: 0,
            links: None,
            noise_identity: 0,
            frequency_bits: 910.525f64.to_bits(),
        };
        assert!(!waev_job_expired(Some(&stamp), &stamp));
        let mut changed = stamp.clone();
        changed.topology += 1;
        assert!(waev_job_expired(Some(&stamp), &changed));
    }

    #[test]
    #[ignore = "set WAEV_DATASET to a permitted recording and WAEV_TERRAIN_CACHE to matching offline terrain"]
    fn waev_offline_benchmark() {
        use crate::engine::terrain::{TerrainManager, TerrainManagerConfig};
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let (_scratch, input, _, land_cover) = crate::link_eval::preparation_tests::fixture();
        let dir = std::env::var_os("WAEV_TERRAIN_CACHE").expect("set WAEV_TERRAIN_CACHE");
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(dir.into()),
            TerrainManagerConfig {
                enable_glo30: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let path =
            std::path::PathBuf::from(std::env::var_os("WAEV_DATASET").expect("set WAEV_DATASET"));
        let data = Arc::new(Dataset::load(&path, &cancel).unwrap());
        let mut mesh = prepare_waev_nodes(
            crate::graph::routing::MeshNetwork::new(),
            data.map_stations(),
            &HashMap::new(),
            None,
            &cancel,
        )
        .unwrap()
        .mesh;
        mesh.frequency_mhz = 910.525;
        let proposal = waev_solver::solve(
            SolverInputs {
                mesh: mesh.graph_edit_snapshot(),
                dataset: data,
                mappings: HashMap::new(),
                terrain,
                land_cover,
                land_cover_config: input.land_cover,
                propagation: input.propagation,
                settings: SolverSettings::default(),
            },
            &cancel,
            &AtomicUsize::new(0),
        )
        .map_err(|e| e.message)
        .unwrap();
        let report = proposal.validation.as_ref().unwrap().as_ref().unwrap();
        println!(
            "{} sites, {} usable directions, {} excluded. Mean absolute error in dB, current {:.4}, fitted {:.4}, withheld {:.4}",
            proposal.sites.len(),
            proposal.observations,
            proposal.unavailable_links.len(),
            proposal.initial_mean_absolute_error_db,
            proposal.mean_absolute_error_db,
            report.fitted_mae_db
        );
        assert_eq!(proposal.observations, report.directions);
        assert!((report.current_mae_db - proposal.initial_mean_absolute_error_db).abs() < 1e-8);
        for site in &proposal.sites {
            assert!(site.peers > 0);
            if site.outgoing == 0 {
                assert_eq!(
                    site.candidate.tx_dbm,
                    mesh.resolve_node(site.id).unwrap().tx_power_dbm
                );
            }
        }
        let edits = prepare_waev_edits(
            mesh.graph_edit_snapshot(),
            &proposal,
            &Overrides::default(),
            &cancel,
        )
        .unwrap();
        assert_eq!(edits.changes.len(), proposal.sites.len());
        let mut spans = Vec::new();
        let mut typical = Vec::new();
        let mut comparable = Vec::new();
        for site in &proposal.sites {
            let node = edits.mesh.get_node(site.id).unwrap();
            assert_eq!(node.antenna_height_agl, Some(site.candidate.height_m));
            assert_eq!(
                node.antenna_height_reference,
                Some(site.candidate.height_reference)
            );
            assert_eq!(
                node.tx_power_dbm,
                (site.outgoing > 0).then_some(site.candidate.tx_dbm)
            );
            assert_eq!(node.antenna_gain_dbi, Some(site.candidate.gain_dbi));
            assert!(site.candidate.gain_dbi >= 0.0);
            if site.peers >= 3
                && let Some(h) = site.fit.heights
            {
                spans.push(h.high_m - h.low_m);
                if let Some(preferred) = site.fit.preferred_heights {
                    assert!(preferred.count <= h.count);
                    assert!(preferred.low_m >= h.low_m && preferred.high_m <= h.high_m);
                    typical.push(preferred.high_m - preferred.low_m);
                    comparable.push(h.high_m - h.low_m);
                }
            }
        }
        spans.sort_by(f64::total_cmp);
        if !spans.is_empty() {
            println!(
                "{} sites with at least three peers and a height sweep, median span {:.2} m, {} sites at minimum height, {} outside preferred radio ranges",
                spans.len(),
                spans[(spans.len() - 1) / 2].midpoint(spans[spans.len() / 2]),
                proposal.lower_height_sites,
                proposal
                    .sites
                    .iter()
                    .filter(|s| s.fit.outside_preference)
                    .count()
            );
        }
        if !typical.is_empty() {
            let median = |values: &mut [f64]| {
                values.sort_by(f64::total_cmp);
                values[(values.len() - 1) / 2].midpoint(values[values.len() / 2])
            };
            println!(
                "{} of those sites have in-band heights. On these sites median span {:.2} m with exceptions, {:.2} m in band",
                typical.len(),
                median(&mut comparable),
                median(&mut typical)
            );
        }
        verify_waev_history(mesh, edits);
        assert!(proposal.mean_absolute_error_db <= proposal.initial_mean_absolute_error_db);
    }

    #[test]
    fn synthetic_stations_convert_to_distinct_nodes_with_ids() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/waev-directional.json");
        let cancel = AtomicBool::new(false);
        let data = Dataset::load(&path, &cancel).unwrap();
        let staged = prepare_waev_nodes(
            crate::graph::routing::MeshNetwork::new().graph_edit_snapshot(),
            data.map_stations(),
            &HashMap::new(),
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(staged.nodes.len(), 2);
        let ids: std::collections::HashSet<_> = staged.nodes.iter().map(|node| node.id).collect();
        assert_eq!(ids.len(), 2);
        assert!(staged.nodes.iter().any(|node| {
            node.attributes
                .get("waev_id")
                .is_some_and(|id| id == "000000000000000A")
                && node
                    .attributes
                    .get("waev_role")
                    .is_some_and(|role| role == "observer")
        }));
    }

    #[test]
    fn waev_node_conversion_preserves_identity_and_avoids_known_matches() {
        use crate::analysis::waev::MapStation;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        let mut existing = crate::graph::models::NodeProfile {
            id: 1,
            enabled: false,
            ..Default::default()
        };
        existing
            .attributes
            .insert("waev_id".into(), "AAAAAAAAAAAAAAAA".into());
        mesh.add_node(existing);
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            ..Default::default()
        });
        let stations = vec![
            MapStation {
                id: "AAAAAAAAAAAAAAAA".into(),
                role: "repeater".into(),
                lat: 47.0,
                lon: -122.0,
            },
            MapStation {
                id: "BBBBBBBBBBBBBBBB".into(),
                role: "observer".into(),
                lat: 47.1,
                lon: -122.1,
            },
            MapStation {
                id: "CCCCCCCCCCCCCCCC".into(),
                role: "sensor".into(),
                lat: 47.2,
                lon: -122.2,
            },
        ];
        let mappings = HashMap::from([("BBBBBBBBBBBBBBBB".to_owned(), 2)]);
        let staged = prepare_waev_nodes(
            mesh.graph_edit_snapshot(),
            &stations,
            &mappings,
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(staged.nodes.len(), 1);
        assert_eq!(
            staged.nodes[0]
                .attributes
                .get("waev_id")
                .map(String::as_str),
            Some("CCCCCCCCCCCCCCCC")
        );
        assert_eq!(
            staged.nodes[0]
                .attributes
                .get("waev_role")
                .map(String::as_str),
            Some("sensor")
        );
        assert_eq!(staged.nodes[0].lat, 47.2);
        let selected = prepare_waev_nodes(
            crate::graph::routing::MeshNetwork::new().graph_edit_snapshot(),
            &stations,
            &HashMap::new(),
            Some("BBBBBBBBBBBBBBBB"),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(selected.nodes.len(), 1);
        assert_eq!(selected.nodes[0].attributes["waev_id"], "BBBBBBBBBBBBBBBB");
        assert!(
            prepare_waev_nodes(
                crate::graph::routing::MeshNetwork::new().graph_edit_snapshot(),
                &stations,
                &HashMap::new(),
                None,
                &AtomicBool::new(true),
            )
            .is_err()
        );
    }

    #[test]
    fn edit_publication_requires_unchanged_network_and_permission() {
        let expected = Stamp {
            epoch: 1,
            revision: 2,
            topology: 3,
            links: Some("key".into()),
            noise_identity: 4,
            frequency_bits: 5,
        };
        assert!(may_publish_waev_edits(
            true,
            false,
            Some(&expected),
            &expected
        ));
        let mut changed = expected.clone();
        changed.topology += 1;
        assert!(!may_publish_waev_edits(
            true,
            false,
            Some(&expected),
            &changed
        ));
        assert!(!may_publish_waev_edits(
            false,
            false,
            Some(&expected),
            &expected
        ));
        assert!(!may_publish_waev_edits(
            true,
            true,
            Some(&expected),
            &expected
        ));
        assert!(!may_publish_waev_edits(true, false, None, &expected));
    }

    #[test]
    fn changing_solver_settings_cancels_pending_apply() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        let mut state = WaevState {
            applying: true,
            cancel: Some(cancel.clone()),
            rx: Some(rx),
            ..Default::default()
        };
        state.solver_settings_changed();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!state.applying);
        assert!(state.rx.is_none());
    }

    fn verify_waev_history(mut mesh: crate::graph::routing::MeshNetwork, edits: PreparedWaevEdits) {
        use crate::app::actions::apply_edited_nodes;
        mesh.adopt_prepared_graph(edits.mesh);
        for (_, after) in &edits.changes {
            assert_eq!(mesh.get_node(after.id), Some(after));
            let saved = serde_json::to_vec(after).unwrap();
            let loaded: crate::graph::models::NodeProfile = serde_json::from_slice(&saved).unwrap();
            assert_eq!(
                loaded.antenna_height_reference,
                after.antenna_height_reference
            );
            assert_eq!(loaded.antenna_height_agl, after.antenna_height_agl);
            assert_eq!(loaded.antenna_gain_dbi, after.antenna_gain_dbi);
            assert_eq!(loaded.tx_power_dbm, after.tx_power_dbm);
        }
        apply_edited_nodes(&mut mesh, &edits.changes, false);
        for (before, _) in &edits.changes {
            assert_eq!(mesh.get_node(before.id), Some(before));
        }
        apply_edited_nodes(&mut mesh, &edits.changes, true);
        for (_, after) in &edits.changes {
            assert_eq!(mesh.get_node(after.id), Some(after));
        }
    }

    fn receiver_proposal() -> Proposal {
        Proposal {
            unavailable_links: Vec::new(),
            sites: vec![waev_solver::ProposedSite {
                fit: waev_solver::SiteFit {
                    gain_fitted: true,
                    ..Default::default()
                },
                id: 1,
                name: "receiver".into(),
                changed: true,
                peers: 1,
                incoming: 1,
                outgoing: 0,
                height_agreement: None,
                provisional_roof: false,
                candidate: waev_solver::Candidate {
                    height_m: 5.0,
                    height_reference: Default::default(),
                    tx_dbm: 17.0,
                    gain_dbi: 4.0,
                },
            }],
            changed_sites: 1,
            outgoing_only_sites: 0,
            observations: 1,
            screened_observations: 0,
            provisional_roof_sites: 0,
            lower_height_sites: 0,
            upper_height_sites: 0,
            mean_absolute_error_db: 1.0,
            initial_mean_absolute_error_db: 2.0,
            terrain_only_baseline_mae_db: None,
            validation: None,
            passes: 1,
        }
    }

    fn click_control(
        ctx: &egui::Context,
        label: &str,
        mut show: impl FnMut(&mut egui::Ui) -> bool,
    ) -> bool {
        use crate::app::test_frame::RunTestFrame;
        let mut frame = |events| {
            let mut apply = false;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1100., 800.),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| apply = show(ui),
            );
            (output, apply)
        };
        frame(vec![]);
        let output = frame(vec![]).0;
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.text().contains(label) => {
                    let center = text.pos + text.galley.size() * 0.5;
                    shape.clip_rect.contains(center).then_some(center)
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("unreachable control {label}"));
        let mut apply = false;
        for pressed in [true, false] {
            apply |= frame(vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ])
            .1;
        }
        apply
    }

    #[test]
    fn close_pair_review_applies_only_eligible_stations_and_bulk_import_holds_neighbors() {
        use crate::analysis::waev::{MapStation, MatchStatus};
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        let mut stations = Vec::new();
        for (i, offset) in [0., 0.0002, 0., 0.].into_iter().enumerate() {
            let lat = 47.0 + i as f64 * 0.01;
            stations.push(MapStation {
                id: format!("{i:016X}"),
                role: "repeater".into(),
                lat,
                lon: -122.0,
            });
            if i < 3 {
                mesh.add_node(crate::graph::models::NodeProfile {
                    id: i as NodeId + 1,
                    name: format!("Site {i}"),
                    lat: lat + offset,
                    lon: -122.0,
                    ..Default::default()
                });
            }
            if i == 2 {
                mesh.add_node(crate::graph::models::NodeProfile {
                    id: 4,
                    lat,
                    lon: -122.0,
                    ..Default::default()
                });
            }
        }
        let cancel = AtomicBool::new(false);
        let mut mappings = HashMap::new();
        let rows = waev::station_matches(&stations, &mesh, &mappings, &cancel).unwrap();
        let lists = MatchLists::new(&rows);
        let mut view = MatchView::default();
        let mut selected = None;
        let ctx = egui::Context::default();
        let mut click = |label: &str| {
            click_control(&ctx, label, |ui| {
                if let Some(matching::MatchAction::Accept(radius)) =
                    view.show(ui, &lists, &rows, &mut selected, &[], false)
                {
                    matching::accept_pairs(&mut mappings, &rows, radius);
                    true
                } else {
                    false
                }
            })
        };
        assert!(!click("Close pairs (1)"));
        assert!(click("Accept close pairs (1)"));
        assert_eq!(mappings, HashMap::from([(stations[0].id.clone(), 1)]));
        let pairs = waev::station_matches(&stations, &mesh, &mappings, &cancel).unwrap();
        assert_eq!(pairs[0].status, MatchStatus::Manual);
        assert_eq!(pairs[0].node_id, Some(1));
        matching::accept_pairs(&mut mappings, &rows, 100.);
        assert_eq!(mappings.len(), 2);
        assert_eq!(mappings[&stations[1].id], 2);

        let mut state = WaevState::default();
        state.mappings.insert("old mapping".into(), 8);
        let old = state.mappings.clone();
        state.publish_batch(mappings.clone());
        assert!(click_control(&ctx, "Undo last batch", |ui| {
            if let Some(action) = state.match_view.show(
                ui,
                &lists,
                &rows,
                &mut selected,
                &[],
                state.before_batch.is_some(),
            ) {
                state.change_match(action);
                true
            } else {
                false
            }
        }));
        assert_eq!(state.mappings, old);
        assert!(state.before_batch.is_none());

        let bulk = prepare_waev_nodes(
            mesh.graph_edit_snapshot(),
            &stations,
            &HashMap::new(),
            None,
            &cancel,
        )
        .unwrap();
        assert_eq!(bulk.nodes.len(), 1);
        assert_eq!(bulk.held, 3);
        assert_eq!(bulk.nodes[0].attributes["waev_id"], stations[3].id);
        let single = prepare_waev_nodes(
            mesh.graph_edit_snapshot(),
            &stations,
            &mappings,
            Some(&stations[2].id),
            &cancel,
        )
        .unwrap();
        assert_eq!(single.nodes.len(), 1);
        assert_eq!(single.nodes[0].attributes["waev_id"], stations[2].id);
    }

    #[test]
    fn selecting_one_matching_site_pins_its_inherited_settings_as_an_undoable_edit() {
        use crate::app::units::UnitSystem;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        for id in [1, 2] {
            mesh.add_node(crate::graph::models::NodeProfile {
                id,
                ..Default::default()
            });
        }
        let mut proposal = receiver_proposal();
        proposal.sites[0].id = 2;
        let mut matching = receiver_proposal().sites.remove(0);
        matching.outgoing = 1;
        matching.fit.power_fitted = true;
        matching.changed = false;
        let candidate = waev_solver::Candidate::from(&mesh.resolve_node(1).unwrap());
        matching.candidate = candidate;
        proposal.sites.push(matching);
        let mut overrides = Overrides::default();
        let ctx = egui::Context::default();
        let mut click = |label: &str| {
            click_control(&ctx, label, |ui| {
                overrides.show(ui, &proposal, UnitSystem::Metric, None)
            })
        };
        assert!(!click("Clear selection"));
        assert!(!click("Apply as node overrides (0)"));
        assert!(!click("(node 1)"));
        assert!(click("Apply as node overrides (1)"));
        let prepared = prepare_waev_edits(
            mesh.graph_edit_snapshot(),
            &proposal,
            &overrides,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(prepared.changes.len(), 1);
        assert_eq!(prepared.mesh.get_node(2), mesh.get_node(2));
        let node = prepared.mesh.get_node(1).unwrap();
        assert_eq!(node.antenna_height_agl, Some(candidate.height_m));
        assert_eq!(
            node.antenna_height_reference,
            Some(candidate.height_reference)
        );
        assert_eq!(node.antenna_gain_dbi, Some(candidate.gain_dbi));
        assert_eq!(node.tx_power_dbm, Some(candidate.tx_dbm));
        overrides.pin = false;
        assert!(!overrides.includes(&proposal.sites[1]));
        verify_waev_history(mesh, prepared);
    }

    #[test]
    fn proposal_preparation_leaves_live_graph_untouched_and_honors_cancel() {
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            tx_power_dbm: Some(17.0),
            ..Default::default()
        });
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            ..Default::default()
        });
        mesh.add_link(crate::graph::models::DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 5.0,
            rsl_dbm: -95.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let proposal = receiver_proposal();
        assert!(
            prepare_waev_edits(
                mesh.graph_edit_snapshot(),
                &proposal,
                &Overrides::default(),
                &AtomicBool::new(true)
            )
            .is_none()
        );
        let staged = prepare_waev_edits(
            mesh.graph_edit_snapshot(),
            &proposal,
            &Overrides::default(),
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(mesh.get_node(1).unwrap().antenna_gain_dbi, None);
        assert_eq!(mesh.links().count(), 1);
        assert_eq!(staged.mesh.links().count(), 0);
        assert_eq!(staged.mesh.get_node(1).unwrap().antenna_gain_dbi, Some(4.0));
        assert_eq!(staged.mesh.get_node(1).unwrap().tx_power_dbm, Some(17.0));
        assert_eq!(staged.changes.len(), 1);
        verify_waev_history(mesh, staged);
    }

    #[test]
    fn document_reset_cancels_pending_work_and_clears_session_mappings() {
        let cancel = Arc::new(AtomicBool::new(false));
        let (_tx, rx) = mpsc::channel();
        let mut state = WaevState {
            open: true,
            cancel: Some(cancel.clone()),
            rx: Some(rx),
            ..Default::default()
        };
        state.mappings.insert("0123456789ABCDEF".into(), 42);
        state.reset();
        assert!(cancel.load(Ordering::Relaxed));
        assert!(!state.open);
        assert!(state.rx.is_none());
        assert!(state.mappings.is_empty());
    }

    #[test]
    fn receiver_only_proposal_preserves_authored_or_inherited_tx_power() {
        for tx in [None, Some(17.0)] {
            let node = crate::graph::models::NodeProfile {
                id: 1,
                tx_power_dbm: tx,
                ..Default::default()
            };
            let resolved = node.resolve(None);
            let site = waev_solver::ProposedSite {
                fit: waev_solver::SiteFit {
                    gain_fitted: true,
                    ..Default::default()
                },
                id: 1,
                name: "receiver".into(),
                changed: true,
                peers: 1,
                incoming: 1,
                outgoing: 0,
                height_agreement: None,
                provisional_roof: false,
                candidate: waev_solver::Candidate {
                    gain_dbi: 4.0,
                    ..waev_solver::Candidate::from(&resolved)
                },
            };
            for pin in [true, false] {
                let applied = node_with_waev_proposal(&node, &resolved, &site, pin);
                assert_eq!(applied.tx_power_dbm, tx);
                assert_eq!(applied.antenna_gain_dbi, Some(4.0));
            }
        }
    }

    #[test]
    fn unchanged_effective_values_preserve_inherited_and_explicit_settings() {
        use crate::graph::models::{HeightReference, NodeProfile, SystemProfile};
        let system = SystemProfile::default();
        let inherited = NodeProfile::default();
        let resolved = inherited.resolve(Some(&system));
        let mut site = waev_solver::ProposedSite {
            fit: waev_solver::SiteFit {
                gain_fitted: true,
                ..Default::default()
            },
            id: inherited.id,
            name: "test".into(),
            changed: false,
            peers: 1,
            incoming: 1,
            outgoing: 1,
            height_agreement: None,
            provisional_roof: false,
            candidate: waev_solver::Candidate::from(&resolved),
        };
        assert_eq!(
            node_with_waev_proposal(&inherited, &resolved, &site, false),
            inherited
        );
        let explicit = NodeProfile {
            antenna_height_agl: Some(resolved.antenna_height_agl),
            antenna_height_reference: Some(HeightReference::Ground),
            tx_power_dbm: Some(resolved.tx_power_dbm),
            antenna_gain_dbi: Some(resolved.antenna_gain_dbi),
            ..Default::default()
        };
        assert_eq!(
            node_with_waev_proposal(&explicit, &explicit.resolve(Some(&system)), &site, false),
            explicit
        );
        let surface = NodeProfile {
            antenna_height_reference: Some(HeightReference::Surface),
            ..inherited
        };
        let converted =
            node_with_waev_proposal(&surface, &surface.resolve(Some(&system)), &site, false);
        assert_eq!(
            converted.antenna_height_reference,
            Some(HeightReference::Ground)
        );
        assert_eq!(converted.antenna_height_agl, surface.antenna_height_agl);

        let resolved_surface = surface.resolve(Some(&system));
        site.candidate = waev_solver::Candidate {
            gain_dbi: 4.0,
            ..waev_solver::Candidate::from(&resolved_surface)
        };
        let retained = node_with_waev_proposal(&surface, &resolved_surface, &site, false);
        assert_eq!(
            retained.antenna_height_reference,
            Some(HeightReference::Surface)
        );
        assert_eq!(retained.antenna_height_agl, surface.antenna_height_agl);
    }
}
