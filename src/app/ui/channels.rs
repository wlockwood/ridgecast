//! Radio editing and worker-owned channel planning.
use super::{drag_value, repeaters, window_layout};
use crate::{
    analysis::{
        channels::{Plan, Pool, SubBand, plan},
        jobs::CancellationToken,
    },
    app::{NetworkCommand, RidgeCastApp},
    graph::{
        models::{NodeId, NodeProfile},
        radio::MAX_SITE_RADIOS,
        repeater::Access,
        routing::MeshNetwork,
    },
};
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub(super) fn radio_options(ui: &mut egui::Ui, n: &mut NodeProfile) -> bool {
    let radio = &mut n.radio;
    let mut add = false;
    ui.horizontal_wrapped(|ui| {
        if let Some(site) = radio.site {
            ui.strong(format!("Site {site} • radio #{}", n.id));
        }
        add = ui.button("Add radio here")
            .on_hover_text("Copy this radio. Both move together and have separate systems, antennas and channels.")
            .clicked();
        if radio.site.is_some() && ui.button("Detach")
            .on_hover_text("Make this radio an independent site at the current coordinates.")
            .clicked()
        {
            radio.site = None;
        }
    });
    ui.horizontal_wrapped(|ui| {
        ui.checkbox(&mut radio.follow_peer, "Follow peer")
            .on_hover_text("Tune to one fixed peer at a time. Two followers meet on the network frequency. Coverage uses the home channel.");
        ui.checkbox(&mut radio.locked, "Lock assignment")
            .on_hover_text("Keep this channel and tone fixed when planning.");
    });
    let mut local = radio.access.is_some();
    if ui
        .checkbox(&mut local, "Simplex access")
        .on_hover_text(
            "Set a squelch tone or code. A repeater record supplies its own access method.",
        )
        .changed()
    {
        radio.access = local.then_some(Access::Open);
    }
    if let Some(access) = &mut radio.access {
        egui::Grid::new("simplex_access").show(ui, |ui| repeaters::access_fields(ui, access));
    }
    add
}

pub(super) fn mhz_field(ui: &mut egui::Ui, hz: &mut u64, help: &str) {
    let mut value = *hz as f64 / 1e6;
    let previous = value;
    ui.add(super::mhz_input(&mut value).range(20.0..=6_000.0))
        .on_hover_text(help);
    if value != previous {
        *hz = (value * 1e6).round() as u64;
    }
}

