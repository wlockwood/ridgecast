//! Run-local radio aliases keep project identity out of study files.
use super::super::reports::{Replay, StudyRun};
use crate::app::ui::slider;
use ridgecast_engine::simulation::{
    Reception,
    protocol::Op,
    receiver::Loss,
    report::Recipient,
    trace::{Decision, TraceRow},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::app::packet_delivery) struct Event {
    pub at: u64,
    pub message: u64,
    pub actor: u64,
    pub tx: Option<u64>,
    signal_end: Option<u64>,
    pub reason: String,
    rule: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<EventKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collision: Option<CollisionEvent>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::app::packet_delivery) struct CollisionEvent {
    pub interferer: u64,
    pub start_us: u64,
    pub end_us: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(in crate::app::packet_delivery) enum EventKind {
    Delivery,
    Decoded,
    ReceivedPower,
    Transmit,
    Confirmation,
    Other,
    Collision,
}

impl From<TraceRow> for Event {
    fn from(row: TraceRow) -> Self {
        let collision = match row.decision {
            Decision::Radio {
                collision: Some(collision),
                ..
            } => Some(CollisionEvent {
                interferer: collision.interferer,
                start_us: collision.start_us,
                end_us: collision.end_us,
            }),
            _ => None,
        };
        let kind = match &row.decision {
            Decision::Radio {
                collision: Some(_), ..
            } => EventKind::Collision,
            Decision::Policy(Op::Deliver) => EventKind::Delivery,
            Decision::Policy(Op::Confirm) => EventKind::Confirmation,
            Decision::Radio {
                outcome: Reception::Decoded,
                ..
            } => EventKind::Decoded,
            Decision::Transmit { .. } => EventKind::Transmit,
            Decision::Signal { .. } => EventKind::ReceivedPower,
            _ => EventKind::Other,
        };
        let mut tx = row.frame.map(|f| f.tx);
        let mut signal_end = None;
        let text = match row.decision {
            Decision::Policy(op) => match op {
                Op::Arm(..) => "Started the reply timer",
                Op::Implicit => "Heard a forwarded copy",
                Op::Confirm => "Received confirmation",
                Op::Timeout => "Reply timer expired",
                Op::Stop => "Stopped retrying",
                Op::Duplicate => "Recognized a duplicate",
                Op::Learn => "Learned a route",
                Op::Deliver => "Delivered locally",
                Op::Queue(_) => "Queued for sending",
                Op::Amend(_) => "Changed the pending send",
                Op::Cancel => "Canceled the pending send",
                Op::Drop => "Policy rejected the packet",
            }
            .to_owned(),
            Decision::Transmit { end_us, .. } => {
                tx = Some(row.actor);
                format!("Transmitting until {end_us} µs")
            }
            Decision::Defer { retry_us, reason } => {
                format!("Waiting until {retry_us} µs ({reason:?})")
            }
            Decision::Drop(reason) => format!("Could not send ({reason:?})"),
            Decision::UnknownCad => "Channel activity unknown".into(),
            Decision::Radio {
                collision: Some(collision),
                ..
            } => {
                format!(
                    "Collision during {}",
                    match collision.phase {
                        Loss::Acquisition => "acquisition",
                        Loss::Preamble => "preamble",
                        Loss::Header => "header",
                        Loss::Payload => "payload",
                        _ => "reception",
                    }
                )
            }
            Decision::Radio { outcome, .. } => match outcome {
                Reception::Detected => "Detected energy".into(),
                Reception::Locked => "Locked onto the preamble".into(),
                Reception::HeaderChecked => "Read the header".into(),
                Reception::Decoded => "Decoded the frame".into(),
                Reception::Unknown => "Reception unknown".into(),
                Reception::Lost(loss) => match loss {
                    Loss::Deaf(mode) => format!("Could not listen ({mode:?})"),
                    Loss::Interrupted(mode) => format!("Reception interrupted ({mode:?})"),
                    Loss::BelowSensitivity => "Signal too weak".into(),
                    Loss::IncompatibleModem => "Incompatible modem".into(),
                    Loss::DemodulatorBusy => "Already receiving another frame".into(),
                    Loss::Acquisition => {
                        "Insufficient signal over noise and interference to lock".into()
                    }
                    Loss::Preamble => "Lost preamble lock".into(),
                    Loss::Header => "Could not read the header".into(),
                    Loss::Payload => "Could not read the payload".into(),
                },
            },
            Decision::Signal {
                end_us,
                power_dbm,
                sinr_db,
                ..
            } => {
                signal_end = Some(end_us);
                let level = |v: Option<(f64, f64)>| {
                    v.map_or("unknown".into(), |(lo, _)| format!("{lo:.2}"))
                };
                format!(
                    "Received {} dBm • signal over noise + interference {} dB until {end_us} µs",
                    level(power_dbm),
                    level(sinr_db)
                )
            }
        };
        let prefix = if row.provisional {
            "Uncertain • "
        } else {
            ""
        };
        Self {
            at: row.at_us,
            message: row.message,
            actor: row.actor,
            tx,
            signal_end,
            reason: format!("{prefix}{:?} #{} • {text}", row.part, row.attempt),
            rule: row.rule.into(),
            kind: Some(kind),
            collision,
        }
    }
}

impl Event {
    pub fn valid(&self, radios: usize, messages: usize) -> bool {
        let ids = 1..=radios as u64;
        ids.contains(&self.actor)
            && self.tx.is_none_or(|id| ids.contains(&id))
            && (1..=messages as u64).contains(&self.message)
            && self.at <= 600_000_000
            && self
                .signal_end
                .is_none_or(|end| self.tx.is_some() && (self.at..=600_000_000).contains(&end))
            && self.reason.len() <= 512
            && self.rule.len() <= 128
            && self.collision.as_ref().is_none_or(|collision| {
                ids.contains(&collision.interferer)
                    && collision.start_us < collision.end_us
                    && collision.end_us <= 600_000_000
            })
    }
}

/// Reconstruct the particular copy accepted by the recipient from the access
/// events that caused each forward. An incomplete trace cannot prove a path.
pub(in crate::app::packet_delivery) fn delivery_paths<'a>(
    trace: &[TraceRow],
    recipients: impl IntoIterator<Item = &'a Recipient>,
) -> Vec<Vec<u64>> {
    let mut transmissions = BTreeMap::new();
    let mut deliveries = BTreeMap::new();
    for row in trace.iter().filter(|row| !row.provisional) {
        match row.decision {
            Decision::Transmit { .. } => {
                if let Some(event) = row.event {
                    transmissions.insert(event, row);
                }
            }
            Decision::Policy(Op::Deliver) => {
                deliveries.entry((row.message, row.actor)).or_insert(row);
            }
            _ => {}
        }
    }
    recipients
        .into_iter()
        .map(|recipient| {
            let Some(delivery) = deliveries
                .get(&(recipient.message, recipient.recipient))
                .filter(|row| Some(row.at_us) == recipient.delivered_us)
            else {
                return vec![];
            };
            let mut path = vec![recipient.recipient];
            let mut current = *delivery;
            while let Some(tx) = current.parent_event.and_then(|id| transmissions.get(&id)) {
                if tx.at_us >= current.at_us
                    || tx.message != delivery.message
                    || tx.part != delivery.part
                    || tx.attempt != delivery.attempt
                {
                    break;
                }
                path.push(tx.actor);
                if tx.actor == recipient.source {
                    path.reverse();
                    return path;
                }
                current = tx;
            }
            vec![]
        })
        .collect()
}

