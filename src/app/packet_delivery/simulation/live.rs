use super::{PreparedCase, trace::Event};
use crate::graph::{models::NodeId, routing::MeshNetwork};
use ridgecast_engine::simulation::trace::{Decision, LiveBatch, TraceRow};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

const FLASH_US: u64 = 220_000;

pub(crate) struct Watch {
    rx: mpsc::Receiver<(Arc<PreparedCase>, LiveBatch)>,
    case: Option<Arc<PreparedCase>>,
    queued: VecDeque<TraceRow>,
    until_us: u64,
    time_us: u64,
    last: Instant,
    paused: bool,
    step: bool,
    speed: f64,
    omitted: usize,
    active: BTreeMap<NodeId, u64>,
    recent: VecDeque<Event>,
    pinned: Option<Event>,
    disconnected: bool,
}

impl Watch {
    pub(in crate::app::packet_delivery) fn new(
        rx: mpsc::Receiver<(Arc<PreparedCase>, LiveBatch)>,
    ) -> Self {
        Self {
            rx,
            case: None,
            queued: VecDeque::new(),
            until_us: 0,
            time_us: 0,
            last: Instant::now(),
            paused: false,
            step: false,
            speed: 1.,
            omitted: 0,
            active: BTreeMap::new(),
            recent: VecDeque::new(),
            pinned: None,
            disconnected: false,
        }
    }

    /// The worker queues at most two complete timestamps ahead of the display.
    /// A slow worker stalls simulated time at the latest known timestamp.
    pub(in crate::app::packet_delivery) fn poll(&mut self, ctx: &egui::Context) -> bool {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last);
        self.last = now;
        let step = std::mem::take(&mut self.step);
        let mut target = self.time_us;
        if !self.paused {
            target += (elapsed.as_secs_f64() * self.speed * 1_000_000.) as u64;
        }
        // Bound each UI frame even if a busy run has several batches ready.
        for _ in 0..8 {
            if self.queued.is_empty() && !self.disconnected {
                match self.rx.try_recv() {
                    Ok((case, batch)) => {
                        self.case.get_or_insert(case);
                        self.until_us = batch.until_us;
                        self.omitted += batch.omitted;
                        self.queued = batch.events.into();
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => self.disconnected = true,
                }
            }
            if step {
                target = self.queued.front().map_or(self.until_us, |row| row.at_us);
            }
            while self.queued.front().is_some_and(|row| row.at_us <= target) {
                let row = self.queued.pop_front().expect("front was due");
                if let Decision::Transmit { end_us, .. } = row.decision {
                    self.active.insert(row.actor as NodeId, end_us);
                }
                if self.recent.len() == 64 {
                    self.recent.pop_front();
                }
                self.recent.push_back(Event::from(row));
            }
            if step || !self.queued.is_empty() || target <= self.until_us || self.disconnected {
                break;
            }
        }
        if let Some(unprocessed) = self.queued.front() {
            target = target.min(unprocessed.at_us);
        }
        self.time_us = target.clamp(self.time_us, self.until_us);
        self.active.retain(|_, end| *end > self.time_us);
        let done = self.disconnected && self.queued.is_empty() && self.time_us >= self.until_us;
        if !done {
            ctx.request_repaint_after(Duration::from_millis(if self.paused { 80 } else { 16 }));
        }
        done
    }

    pub(in crate::app::packet_delivery) fn matches(&self, mesh: &MeshNetwork) -> bool {
        self.case
            .as_ref()
            .is_some_and(|case| case.project.matches_project(mesh))
    }