type Stamp = (u64, u64, u64);
struct Preview {
    stamp: Stamp,
    plan: Plan,
    graph: MeshNetwork,
}
struct Job {
    rx: Receiver<Result<Preview, String>>,
    cancel: CancellationToken,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(crate) struct Planner {
    pub(crate) open: bool,
    pool: Option<Pool>,
    job: Option<Job>,
    preview: Option<Preview>,
    message: String,
}

impl Planner {
    fn invalidate(&mut self) {
        if let Some(j) = &self.job {
            j.cancel.cancel();
        }
        self.preview = None;
    }
    fn poll(&mut self) {
        let Some(job) = &self.job else {
            return;
        };
        let result = job.rx.try_recv();
        if matches!(result, Err(TryRecvError::Empty)) {
            return;
        }
        let canceled = job.cancel.is_canceled();
        self.job = None;
        if canceled {
            self.message = "Preview canceled.".into();
            return;
        }
        match result {
            Ok(Ok(p)) => self.preview = Some(p),
            Ok(Err(e)) => self.message = e,
            Err(_) => self.message = "The channel worker stopped.".into(),
        }
    }
    fn start(&mut self, mut graph: MeshNetwork, stamp: Stamp, ctx: egui::Context) {
        let Some(pool) = self.pool.clone() else {
            return;
        };
        self.preview = None;
        self.message.clear();
        let (tx, rx) = mpsc::sync_channel(1);
        let token = CancellationToken::new();
        let cancel = token.clone();
        match std::thread::Builder::new()
            .name("channel-planner".into())
            .spawn(move || {
                let result = plan(&graph, &pool, &token).and_then(|plan| {
                    plan.apply(&mut graph)?;
                    Ok(Preview { stamp, plan, graph })
                });
                let _ = tx.send(result);
                ctx.request_repaint();
            }) {
            Ok(_) => self.job = Some(Job { rx, cancel }),
            Err(e) => self.message = e.to_string(),
        }
    }
}

fn pool_editor(ui: &mut egui::Ui, pool: &mut Pool) -> bool {
    let mut changed = false;
    ui.label("Allowed channels in MHz • use only authorized frequencies");
    let mut remove = None;
    for (i, band) in pool.sub_bands.iter_mut().enumerate() {
        ui.push_id(i, |ui| {
            ui.horizontal_wrapped(|ui| {
                let old = (band.start_hz, band.end_hz);
                mhz_field(
                    ui,
                    &mut band.start_hz,
                    "Lowest allowed center frequency in MHz.",
                );
                ui.label("to");
                mhz_field(
                    ui,
                    &mut band.end_hz,
                    "Highest allowed center in MHz. Use the same value for one channel.",
                );
                changed |= old != (band.start_hz, band.end_hz);
                ui.label("step Hz");
                changed |= ui
                    .add(drag_value(&mut band.step_hz).range(1..=1_000_000_000))
                    .on_hover_text("Spacing in Hz between allowed channels.")
                    .changed();
                if ui
                    .button("Remove")
                    .on_hover_text("Remove this sub-band from the pool.")
                    .clicked()
                {
                    remove = Some(i);
                }
            })
        });
    }
    if let Some(i) = remove {
        pool.sub_bands.remove(i);
        changed = true;
    }
    ui.horizontal_wrapped(|ui| {
        if pool.sub_bands.len() < 32
            && ui
                .button("Add sub-band")
                .on_hover_text("Add a single channel or a regularly spaced range.")
                .clicked()
        {
            let hz = pool.sub_bands.last().map_or(915_000_000, |b| {
                b.end_hz.saturating_add(b.step_hz).min(6_000_000_000)
            });
            pool.sub_bands.push(SubBand {
                start_hz: hz,
                end_hz: hz,
                step_hz: 25_000,
            });
            changed = true;
        }
        ui.label("Adjacent Hz");
        changed |= ui
            .add(drag_value(&mut pool.adjacent_hz).range(0..=1_000_000_000))
            .on_hover_text("Penalize unequal carriers separated by at most this many Hz.")
            .changed();
        ui.label("Radius km");
        changed |= ui
            .add(drag_value(&mut pool.radius_km).range(0.0..=2000.))
            .on_hover_text("Also check pairs inside this distance, even without a solved link.")
            .changed();
    });
    ui.label("Tone pool • empty preserves existing access");
    let mut remove = None;
    for (i, tone) in pool.tones.iter_mut().enumerate() {
        ui.horizontal(|ui| {
            let old = *tone;
            egui::Grid::new(("tone", i)).show(ui, |ui| repeaters::access_fields(ui, tone));
            changed |= old != *tone;
            if ui
                .button("Remove")
                .on_hover_text("Remove this tone or code from the pool.")
                .clicked()
            {
                remove = Some(i);
            }
        });
    }
    if let Some(i) = remove {
        pool.tones.remove(i);
        changed = true;
    }
    if pool.tones.len()<64&&ui.button("Add tone").on_hover_text("Offer an access method such as CTCSS or DCS. Different tones still share the same RF spectrum.").clicked(){
        pool.tones.push(Access::Ctcss(885));
        changed=true;
    }
    changed
}

fn preview_table(ui: &mut egui::Ui, plan: &Plan) {
    let (b, a) = (plan.before, plan.after);
    ui.strong(format!(
        "Co-channel {} → {}   Adjacent {} → {}   Shared access {} → {}",
        b.co_channel, a.co_channel, b.adjacent, a.adjacent, b.tone_clashes, a.tone_clashes
    ));
    ui.label(format!(
        "Weighted cost {} → {} • {} edits",
        b.weighted_cost,
        a.weighted_cost,
        plan.edits.len()
    ));
    egui::ScrollArea::vertical().max_height(230.).show_rows(
        ui,
        ui.text_style_height(&egui::TextStyle::Body),
        plan.changes.len(),
        |ui, range| {
            for c in &plan.changes[range] {
                ui.label(format!(
                    "#{}   {:.6} {} → {:.6} {} {}",
                    c.id,
                    c.before.hz as f64 / 1e6,
                    c.before.access.label(),
                    c.after.hz as f64 / 1e6,
                    c.after.access.label(),
                    if c.locked { "(fixed)" } else { "" }
                ));
            }
        },
    );
}

impl RidgeCastApp {
    pub(crate) fn add_site_radio(&mut self, id: NodeId, ctx: &egui::Context) {
        if self.is_online_network() || !self.can_edit_shared_nodes() {
            return;
        }
        let Some(source) = self.mesh.get_node(id).cloned() else {
            return;
        };
        if source.radio.site.is_some()
            && self
                .mesh
                .nodes()
                .filter(|n| n.radio.colocated(source.radio))
                .take(MAX_SITE_RADIOS)
                .count()
                >= MAX_SITE_RADIOS
        {
            self.channel_planner.message =
                format!("A site holds at most {MAX_SITE_RADIOS} radios.");
            self.channel_planner.open = true;
            return;
        }
        let Some(new_id) = self.allocate_node_id_for_edit() else {
            return;
        };
        self.flush_open_node_edit();
        let mut commands = Vec::new();
        let mut radio = source.clone();
        if radio.radio.site.is_none() {
            let taken: std::collections::HashSet<_> =
                self.mesh.nodes().filter_map(|n| n.radio.site).collect();
            let Some(key) = (1..=u32::MAX).find(|k| !taken.contains(k)) else {
                return;
            };
            radio.radio.site = Some(key);
            self.mesh.update_node(id, radio.clone());
            commands.push(NetworkCommand::NodeEdited {
                before: source,
                after: radio.clone(),
            });
        }
        radio.name = format!("{} • radio {}", radio.active_name(), new_id);
        radio.id = new_id;
        radio.external_key = None;
        radio.shortname = None;
        radio.radio.locked = false;
        self.mesh.add_node(radio.clone());
        commands.push(NetworkCommand::NodeAdded(radio));
        self.push_command(NetworkCommand::Compound(commands));
        self.save_network();
        self.open_node_editor(&[new_id]);
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
    }