#[derive(Default)]
pub(in crate::app::packet_delivery) struct Cursor {
    pub variant: usize,
    pub packet: usize,
    pub row: usize,
    playing_since: Option<f64>,
    paused_elapsed: Option<f64>,
    phase: Option<f32>,
}

const PRIMARY: egui::Color32 = egui::Color32::from_rgb(56, 189, 248);
const OVERLAP: egui::Color32 = egui::Color32::from_rgb(255, 155, 40);

pub(in crate::app::packet_delivery) fn map_legend(ui: &mut egui::Ui, collision: bool) {
    ui.horizontal_wrapped(|ui| {
        ui.colored_label(PRIMARY, "Blue · sender or wanted signal");
        if collision {
            ui.colored_label(OVERLAP, "Orange · interference");
        }
    });
}

fn direction_marker(painter: &egui::Painter, tx: egui::Pos2, rx: egui::Pos2, color: egui::Color32) {
    let vector = rx - tx;
    if vector.length_sq() < 24. * 24. {
        return;
    }
    let direction = vector.normalized();
    let normal = egui::vec2(-direction.y, direction.x);
    let tip = tx.lerp(rx, 0.7);
    let base = tip - direction * 8.;
    for side in [-1., 1.] {
        painter.line_segment([base + normal * 5. * side, tip], (2.5, color));
    }
}