    pub(in crate::app::packet_delivery) fn show(&mut self, ui: &mut egui::Ui, mesh: &MeshNetwork) {
        ui.heading("Watching live");
        if self.case.is_none() {
            ui.label("Preparing terrain paths…");
            return;
        }
        if self.case.is_some() && !self.matches(mesh) {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "The project has changed. The live map is paused while the frozen run continues.",
            );
        }
        ui.label(format!(
            "Simulated time · {:.2} s",
            self.time_us as f64 / 1_000_000.
        ));
        ui.horizontal_wrapped(|ui| {
            if ui
                .button(if self.paused { "Resume" } else { "Pause" })
                .on_hover_text("Pause or resume the simulation display.")
                .clicked()
            {
                self.paused = !self.paused;
                if !self.paused {
                    self.pinned = None;
                }
                self.last = Instant::now();
            }
            if ui
                .add_enabled(self.paused, egui::Button::new("Step"))
                .on_hover_text("Advance to the next event time while paused.")
                .clicked()
            {
                self.step = true;
                self.pinned = None;
            }
            for (speed, label) in [(0.25, "¼×"), (1., "1×"), (4., "4×")] {
                ui.selectable_value(&mut self.speed, speed, label)
                    .on_hover_text("Set playback speed relative to simulated time.");
            }
        });
        super::trace::map_legend(ui, true);
        if self.pinned.is_some() {
            ui.weak("Event pinned on the map");
        }
        if self.omitted > 0 {
            ui.weak(format!(
                "{} display events omitted at busy timestamps.",
                self.omitted
            ));
        }
        let name = |id| {
            self.case
                .as_ref()
                .and_then(|case| {
                    case.project
                        .nodes
                        .iter()
                        .find(|node| u64::from(node.id) == id)
                })
                .map_or_else(|| format!("Radio #{id}"), |node| node.name.clone())
        };
        for event in self.recent.iter().rev().take(6) {
            let label = if let Some(collision) = &event.collision {
                egui::RichText::new(format!(
                    "{:.2} ms · Message {} · {} → {} · {} · overlapping signal from {}",
                    collision.start_us as f64 / 1000.,
                    event.message,
                    name(event.tx.unwrap_or(event.actor)),
                    name(event.actor),
                    event.reason,
                    name(collision.interferer),
                ))
                .color(egui::Color32::from_rgb(254, 164, 61))
            } else {
                let actor = name(event.actor);
                let radios = event
                    .tx
                    .filter(|&tx| tx != event.actor)
                    .map_or_else(|| actor.clone(), |tx| format!("{} → {actor}", name(tx)));
                egui::RichText::new(format!(
                    "{:.2} ms · Message {} · {} · {}",
                    event.at as f64 / 1000.,
                    event.message,
                    radios,
                    event.reason
                ))
            };
            let selected = self.pinned.as_ref().is_some_and(|pinned| {
                pinned.at == event.at
                    && pinned.actor == event.actor
                    && pinned.tx == event.tx
                    && pinned.message == event.message
                    && pinned.kind == event.kind
            });
            if ui
                .selectable_label(selected, label)
                .on_hover_text("Pause and keep this event visible on the map.")
                .clicked()
            {
                self.pinned = Some(event.clone());
                self.paused = true;
            }
        }
    }

    pub(in crate::app::packet_delivery) fn map(&self) -> LiveMap {
        use super::trace::EventKind;
        let activity = self
            .recent
            .iter()
            .filter(|event| {
                self.pinned.is_none() && self.time_us.saturating_sub(event.at) < FLASH_US
            })
            .chain(self.pinned.iter())
            .filter_map(|event| {
                let rx = event.actor as NodeId;
                let tx = event.tx.map(|id| id as NodeId);
                match event.kind {
                    Some(EventKind::Collision) => Some(Activity::Collision(
                        rx,
                        tx,
                        event.collision.as_ref()?.interferer as NodeId,
                    )),
                    Some(EventKind::Decoded) => Some(Activity::Decode(rx, tx?)),
                    Some(EventKind::Delivery | EventKind::Confirmation) => {
                        Some(Activity::Delivered(rx))
                    }
                    _ => None,
                }
            })
            .collect();
        LiveMap {
            transmitting: if let Some(event) = &self.pinned {
                (event.kind == Some(EventKind::Transmit))
                    .then_some(event.actor as NodeId)
                    .into_iter()
                    .collect()
            } else {
                self.active.keys().copied().collect()
            },
            activity,
        }
    }
}

enum Activity {
    Collision(NodeId, Option<NodeId>, NodeId),
    Decode(NodeId, NodeId),
    Delivered(NodeId),
}

pub(crate) struct LiveMap {
    transmitting: Vec<NodeId>,
    activity: Vec<Activity>,
}

impl LiveMap {
    pub(crate) fn radios(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.transmitting
            .iter()
            .copied()
            .chain(self.activity.iter().flat_map(|activity| {
                match *activity {
                    Activity::Collision(rx, tx, interferer) => [Some(rx), tx, Some(interferer)],
                    Activity::Decode(rx, tx) => [Some(rx), Some(tx), None],
                    Activity::Delivered(rx) => [Some(rx), None, None],
                }
                .into_iter()
                .flatten()
            }))
    }

    pub(crate) fn paint(
        &self,
        painter: &egui::Painter,
        position: impl Fn(NodeId) -> Option<egui::Pos2>,
    ) {
        let tx_color = egui::Color32::from_rgb(56, 189, 248);
        let collision_color = egui::Color32::from_rgb(255, 155, 40);
        for &id in &self.transmitting {
            if let Some(at) = position(id) {
                painter.circle_stroke(at, 13., (3., tx_color));
            }
        }
        for activity in &self.activity {
            match *activity {
                Activity::Collision(rx, tx, interferer) => {
                    let Some(rx) = position(rx) else { continue };
                    painter.circle_stroke(rx, 17., (3., collision_color));
                    if let Some(tx) = tx.and_then(&position) {
                        painter.arrow(tx, rx - tx, (2.5, tx_color));
                    }
                    if let Some(interferer) = position(interferer) {
                        painter.arrow(interferer, rx - interferer, (2.5, collision_color));
                    }
                }
                Activity::Decode(rx, tx) => {
                    if let (Some(rx), Some(tx)) = (position(rx), position(tx)) {
                        painter.arrow(tx, rx - tx, (2., tx_color));
                    }
                }
                Activity::Delivered(rx) => {
                    if let Some(rx) = position(rx) {
                        painter.circle_stroke(rx, 16., (3., egui::Color32::LIGHT_GREEN));
                    }
                }
            }
        }
    }
}