    pub(crate) fn show_channel_planner(&mut self, ctx: &egui::Context) {
        let stamp = (
            self.network_document.epoch,
            self.network_document.revision,
            self.mesh.topology_revision(),
        );
        let local = !self.is_online_network() && self.can_edit_shared_nodes();
        let planner = &mut self.channel_planner;
        planner.poll();
        if !planner.open {
            return;
        }
        if planner.preview.as_ref().is_some_and(|p| p.stamp != stamp) {
            planner.invalidate();
            planner.message = "Network changed. Preview again.".into();
        }
        let hz = ((self.mesh.frequency_mhz * 1e6).round() as u64).clamp(20_000_000, 6_000_000_000);
        let pool = planner.pool.get_or_insert_with(|| Pool {
            radius_km: 25.,
            adjacent_hz: 12_500,
            sub_bands: vec![SubBand {
                start_hz: hz,
                end_hz: hz,
                step_hz: 25_000,
            }],
            ..Default::default()
        });
        let mut run = false;
        let mut apply = false;
        let mut changed = false;
        let mut open = true;
        let can_apply = local
            && planner
                .preview
                .as_ref()
                .is_some_and(|p| !p.plan.edits.is_empty());
        let window = egui::Window::new("Channel & Tone Planner (experimental)")
            .open(&mut open)
            .default_width(525.);
        window_layout::fit_to_contents(window, ctx).show(ctx, |ui| {
            window_layout::scrolling_body_with_footer(ui, |ui| {
                changed = pool_editor(ui, pool);
                ui.small("Lock assignments in the node editor. Applying can disconnect fixed peers. Recheck your routes after solving links.");
                if !planner.message.is_empty() {
                    ui.label(&planner.message);
                }
                if let Some(p) = &planner.preview {
                    preview_table(ui, &p.plan);
                }
            }, |ui| {
                ui.horizontal_wrapped(|ui| {
                    if let Some(job) = &planner.job {
                        if ui.button("Cancel")
                            .on_hover_text("Stop planning and discard unfinished assignments.")
                            .clicked()
                        {
                            job.cancel.cancel();
                        }
                    } else {
                        run = ui.button("Preview")
                            .on_hover_text("Optimize the enabled radios without changing the network.")
                            .clicked();
                    }
                    apply = ui.add_enabled(can_apply, egui::Button::new("Apply Plan"))
                        .on_hover_text("Apply all proposed channel and access changes as one undo step.")
                        .on_disabled_hover_text("Preview a changed assignment in an editable local project first.")
                        .clicked();
                });
            });
        });
        planner.open = open;
        if changed || !open {
            planner.invalidate();
            return;
        }
        if run {
            planner.start(self.mesh.graph_edit_snapshot(), stamp, ctx.clone());
        }
        if apply
            && can_apply
            && let Some(p) = planner.preview.take()
        {
            self.flush_open_node_edit();
            self.mesh.adopt_prepared_graph(p.graph);
            self.mesh.links_inputs = None;
            self.mesh.network_link_cache = None;
            self.push_command(NetworkCommand::MultipleNodesEdited(p.plan.edits));
            self.save_network();
            self.trigger_recalculation(ctx, None);
            self.trigger_coverage_for_selection(ctx, false);
        }
    }
}

#[cfg(test)]
impl Planner {
    pub(crate) fn test_pool(&mut self) {
        self.pool = Some(Pool {
            radius_km: 25.,
            adjacent_hz: 12500,
            sub_bands: vec![SubBand {
                start_hz: 450000000,
                end_hz: 450500000,
                step_hz: 100000,
            }],
            ..Default::default()
        });
    }
}