#[derive(Default)]
pub(crate) struct Highlight {
    pub actor: u64,
    pub sources: Vec<(u64, bool)>,
    pub delivery_path: Vec<u64>,
    phase: Option<f32>,
}

impl Highlight {
    pub fn paint(&self, painter: &egui::Painter, position: impl Fn(u64) -> Option<egui::Pos2>) {
        for hop in self.delivery_path.windows(2) {
            if let (Some(tx), Some(rx)) = (position(hop[0]), position(hop[1])) {
                painter.line_segment([tx, rx], (5.5, egui::Color32::from_gray(35)));
                painter.line_segment([tx, rx], (3.5, PRIMARY));
                direction_marker(painter, tx, rx, PRIMARY);
            }
        }
        let Some(rx) = position(self.actor) else {
            return;
        };
        for &(id, primary) in &self.sources {
            let Some(tx) = position(id) else { continue };
            let color = if primary { PRIMARY } else { OVERLAP };
            painter.line_segment(
                [tx, rx],
                egui::Stroke::new(4.5, egui::Color32::from_gray(35)),
            );
            painter.line_segment([tx, rx], egui::Stroke::new(2.5, color));
            direction_marker(painter, tx, rx, color);
            painter.circle_stroke(tx, 12., egui::Stroke::new(3., color));
            if primary && let Some(phase) = self.phase {
                painter.circle(
                    tx.lerp(rx, phase),
                    4.5,
                    color,
                    (1.5, egui::Color32::from_gray(35)),
                );
            }
        }
        painter.circle_stroke(rx, 16., egui::Stroke::new(5., egui::Color32::from_gray(35)));
        painter.circle_stroke(rx, 16., egui::Stroke::new(3., egui::Color32::WHITE));
        if self.sources.is_empty()
            && let Some(phase) = self.phase
        {
            painter.circle_stroke(
                rx,
                16. + phase * 12.,
                (2., PRIMARY.gamma_multiply(1. - phase)),
            );
        }
    }
}

impl Cursor {
    pub fn select_index(&mut self, run: &StudyRun, index: usize) {
        if let Some(event) = run.events.get(index)
            && let Some(message) = event.message.checked_sub(1).map(|id| id as usize)
            && let Some(row) = run
                .index
                .get(message)
                .and_then(|rows| rows.binary_search(&index).ok())
        {
            self.stop_playback();
            self.packet = message;
            self.row = row;
        }
    }

    fn focused<'a>(&self, replay: Option<&'a Replay>) -> Option<&'a Replay> {
        replay.filter(|r| r.variant == self.variant && r.message == self.packet)
    }

    pub fn length(&self, run: &StudyRun, replay: Option<&Replay>) -> usize {
        self.focused(replay).map_or_else(
            || run.index.get(self.packet).map_or(0, Vec::len),
            |r| r.index.len(),
        )
    }

    fn event_at<'a>(
        &self,
        run: &'a StudyRun,
        replay: Option<&'a Replay>,
        row: usize,
    ) -> Option<&'a Event> {
        if let Some(replay) = self.focused(replay) {
            return replay.events.get(*replay.index.get(row)?);
        }
        run.events.get(*run.index.get(self.packet)?.get(row)?)
    }

    pub fn event<'a>(&self, run: &'a StudyRun, replay: Option<&'a Replay>) -> Option<&'a Event> {
        self.event_at(run, replay, self.row)
    }

    pub fn delivery_path<'a>(&self, run: &'a StudyRun, replay: Option<&'a Replay>) -> &'a [u64] {
        self.focused(replay).map_or_else(
            || {
                run.delivery_paths
                    .get(self.packet)
                    .map_or(&[][..], Vec::as_slice)
            },
            |r| r.delivery_path.as_slice(),
        )
    }

    pub fn preferred_event(&self, run: &StudyRun, replay: Option<&Replay>) -> usize {
        let target = run
            .result
            .as_ref()
            .and_then(|r| r.messages.get(self.packet))
            .map(|m| m.recipient);
        let mut decoded = None;
        for i in 0..self.length(run, replay) {
            if let Some(event) = self.event_at(run, replay, i)
                && Some(event.actor) == target
            {
                match event.kind {
                    Some(EventKind::Delivery) => return decoded.unwrap_or(i),
                    Some(EventKind::Decoded) => decoded = Some(i),
                    _ => {}
                }
            }
        }
        decoded.unwrap_or(0)
    }

    pub fn highlight(&self, run: &StudyRun, replay: Option<&Replay>) -> Option<Highlight> {
        let event = self.event(run, replay)?;
        let mut sources = Vec::new();
        if let Some(tx) = event.tx
            && tx != event.actor
        {
            sources.push((tx, true));
        }
        if let Some(collision) = &event.collision {
            sources.push((collision.interferer, false));
        }
        if event.signal_end.is_some() {
            let events = self
                .focused(replay)
                .map_or(run.events.as_slice(), |r| r.events.as_slice());
            let start = events.partition_point(|e| e.at < event.at);
            for e in events[start..].iter().take_while(|e| e.at == event.at) {
                if e.actor == event.actor
                    && e.signal_end == event.signal_end
                    && e.tx != event.tx
                    && let Some(tx) = e.tx
                    && !sources.contains(&(tx, false))
                {
                    sources.push((tx, false));
                }
            }
        }
        let delivery_path = run
            .result
            .as_ref()
            .and_then(|result| result.messages.get(self.packet))
            .filter(|message| {
                self.phase.is_none()
                    && message.recipient == event.actor
                    && message.delivered_us == Some(event.at)
                    && matches!(event.kind, Some(EventKind::Decoded | EventKind::Delivery))
            })
            .map_or_else(Vec::new, |_| self.delivery_path(run, replay).to_vec());
        Some(Highlight {
            actor: event.actor,
            sources,
            delivery_path,
            phase: self.phase,
        })
    }

    pub fn stop_playback(&mut self) {
        self.playing_since = None;
        self.paused_elapsed = None;
        self.phase = None;
    }

    pub fn next_collision(&self, run: &StudyRun, replay: Option<&Replay>) -> Option<usize> {
        let len = self.length(run, replay);
        (self.row.saturating_add(1)..len)
            .chain(0..self.row.min(len))
            .find(|&row| {
                self.event_at(run, replay, row)
                    .is_some_and(|event| event.collision.is_some())
            })
    }

    fn next_playback_event(&self, run: &StudyRun, replay: Option<&Replay>) -> Option<usize> {
        let len = self.length(run, replay);
        // Skip diagnostic rows during playback. Keep the ending even when a
        // message never sent or the recorded trace ended partway through.
        (self.row + 1..len).find(|&row| {
            row + 1 == len
                || self.event_at(run, replay, row).is_some_and(|event| {
                    matches!(
                        event.kind,
                        None | Some(
                            EventKind::Transmit
                                | EventKind::Decoded
                                | EventKind::Delivery
                                | EventKind::Confirmation
                                | EventKind::Collision
                        )
                    )
                })
        })
    }

    fn advance(&mut self, now: f64, run: &StudyRun, replay: Option<&Replay>) {
        let Some(started) = self.playing_since else {
            return;
        };
        let next = self.next_playback_event(run, replay);
        let duration = match (
            self.event(run, replay),
            next.and_then(|row| self.event_at(run, replay, row)),
        ) {
            (Some(current), Some(next)) => {
                (next.at.saturating_sub(current.at) as f64 / 200_000.).clamp(0.16, 0.5)
            }
            _ => 0.25,
        };
        let elapsed = (now - started).max(0.);
        if elapsed < duration {
            self.phase = Some((elapsed / duration) as f32);
        } else if let Some(next) = next {
            // Keep each important event visible after a slow or suspended frame.
            self.row = next;
            self.playing_since = Some(now);
            self.phase = Some(0.);
        } else {
            self.stop_playback();
        }
    }

    pub fn playback_controls(
        &mut self,
        ui: &mut egui::Ui,
        run: &StudyRun,
        replay: Option<&Replay>,
        no_events_help: &str,
    ) {
        let now = ui.input(|input| input.time);
        self.advance(now, run, replay);
        let playing = self.playing_since.is_some();
        let len = self.length(run, replay);
        let label = if playing {
            "Pause"
        } else if self.paused_elapsed.is_some() {
            "Resume"
        } else {
            "Play events"
        };
        let help = if playing {
            "Pause here to inspect the selected event."
        } else {
            "Play the recorded radio activity for this message at a readable pace."
        };
        if ui
            .add_enabled(len > 1, egui::Button::new(label))
            .on_hover_text(help)
            .on_disabled_hover_text(no_events_help)
            .clicked()
        {
            if playing {
                self.paused_elapsed = self.playing_since.take().map(|start| now - start);
            } else {
                let elapsed = if let Some(elapsed) = self.paused_elapsed.take() {
                    elapsed
                } else {
                    self.row = 0;
                    self.phase = Some(0.);
                    0.
                };
                self.playing_since = Some(now - elapsed);
            }
        }
        if self.playing_since.is_some() {
            ui.ctx().request_repaint();
        }
    }

    pub fn show_events(
        &mut self,
        ui: &mut egui::Ui,
        run: &StudyRun,
        replay: Option<&Replay>,
        name: &impl Fn(u64) -> String,
    ) {
        let len = self.length(run, replay);
        if len == 0 {
            ui.label("No retained events for this message.");
            return;
        }
        self.row = self.row.min(len - 1);
        let event = |cursor: &Self, row| cursor.event_at(run, replay, row).expect("indexed event");

        let min = event(self, 0).at;
        let max = event(self, len - 1).at;
        let mut time = event(self, self.row).at;
        if ui
            .add_enabled(
                min != max,
                slider(&mut time, min..=max).show_value(false).text("Time"),
            )
            .on_hover_text("Scrub to the most recent recorded event at or before this time.")
            .on_disabled_hover_text("These events share one timestamp. Use the event step buttons.")
            .changed()
        {
            self.stop_playback();
            let mut before = 0;
            let mut after = len;
            while before < after {
                let middle = before + (after - before) / 2;
                if event(self, middle).at <= time {
                    before = middle + 1;
                } else {
                    after = middle;
                }
            }
            self.row = before.saturating_sub(1);
        }
        ui.horizontal_wrapped(|ui| {
            for (label, step) in [("Previous event", -1), ("Next event", 1)] {
                let next = self.row.checked_add_signed(step).filter(|&i| i < len);
                if ui
                    .add_enabled(next.is_some(), egui::Button::new(label))
                    .on_hover_text("Step one event, including events at the same timestamp.")
                    .on_disabled_hover_text(if len == 1 {
                        "Only one event was retained. Select another message to step through more events."
                    } else if step < 0 {
                        "This is the first event. Choose Next event to go forward."
                    } else {
                        "This is the last event. Choose Previous event or Play events."
                    })
                    .clicked()
                {
                    self.stop_playback();
                    self.row = next.unwrap_or(self.row);
                }
            }
            ui.label(format!(
                "{} / {} · {:.2} ms",
                self.row + 1,
                len,
                event(self, self.row).at as f64 / 1000.
            ));
        });
        let start = self.row.saturating_sub(2).min(len.saturating_sub(5));
        for i in start..len.min(start + 5) {
            let row = event(self, i);
            if ui
                .selectable_label(
                    i == self.row,
                    format!(
                        "{:.2} ms · {} · {}",
                        row.at as f64 / 1000.,
                        name(row.actor),
                        row.reason
                    ),
                )
                .on_hover_text(format!("Select this event. Rule {}", row.rule))
                .clicked()
            {
                self.stop_playback();
                self.row = i;
            }
        }
    }
}
