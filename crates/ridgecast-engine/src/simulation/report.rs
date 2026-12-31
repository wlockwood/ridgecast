//! Deterministic evaluation of intended (message, recipient) opportunities.
//! Launch on a cancellable worker. Evaluation consumes the actual protocol
//! stream, never the capped diagnostic trace. One clock segment per trial.
use super::{
    AccessDecision, EnergySlice, Medium, PreparedScenario, RadioSnapshot, Reception, RunStatus,
    SimError, Tick,
    clock::{Context, run_until_observed},
    limits::Budget,
    profiles::PacketClass,
    protocol::{Body, Detail, Header, Op, Packet, Row, flood_run},
    receiver::{Loss, ReceptionEvent},
    scenario::{Observation, ScenarioV1},
    trace::{Decision, LiveBatch, Recorder, TraceRow},
};
use crate::analysis::jobs::CancellationToken;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
pub enum Outcome {
    Timely,
    Late,
    Missed,
    Censored,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Recipient {
    pub message: u64,
    pub source: u64,
    pub recipient: u64,
    pub created_us: u64,
    pub deadline_us: u64,
    pub payload_bytes: u16,
    pub delivered_us: Option<u64>,
    pub confirmed_us: Option<u64>,
    pub delivery: Outcome,
    /// Only explicit ACKs and matching authenticated path replies confirm.
    /// Implicit overhearing by the sender does not count.
    pub confirmation: Option<Outcome>,
    /// None if uncertainty makes the final transmission count unobservable.
    pub attempts: Option<u32>,
}

#[derive(Default, Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct Latency {
    pub arrivals: u32,
    pub p50_us: Option<u64>,
    pub p95_us: Option<u64>,
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct Summary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reception: Option<ReceptionStats>,
    pub opportunities: u32,
    pub eligible: u32,
    pub timely: u32,
    pub late: u32,
    pub missed: u32,
    pub unknown: u32,
    pub censored: u32,
    pub delivered: u32,
    pub required: u32,
    pub confirmation_eligible: u32,
    pub confirmed: u32,
    pub confirmed_late: u32,
    /// Whole-run counts are unavailable on interruption or untrusted RF.
    pub attempts: Option<u32>,
    pub retries: Option<u32>,
    pub latency: Latency,
    /// First deliveries of study messages (including drain), per second of offered load.
    pub useful_bytes_per_second: Option<f64>,
    /// Jain's index of recipient on-time delivery rates among eligible nodes.
    pub fairness: Option<f64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ReceptionStats {
    pub decoded: u64,
    pub collisions: u64,
    pub receiver_busy: u64,
    pub interrupted: u64,
    pub other_losses: u64,
    pub weak: u64,
    pub deaf: u64,
    pub incompatible: u64,
    pub censored: u64,
}

impl ReceptionStats {
    pub fn eligible(&self) -> u64 {
        self.decoded + self.collisions + self.receiver_busy + self.interrupted + self.other_losses
    }

    pub fn collision_rate(&self) -> Option<f64> {
        let count = self.eligible();
        if count != 0 {
            Some(self.collisions as f64 / count as f64)
        } else {
            None
        }
    }

    pub fn merge(&mut self, other: Self) {
        self.decoded += other.decoded;
        self.collisions += other.collisions;
        self.receiver_busy += other.receiver_busy;
        self.interrupted += other.interrupted;
        self.other_losses += other.other_losses;
        self.weak += other.weak;
        self.deaf += other.deaf;
        self.incompatible += other.incompatible;
        self.censored += other.censored;
    }

    fn observe(&mut self, event: ReceptionEvent, window: Observation) {
        if !(window.start_us..window.end_us).contains(&event.arrival.0) {
            return;
        }
        if event.arrival_end.0 > window.end_us + window.drain_us {
            self.censored += u64::from(event.outcome == Reception::Detected);
            return;
        }
        match event.outcome {
            Reception::Decoded => self.decoded += 1,
            Reception::Lost(_) if event.collision.is_some() => self.collisions += 1,
            Reception::Lost(Loss::DemodulatorBusy) => self.receiver_busy += 1,
            Reception::Lost(Loss::Interrupted(_)) => self.interrupted += 1,
            Reception::Lost(Loss::BelowSensitivity) => self.weak += 1,
            Reception::Lost(Loss::Deaf(_)) => self.deaf += 1,
            Reception::Lost(Loss::IncompatibleModem) => self.incompatible += 1,
            Reception::Lost(_) => self.other_losses += 1,
            _ => {}
        }
    }
}

fn ratio(count: u32, total: u32) -> Option<f64> {
    (total != 0).then(|| f64::from(count) / f64::from(total))
}

impl Summary {
    pub fn delivery_rate(&self) -> Option<f64> {
        ratio(self.timely, self.eligible)
    }
    pub fn confirmation_rate(&self) -> Option<f64> {
        ratio(self.confirmed, self.confirmation_eligible)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, serde::Deserialize)]
pub struct NodeStats {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reception: Option<ReceptionStats>,
    pub id: u64,
    pub eligible: u32,
    pub timely: u32,
    /// Occupancy is clipped to [observation.start_us, observation.end_us).
    pub airtime_us: Option<u64>,
    pub busy_us: Option<u64>,
    pub busy_fraction: Option<f64>,
}

impl NodeStats {
    pub fn delivery_rate(&self) -> Option<f64> {
        ratio(self.timely, self.eligible)
    }
}

/// Local IDs support map selection. Only the redacted copy implements Serialize.
#[derive(Clone, Debug, PartialEq)]
pub struct SimulationReport {
    /// Optional local provenance. Never include station associations in exports.
    pub(super) replay: Option<Arc<super::validation::Binding>>,
    pub schema: u16,
    pub scenario_digest: [u8; 32],
    pub traffic_digest: [u8; 32],
    /// Absent if RF preparation itself was interrupted.
    pub propagation_digest: Option<[u8; 32]>,
    pub terrain: bool,
    pub ruleset: u16,
    pub seed: u64,
    pub observation: Observation,
    pub status: RunStatus,
    pub processed_events: u32,
    pub observed_until_us: u64,
    pub has_unknown: bool,
    pub first_unknown_us: Option<u64>,
    pub summary: Summary,
    pub recipients: Vec<Recipient>,
    pub nodes: Vec<NodeStats>,
    pub selected_message: Option<u64>,
    pub trace_truncated: bool,
    pub trace: Vec<TraceRow>,
}

#[derive(Serialize)]
pub struct RedactedReport {
    pub schema: u16,
    pub scenario_digest: [u8; 32],
    pub traffic_digest: [u8; 32],
    pub propagation_digest: Option<[u8; 32]>,
    pub terrain: bool,
    pub ruleset: u16,
    pub seed: u64,
    pub observation: Observation,
    pub status: RunStatus,
    pub processed_events: u32,
    pub observed_until_us: u64,
    pub has_unknown: bool,
    pub first_unknown_us: Option<u64>,
    pub summary: Summary,
    pub recipients: Vec<Recipient>,
    pub nodes: Vec<NodeStats>,
    pub selected_message: Option<u64>,
    pub trace_truncated: bool,
    pub trace: Vec<TraceRow>,
}

impl SimulationReport {
    /// Move just the diagnostic buffer to a batch result. Preserve the same
    /// aliases as redacted() without copying or visiting every recipient.
    pub(crate) fn take_redacted_trace(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Vec<TraceRow>, SimError> {
        check(cancel)?;
        let mut trace = std::mem::take(&mut self.trace);
        if trace.is_empty() {
            return Ok(trace);
        }
        let mut radios = BTreeMap::new();
        let mut messages = BTreeMap::new();
        for node in &self.nodes {
            ordinal(&mut radios, node.id);
        }
        // Collector sorts by (message, recipient). Skip each fanout as a
        // group so the tables contain at most 64 radios and 4096 messages.
        let mut remaining = self.recipients.as_slice();
        while let Some(first) = remaining.first() {
            check(cancel)?;
            ordinal(&mut messages, first.message);
            remaining = &remaining[remaining.partition_point(|r| r.message == first.message)..];
        }
        for row in &mut trace {
            check(cancel)?;
            row.actor = ordinal(&mut radios, row.actor);
            row.message = ordinal(&mut messages, row.message);
            if let Some(frame) = &mut row.frame {
                frame.tx = ordinal(&mut radios, frame.tx);
            }
            if let Decision::Radio {
                collision: Some(collision),
                ..
            } = &mut row.decision
            {
                collision.interferer = ordinal(&mut radios, collision.interferer);
            }
        }
        Ok(trace)
    }

    /// Use separate, run-local ordinal namespaces. Never serialize packet
    /// headers, hashes, route bytes, project paths, channels or user labels.
    pub fn redacted(&self) -> RedactedReport {
        let mut messages = BTreeMap::new();
        let mut radios = BTreeMap::new();
        let mut alias = |id| ordinal(&mut messages, id);
        let mut node = |id| ordinal(&mut radios, id);
        let mut nodes = self.nodes.clone();
        for n in &mut nodes {
            n.id = node(n.id);
        }
        let mut recipients = self.recipients.clone();
        for r in &mut recipients {
            r.message = alias(r.message);
            r.source = node(r.source);
            r.recipient = node(r.recipient);
        }
        let mut trace = self.trace.clone();
        for r in &mut trace {
            r.actor = node(r.actor);
            r.message = alias(r.message);
            if let Some(frame) = &mut r.frame {
                frame.tx = node(frame.tx);
            }
            if let Decision::Radio {
                collision: Some(collision),
                ..
            } = &mut r.decision
            {
                collision.interferer = node(collision.interferer);
            }
        }
        RedactedReport {
            schema: self.schema,
            scenario_digest: self.scenario_digest,
            traffic_digest: self.traffic_digest,
            propagation_digest: self.propagation_digest,
            terrain: self.terrain,
            ruleset: self.ruleset,
            seed: self.seed,
            observation: self.observation,
            status: self.status,
            processed_events: self.processed_events,
            observed_until_us: self.observed_until_us,
            has_unknown: self.has_unknown,
            first_unknown_us: self.first_unknown_us,
            summary: self.summary.clone(),
            selected_message: self.selected_message.map(alias),
            trace_truncated: self.trace_truncated,
            recipients,
            nodes,
            trace,
        }
    }
}

fn ordinal(map: &mut BTreeMap<u64, u64>, id: u64) -> u64 {
    let next = map.len() as u64 + 1;
    *map.entry(id).or_insert(next)
}

pub(super) struct Collector {
    nodes: Vec<NodeStats>,
    recipients: Vec<Recipient>,
    window: Observation,
    first_unknown: Option<u64>,
}

impl Collector {
    fn new(
        input: &ScenarioV1,
        report: &SimulationReport,
        budget: &mut Budget,
        cancel: &CancellationToken,
    ) -> Result<Self, SimError> {
        let count = report.summary.opportunities as usize;
        budget.reserve(
            (count * (size_of::<Recipient>() + size_of::<u64>())
                + input.endpoints.len() * size_of::<NodeStats>()) as u64,
        )?;
        budget.work((count * 2 + input.endpoints.len()) as u64)?;
        let nodes = input
            .endpoints
            .iter()
            .map(|node| NodeStats {
                reception: Some(ReceptionStats::default()),
                id: node.id,
                timely: 0,
                eligible: 0,
                airtime_us: Some(0),
                busy_us: Some(0),
                busy_fraction: None,
            })
            .collect();
        let mut recipients = Vec::with_capacity(count);
        let window = input.observation;
        for m in input.traffic.iter().filter(|m| m.at_us >= window.start_us) {
            check(cancel)?;
            for &recipient in &m.recipients {
                recipients.push(Recipient {
                    message: m.id,
                    source: m.source,
                    recipient,
                    created_us: m.at_us,
                    deadline_us: m.deadline_us,
                    payload_bytes: m.payload_bytes,
                    attempts: Some(0),
                    delivered_us: None,
                    confirmed_us: None,
                    delivery: Outcome::Unknown,
                    confirmation: (m.packet == PacketClass::Direct).then_some(Outcome::Unknown),
                });
            }
        }
        recipients.sort_unstable_by_key(|r| (r.message, r.recipient));
        budget
            .diagnostics
            .configure(input.limits.trace_rows, report.selected_message);
        Ok(Self {
            nodes,
            recipients,
            window,
            first_unknown: None,
        })
    }

    pub fn uncertain(&mut self, at: u64) {
        self.first_unknown = Some(at.min(self.first_unknown.unwrap_or(at)));
    }

    /// S4 splits at every power or radio-state change, so these disjoint
    /// local intervals count concurrent transmissions exactly once.
    pub fn interval(
        &mut self,
        index: usize,
        slice: &EnergySlice,
        busy: Option<bool>,
        transmitting: bool,
    ) {
        if busy.is_none() {
            self.uncertain(slice.interval.start.0);
        }
        let start = self.window.start_us.max(slice.interval.start.0);
        let end = self.window.end_us.min(slice.interval.end.0);
        if start >= end {
            return;
        }
        let node = &mut self.nodes[index];
        if transmitting {
            node.airtime_us = node.airtime_us.map(|us| us + end - start);
        }
        node.busy_us = node
            .busy_us
            .zip(busy)
            .map(|(us, busy)| us + if busy { end - start } else { 0 });
    }

    pub fn observe(
        &mut self,
        row: Row,
        packet: Packet,
        emission_event: Option<u32>,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError> {
        let id = row.message;
        let first = self.recipients.partition_point(|r| r.message < id);
        let mut group = self.recipients[first..]
            .iter_mut()
            .take_while(|r| r.message == id);
        match row.detail {
            Detail::Access(AccessDecision::Transmit { .. }) if !matches!(packet.header, Header::Direct(d) if d.body != Body::Data) => {
                for r in group.filter(|r| r.source == row.actor) {
                    r.attempts = r.attempts.map(|count| count + 1);
                }
            }
            Detail::Policy(a) if a.op == Op::Deliver => {
                if let Some(r) = group.find(|r| r.recipient == row.actor) {
                    r.delivered_us.get_or_insert(row.at.0);
                }
            }
            Detail::Policy(a) if a.op == Op::Confirm => {
                if let Some(r) = group.find(|r| r.source == row.actor) {
                    r.confirmed_us.get_or_insert(row.at.0);
                }
            }
            Detail::Access(AccessDecision::UnknownCad) => self.uncertain(row.at.0),
            Detail::Radio(event) => {
                if event.outcome == Reception::Unknown {
                    self.uncertain(event.arrival.0);
                }
                if let Ok(index) = self.nodes.binary_search_by_key(&event.rx, |n| n.id)
                    && let Some(stats) = &mut self.nodes[index].reception
                {
                    stats.observe(event, self.window);
                }
            }
            _ => {}
        }
        let diagnostics = cx.diagnostics();
        let selected = diagnostics.selected(id)
            || (diagnostics.enabled()
                && diagnostics.collision_receiver == Some(row.actor)
                && matches!(row.detail, Detail::Radio(event) if event.collision.is_some()
                    && (self.window.start_us..self.window.end_us).contains(&event.arrival.0)
                    && event.arrival_end.0 <= self.window.end_us + self.window.drain_us));
        if selected || cx.diagnostics().live.is_some() {
            let row = TraceRow::from_row(row, packet, cx, emission_event);
            if let Some(live) = &mut cx.diagnostics().live {
                live.record(&row);
            }
            if selected {
                cx.diagnostics().push(row);
            }
        }
        Ok(())
    }
    fn finish(
        mut self,
        report: &mut SimulationReport,
        recorder: &mut Recorder,
        cancel: &CancellationToken,
    ) -> Result<(), SimError> {
        let duration = self.window.end_us - self.window.start_us;
        let mut summary = Summary {
            opportunities: report.summary.opportunities,
            attempts: self.first_unknown.is_none().then_some(0),
            retries: self.first_unknown.is_none().then_some(0),
            ..Default::default()
        };
        let limit = self.first_unknown.unwrap_or(report.observed_until_us);
        let mut latencies = Vec::with_capacity(self.recipients.len());
        let mut useful = 0u64;
        let mut previous = None;
        for r in &mut self.recipients {
            check(cancel)?;
            // An earlier confirmed delivery stays known. A later unknown can
            // still change the set of retransmissions, even after the deadline.
            r.delivered_us = r.delivered_us.filter(|&at| at < limit);
            r.confirmed_us = r.confirmed_us.filter(|&at| at < limit);
            if self.first_unknown.is_some() {
                r.attempts = None;
            }
            if let Some(attempts) = r.attempts
                && previous != Some(r.message)
            {
                previous = Some(r.message);
                summary.attempts = summary.attempts.map(|count| count + attempts);
                summary.retries = summary
                    .retries
                    .map(|count| count + attempts.saturating_sub(1));
            }
            let classify = |time: Option<u64>| {
                // Missing energy may change subsequent queues and caches. End the
                // trusted observation prefix at its earliest possible influence.
                match time {
                    Some(at) if at <= r.deadline_us => Outcome::Timely,
                    Some(_) => Outcome::Late,
                    _ if r.deadline_us < limit => Outcome::Missed,
                    _ if self.first_unknown.is_some() => Outcome::Unknown,
                    _ => Outcome::Censored,
                }
            };
            r.delivery = classify(r.delivered_us);
            match r.delivery {
                Outcome::Timely => summary.timely += 1,
                Outcome::Late => summary.late += 1,
                Outcome::Missed => summary.missed += 1,
                Outcome::Unknown => summary.unknown += 1,
                Outcome::Censored => summary.censored += 1,
            }
            if !matches!(r.delivery, Outcome::Censored | Outcome::Unknown) {
                let index = self
                    .nodes
                    .binary_search_by_key(&r.recipient, |n| n.id)
                    .map_err(|_| SimError::InvalidInput("Recipient missing from snapshot"))?;
                self.nodes[index].eligible += 1;
                self.nodes[index].timely += u32::from(r.delivery == Outcome::Timely);
                summary.eligible += 1;
            }
            if let Some(at) = r.delivered_us
                && matches!(r.delivery, Outcome::Timely | Outcome::Late)
            {
                summary.delivered += 1;
                useful += u64::from(r.payload_bytes);
                latencies.push(at - r.created_us);
            }
            if let Some(confirmation) = &mut r.confirmation {
                *confirmation = classify(r.confirmed_us);
                summary.required += 1;
                if !matches!(confirmation, Outcome::Censored | Outcome::Unknown) {
                    summary.confirmation_eligible += 1;
                    summary.confirmed += u32::from(*confirmation == Outcome::Timely);
                    summary.confirmed_late += u32::from(*confirmation == Outcome::Late);
                }
            }
        }
        summary.latency.arrivals = latencies.len() as u32;
        if !latencies.is_empty() {
            // Nearest-rank quantiles, including late arrivals only once.
            let n = latencies.len();
            summary.latency.p50_us = Some(*latencies.select_nth_unstable(n.div_ceil(2) - 1).1);
            check(cancel)?;
            summary.latency.p95_us =
                Some(*latencies.select_nth_unstable((95 * n).div_ceil(100) - 1).1);
        }
        if self.first_unknown.is_none() && summary.censored == 0 && summary.opportunities != 0 {
            summary.useful_bytes_per_second = Some(useful as f64 * 1e6 / duration as f64);
        }
        let (mut count, mut sum, mut squares) = (0., 0., 0.);
        let mut reception = ReceptionStats::default();
        for node in &mut self.nodes {
            if self.first_unknown.is_some() {
                node.reception = None;
            } else if let Some(stats) = node.reception {
                reception.merge(stats);
            }
            if limit < self.window.end_us {
                node.airtime_us = None;
                node.busy_us = None;
            }
            node.busy_fraction = node.busy_us.map(|us| us as f64 / duration as f64);
            if let Some(rate) = node.delivery_rate() {
                count += 1.;
                sum += rate;
                squares += rate * rate;
            }
        }
        summary.reception = self.first_unknown.is_none().then_some(reception);
        if squares > 0. {
            summary.fairness = Some(sum * sum / (count * squares));
        }
        if let Some(unknown) = self.first_unknown {
            for row in &mut recorder.rows {
                check(cancel)?;
                row.provisional = row.at_us >= unknown
                    || matches!(row.decision,
                    Decision::Signal {end_us, ..} | Decision::Transmit {end_us, ..} if end_us > unknown);
            }
        }
        check(cancel)?;
        report.summary = summary;
        report.nodes = self.nodes;
        report.recipients = self.recipients;
        report.first_unknown_us = self.first_unknown;
        report.trace = std::mem::take(&mut recorder.rows);
        report.trace_truncated = recorder.truncated;
        Ok(())
    }
}

fn check(cancel: &CancellationToken) -> Result<(), SimError> {
    cancel.check().map_err(|_| SimError::Canceled)
}

fn hash_value(h: &mut Sha256, value: &impl Serialize) -> Result<(), SimError> {
    let mut canonical =
        serde_json::to_value(value).map_err(|_| SimError::InvalidInput("Invalid provenance"))?;
    canonical.sort_all_objects();
    let bytes =
        serde_json::to_vec(&canonical).map_err(|_| SimError::InvalidInput("Invalid provenance"))?;
    h.update((bytes.len() as u64).to_be_bytes());
    h.update(bytes);
    Ok(())
}

/// Bind actual directional predictions and their provenance in stable ID order.
/// This digest remains independent of scenario edits and trace selection.
pub fn propagation_digest(
    medium: &Medium,
    cancel: &CancellationToken,
) -> Result<[u8; 32], SimError> {
    let mut h = Sha256::new().chain_update(b"ridgecast/simulation/rf/v1");
    hash_value(
        &mut h,
        &(
            super::receiver::RECEIVER_VERSION,
            super::medium::REJECTION_VERSION,
            super::access::ACCESS_VERSION,
            medium.settings(),
        ),
    )?;
    for (&tx, profile) in &medium.profiles {
        h.update(tx.to_be_bytes());
        h.update(profile.digest());
        for &rx in medium.profiles.keys().filter(|&&rx| rx != tx) {
            check(cancel)?;
            let path = medium.path(tx, rx).ok_or(SimError::InvalidInput(
                "Missing directional range. Bind reference paths or a network solve.",
            ))?;
            hash_value(
                &mut h,
                &(
                    rx,
                    path,
                    path.terrain.as_ref().map(|t| t.prediction.building_samples),
                ),
            )?;
        }
    }
    Ok(h.finalize().into())
}

/// Run a prepared synthetic matrix. For project terrain use run_with_snapshot.
pub fn run(
    scenario: &PreparedScenario,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    simulate_indexed(scenario, cancel)
}

/// Exhaustive all-pairs oracle. Rebuild each slice from all overlapping emissions.
pub fn simulate_reference(
    scenario: &PreparedScenario,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    evaluate(scenario, scenario.radios(), None, None, cancel, false, None)
}

/// Same worker limits and decisions as the oracle, with indexed arrival slices.
pub fn simulate_indexed(
    scenario: &PreparedScenario,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    run_with_snapshot(scenario, scenario.radios(), None, cancel)
}

/// Trace selection affects diagnostics only. The clock precomputes all access
/// decisions before applying any start at a tick. Run a single segment through
/// the drain to keep equal work budgets comparable across paired variants.
pub fn run_with_snapshot(
    scenario: &PreparedScenario,
    snapshot: RadioSnapshot<'_>,
    selected_message: Option<u64>,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    evaluate(
        scenario,
        snapshot,
        selected_message,
        None,
        cancel,
        true,
        None,
    )
}

/// Retain only counted collision events affecting one receiver. The trial still
/// runs every radio and reports the same outcomes as an unfiltered run.
pub fn inspect_collisions(
    scenario: &PreparedScenario,
    snapshot: RadioSnapshot<'_>,
    receiver: u64,
    cancel: &CancellationToken,
) -> Result<SimulationReport, SimError> {
    if snapshot.endpoint(receiver).is_none() {
        return Err(SimError::InvalidEndpoint(
            receiver,
            "Unknown collision receiver",
        ));
    }
    evaluate(scenario, snapshot, None, Some(receiver), cancel, true, None)
}

pub fn watch_with_snapshot(
    scenario: &PreparedScenario,
    snapshot: RadioSnapshot<'_>,
    cancel: &CancellationToken,
    publish: &mut dyn FnMut(LiveBatch) -> Result<(), SimError>,
) -> Result<SimulationReport, SimError> {
    evaluate(scenario, snapshot, None, None, cancel, true, Some(publish))
}

fn evaluate(
    scenario: &PreparedScenario,
    snapshot: RadioSnapshot<'_>,
    selected_message: Option<u64>,
    selected_receiver: Option<u64>,
    cancel: &CancellationToken,
    indexed: bool,
    mut publish: Option<&mut dyn FnMut(LiveBatch) -> Result<(), SimError>>,
) -> Result<SimulationReport, SimError> {
    let input = scenario.scenario();
    let mut opportunities = 0;
    let mut required = 0;
    let mut traffic = Sha256::new().chain_update(b"ridgecast/simulation/traffic/v1");
    hash_value(&mut traffic, &input.observation)?;
    for m in &input.traffic {
        check(cancel)?;
        hash_value(&mut traffic, m)?;
        if m.at_us >= input.observation.start_us {
            opportunities += m.recipients.len() as u32;
            required += u32::from(m.packet == PacketClass::Direct);
        }
    }
    if let Some(id) = selected_message
        && !input.traffic.iter().any(|m| m.id == id)
    {
        return Err(SimError::InvalidMessage(id, "Unknown trace selection"));
    }
    let mut report = SimulationReport {
        replay: None,
        schema: 1,
        scenario_digest: scenario.digest(),
        traffic_digest: traffic.finalize().into(),
        propagation_digest: None,
        terrain: snapshot.uses_terrain(),
        ruleset: input.ruleset,
        seed: input.seed,
        observation: input.observation,
        status: RunStatus::Reached,
        processed_events: 0,
        observed_until_us: 0,
        has_unknown: true,
        first_unknown_us: None,
        summary: Summary {
            opportunities,
            required,
            unknown: opportunities,
            ..Default::default()
        },
        recipients: vec![],
        nodes: vec![],
        selected_message,
        trace_truncated: false,
        trace: vec![],
    };
    let mut execute = || -> Result<(), SimError> {
        let mut state = flood_run(Arc::new(scenario.clone()), snapshot, 0, cancel)?;
        let (model, budget) = state.reporting_model();
        model.indexed = indexed;
        report.propagation_digest = Some(propagation_digest(model.medium(), cancel)?);
        model.collect(Collector::new(input, &report, budget, cancel)?);
        budget.diagnostics.collision_receiver = selected_receiver;
        if publish.is_some() {
            budget.diagnostics.live = Some(LiveBatch::default());
        }
        let until = Tick(input.observation.end_us + input.observation.drain_us);
        report.status = run_until_observed(&mut state, until, cancel, |state| {
            if let Some(publish) = publish.as_deref_mut() {
                let now = state.now().0;
                let (model, budget) = state.reporting_model();
                if let Some(batch) = &mut budget.diagnostics.live
                    && (!batch.events.is_empty() || now == until.0)
                {
                    batch.until_us = now;
                    if model.has_unknown() {
                        // A live display cannot retract earlier observations.
                        for row in &mut batch.events {
                            row.provisional = true;
                        }
                    }
                    batch.events.sort_by_key(|row| row.at_us);
                    publish(std::mem::take(batch))?;
                }
            }
            Ok(())
        })?;
        report.processed_events = state.processed();
        report.observed_until_us = state.now().0;
        if report.status == RunStatus::Reached {
            let (model, budget) = state.reporting_model();
            let collector = model
                .take_report()
                .ok_or(SimError::InvalidInput("Missing report collector"))?;
            collector.finish(&mut report, &mut budget.diagnostics, cancel)?;
            report.has_unknown = model.has_unknown();
        }
        Ok(())
    };
    // Interrupted batches are not safe to inspect. Keep only input counts,
    // terminal status and progress, with no inferred losses or partial model.
    match execute() {
        Ok(()) => {}
        Err(SimError::Exhausted(reason)) => report.status = RunStatus::Incomplete(reason),
        Err(SimError::Canceled) => report.status = RunStatus::Canceled,
        Err(other) => return Err(other),
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::jobs::CancellationToken;
    use crate::simulation::{
        PowerEvidence, ScenarioV1, medium::ReferencePath, prepare, profiles::tests::mixed,
    };

    fn checkins() -> ScenarioV1 {
        let mut s = mixed();
        s.endpoints = (1..=4)
            .map(|id| {
                let mut node = s.endpoints[0].clone();
                node.id = id;
                node
            })
            .collect();
        s.ruleset = 2;
        s.observation.end_us = 50_000_000;
        s.traffic = crate::simulation::traffic::Schedule::import(include_bytes!(
            "fixtures/workloads/checkins.json"
        ))
        .unwrap()
        .messages()
        .to_vec();
        s
    }

    #[test]
    fn simulation_delivery_accounting() {
        let mut paths = vec![];
        for tx in 1..=4 {
            for rx in 1..=4 {
                if tx != rx {
                    let dbm = if matches!((tx, rx), (1, 2) | (2, 1) | (1, 3)) {
                        -100.
                    } else {
                        -140.
                    };
                    paths.push(ReferencePath::new(tx, rx, 300., PowerEvidence::Known(dbm)));
                }
            }
        }
        let evaluate = |s| {
            let scenario = prepare(s)
                .unwrap()
                .with_reference_paths(paths.clone())
                .unwrap();
            run(&scenario, &CancellationToken::new()).unwrap()
        };
        let mut s = checkins();
        let report = evaluate(s.clone());
        let totals = &report.summary;
        let (timely, confirmed, required) = (totals.timely, totals.confirmed, totals.required);
        assert_eq!((timely, confirmed, required), (8, 6, 10));
        assert_eq!(totals.delivery_rate(), Some(0.8));
        assert_eq!(totals.confirmation_rate(), Some(0.6));
        assert_eq!(totals.delivered, 8);
        assert_eq!(totals.retries, Some(4));
        assert_eq!(totals.latency.arrivals, 8);
        assert_eq!(totals.latency.p95_us, Some(57_601));
        assert!(
            report
                .trace
                .iter()
                .any(|row| row.rule == "direct.duplicate")
        );
        s.limits.trace_rows = 1;
        let capped = evaluate(s.clone());
        assert!(capped.trace_truncated);
        assert_eq!(&capped.summary, totals);
        s.observation.end_us = 46_000_000;
        let short = evaluate(s);
        assert_eq!(short.summary.eligible, 9);
        assert_eq!(short.summary.censored, 1);
        let mut unknown = checkins();
        unknown.traffic[9].source = 4;
        unknown.traffic[9].recipients = vec![1];
        let input = study(unknown, |tx, rx| {
            if (tx, rx) == (4, 1) {
                PowerEvidence::Unknown
            } else if matches!((tx, rx), (1, 2) | (2, 1) | (1, 3)) {
                PowerEvidence::Known(-100.)
            } else {
                PowerEvidence::Known(-140.)
            }
        });
        let report = run(&input, &CancellationToken::new()).unwrap();
        assert!(report.has_unknown);
        assert_eq!(report.summary.unknown, 1);
        assert_eq!(report.summary.eligible, 9);
        assert_eq!(report.summary.confirmation_eligible, 9);
        assert_eq!(report.summary.missed, 1);
    }

    fn study(s: ScenarioV1, power: impl Fn(u64, u64) -> PowerEvidence) -> PreparedScenario {
        let mut paths = vec![];
        for tx in &s.endpoints {
            for rx in &s.endpoints {
                if tx.id != rx.id {
                    paths.push(ReferencePath::new(tx.id, rx.id, 300., power(tx.id, rx.id)));
                }
            }
        }
        prepare(s).unwrap().with_reference_paths(paths).unwrap()
    }

    #[test]
    fn simulation_trace_redaction_large_fanout_moves_only_retained_rows() {
        let token = CancellationToken::new();
        let mut input = checkins();
        input.limits.trace_rows = 1;
        let mut report = run(&study(input, |_, _| PowerEvidence::Known(-100.)), &token).unwrap();
        assert_eq!(report.trace.len(), 1);
        let buffer = report.trace.as_ptr();
        let template = report.recipients.remove(0);
        report.recipients = (1..=4096)
            .flat_map(|message| (2..=64).map(move |recipient| (message, recipient)))
            .map(|(message, recipient)| Recipient {
                message: message + 5000,
                recipient,
                ..template.clone()
            })
            .collect();
        report.trace[0].message = 9096;
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            report.take_redacted_trace(&cancelled),
            Err(SimError::Canceled)
        );
        let trace = report.take_redacted_trace(&token).unwrap();
        assert_eq!(trace.as_ptr(), buffer);
        assert_eq!(trace[0].message, 4096);
        assert_eq!(report.recipients.len(), 258_048);
        assert!(report.trace.is_empty());
    }

    #[test]
    fn simulation_delivery_accounting_warmup_unknown() {
        let mut input = checkins();
        input.traffic.truncate(2);
        input.traffic[0].source = 4;
        input.observation.start_us = 4_000_000;
        input.observation.end_us = 10_000_000;
        let evaluate = |warmup| {
            let scenario = study(input.clone(), |tx, rx| match (tx, rx) {
                (4, 2) => warmup,
                (1, 2) | (2, 1) => PowerEvidence::Known(-100.),
                _ => PowerEvidence::Known(-140.),
            });
            run(&scenario, &CancellationToken::new()).unwrap()
        };
        let control = evaluate(PowerEvidence::Known(-140.));
        assert_eq!(control.summary.confirmed, 1);
        let report = evaluate(PowerEvidence::Unknown);
        assert!(report.first_unknown_us.unwrap() < input.observation.start_us);
        assert_eq!(report.summary.unknown, 1);
        let outcome = &report.recipients[0];
        assert_eq!(outcome.delivery, Outcome::Unknown);
        assert_eq!(outcome.confirmation, Some(Outcome::Unknown));
        assert_eq!((outcome.delivered_us, outcome.confirmed_us), (None, None));
        assert!(
            report
                .trace
                .iter()
                .any(|row| row.provisional && row.rule == "mc.direct.confirm")
        );
        let exported = serde_json::to_value(report.redacted()).unwrap();
        for field in ["attempts", "retries"] {
            assert!(exported["summary"][field].is_null());
        }
        assert!(exported["recipients"][0]["attempts"].is_null());
        for node in exported["nodes"].as_array().unwrap() {
            for field in ["airtime_us", "busy_us", "busy_fraction"] {
                assert!(node[field].is_null());
            }
        }
    }

    #[test]
    fn simulation_delivery_accounting_tight_trace_budget() {
        use crate::simulation::limits::Exhaustion;
        let evaluate = |memory_bytes, trace_rows| {
            let mut input = mixed();
            input.limits.memory_bytes = memory_bytes;
            input.limits.trace_rows = trace_rows;
            let scenario = study(input, |_, _| PowerEvidence::Known(-100.));
            run(&scenario, &CancellationToken::new()).unwrap()
        };
        // Locate this target's actual model budget threshold without assuming
        // the size of Rust enums, heap entries or platform-specific padding.
        let (mut low, mut high) = (1, 8 * 1024 * 1024);
        while low < high {
            let mid = (low + high) / 2;
            match evaluate(mid, 0).status {
                RunStatus::Reached => high = mid,
                RunStatus::Incomplete(Exhaustion::Memory) => low = mid + 1,
                other => panic!("Unexpected budget result {other:?}"),
            }
        }
        let silent = evaluate(high + 1, 0);
        let traced = evaluate(high + 1, 100_000);
        assert_eq!(silent.status, RunStatus::Reached);
        assert_eq!(traced.status, silent.status);
        assert!(traced.trace_truncated);
        assert_eq!(traced.summary, silent.summary);
        assert_eq!(traced.recipients, silent.recipients);
        assert_eq!(traced.nodes, silent.nodes);
        assert_eq!(traced.processed_events, silent.processed_events);
        assert_eq!(
            evaluate(high - 1, 100_000).status,
            RunStatus::Incomplete(Exhaustion::Memory)
        );
    }

    #[test]
    fn simulation_delivery_accounting_burst_and_scope() {
        use crate::simulation::{receiver::Loss, trace::Decision};
        let mut s = mixed();
        // The same slot draw as S6's simultaneous mixed-family experiment.
        s.seed = 3;
        let mut other = s.endpoints[3].clone();
        other.id = 6;
        s.endpoints.push(other);
        s.traffic[1].recipients.push(6);
        let input = study(s.clone(), |tx, rx| {
            PowerEvidence::Known(if matches!((tx, rx), (1, 2) | (4, 2) | (4, 5) | (4, 6)) {
                -100.
            } else {
                -140.
            })
        });
        let cancel = CancellationToken::new();
        let report = run_with_snapshot(&input, input.radios(), Some(7), &cancel).unwrap();
        assert_eq!(report.status, RunStatus::Reached);
        assert!(!report.has_unknown);
        assert_eq!(report.summary.opportunities, 3);
        assert_eq!(report.summary.timely, 2);
        assert_eq!(report.summary.attempts, Some(2));
        assert_eq!(report.summary.required, 0);
        assert_eq!(report.summary.fairness, Some(2. / 3.));
        assert_eq!(report.summary.useful_bytes_per_second, Some(4.));
        assert_eq!(report.summary.confirmation_rate(), None);
        let relay = &report.nodes[1];
        assert_eq!(relay.busy_us, Some(56_576));
        assert_eq!(relay.busy_fraction, Some(56_576. / 2_000_000.));
        let mut sources = vec![];
        for row in report
            .trace
            .iter()
            .filter(|r| r.actor == 2 && r.at_us == 1_025)
        {
            if let Decision::Signal {
                power_dbm,
                snr_db,
                sinr_db,
                ..
            } = row.decision
            {
                assert_eq!(power_dbm, Some((-100., -100.)));
                assert_eq!(snr_db, Some((20., 20.)));
                assert!(sinr_db.unwrap().0 < 0.);
                sources.push(row.frame.unwrap().tx);
            }
        }
        assert_eq!(sources, [1, 4]);
        let send = report
            .trace
            .iter()
            .find(|r| r.rule == "access.transmit")
            .unwrap();
        assert!(send.event.is_some());
        assert!(report.trace.iter().any(|r| r.parent_event == send.event
            && matches!(
                r.decision,
                Decision::Radio {
                    outcome: Reception::Lost(Loss::Acquisition),
                    ..
                }
            )));
        assert!(
            report
                .trace
                .iter()
                .all(|r| r.message == 7 || matches!(r.decision, Decision::Signal { .. }))
        );
        let changed = study(s, |_, _| PowerEvidence::Known(-140.));
        let quiet = run(&changed, &cancel).unwrap();
        assert_eq!(report.traffic_digest, quiet.traffic_digest);
        assert_eq!(report.scenario_digest, quiet.scenario_digest);
        assert_ne!(report.propagation_digest, quiet.propagation_digest);
    }

    #[test]
    fn simulation_delivery_accounting_alternative_paths() {
        use crate::simulation::trace::Decision;
        let mut s = mixed();
        s.traffic.pop();
        let input = study(s, |_, _| PowerEvidence::Known(-100.));
        let report = run(&input, &CancellationToken::new()).unwrap();
        assert_eq!(report.summary.delivered, 1);
        let copies: Vec<_> = report
            .trace
            .iter()
            .filter_map(|row| match row.decision {
                Decision::Radio {
                    outcome: Reception::Decoded,
                    ..
                } if row.actor == 3 => row.frame.map(|f| f.tx),
                _ => None,
            })
            .collect();
        assert_eq!(copies, [1, 2]);
        assert!(
            report
                .trace
                .iter()
                .any(|row| row.actor == 3 && row.rule == "mc.seen")
        );
    }

    #[test]
    fn simulation_delivery_accounting_drain_and_unknown() {
        let mut s = mixed();
        s.endpoints.retain(|e| e.id == 1 || e.id == 3);
        s.traffic.pop();
        s.traffic[0].deadline_us = 50_000;
        s.observation.end_us = 50_000;
        s.observation.drain_us = 10_000;
        let cancel = CancellationToken::new();
        let report = run(
            &study(s.clone(), |_, _| PowerEvidence::Known(-100.)),
            &cancel,
        )
        .unwrap();
        assert_eq!(
            (
                report.summary.late,
                report.summary.delivered,
                report.summary.timely
            ),
            (1, 1, 0)
        );
        assert_eq!(report.nodes[0].airtime_us, Some(48_976));
        assert_eq!(report.nodes[1].busy_us, Some(48_975));
        let report = run(&study(s.clone(), |_, _| PowerEvidence::Unknown), &cancel).unwrap();
        assert!(report.has_unknown);
        assert_eq!(report.summary.delivery_rate(), None);
        assert_eq!(report.nodes[1].busy_us, None);
        assert_eq!(report.summary.unknown, 1);
        assert_eq!(report.summary.missed, 0);
        assert!(report.trace.iter().any(|r| r.rule == "rf.unknown_power"));
        s.limits.trace_rows = 0;
        let silent = run(&study(s.clone(), |_, _| PowerEvidence::Unknown), &cancel).unwrap();
        assert!(silent.trace.is_empty());
        assert!(silent.has_unknown);
        assert_eq!(silent.summary, report.summary);
        s.limits.events = 1;
        let incomplete = run(
            &study(s.clone(), |_, _| PowerEvidence::Known(-100.)),
            &cancel,
        )
        .unwrap();
        assert!(matches!(incomplete.status, RunStatus::Incomplete(_)));
        assert_eq!(incomplete.summary.unknown, 1);
        assert!(incomplete.trace.is_empty() && incomplete.recipients.is_empty());
        s.limits.memory_bytes = 1;
        let exhausted = run(&study(s.clone(), |_, _| PowerEvidence::Unknown), &cancel).unwrap();
        assert!(matches!(exhausted.status, RunStatus::Incomplete(_)));
        assert_eq!(exhausted.summary.delivery_rate(), None);
        cancel.cancel();
        assert_eq!(
            run(&study(s, |_, _| PowerEvidence::Unknown), &cancel),
            Err(SimError::Canceled)
        );
    }

    #[test]
    fn simulation_delivery_accounting_schedules_and_redaction() {
        use crate::simulation::traffic::Schedule;
        let mut s = mixed();
        s.ruleset = 2;
        let mut invalid = s.clone();
        invalid.traffic[0].recipients.clear();
        assert!(prepare(invalid).is_err());
        s.observation.start_us = 100_000;
        s.observation.end_us = 9_000_000;
        let mut beacon = s.traffic[0].clone();
        beacon.id = 765432109;
        let mut schedule = Schedule::default();
        schedule.periodic(&beacon, 3, 2_000_000, 9_999, 84).unwrap();
        let ticks: Vec<_> = schedule.messages().iter().map(|m| m.at_us).collect();
        assert!(ticks[0] < 10_000 && ticks[1] >= 2_000_000 && ticks[1] < 2_010_000);
        assert_ne!(ticks[0], ticks[1] - 2_000_000);
        assert!(schedule.periodic(&beacon, 4096, 1, 0, 0).is_err());
        let mut group = s.traffic[1].clone();
        group.at_us = 1_000_000;
        group.deadline_us = 2_000_000;
        schedule.burst(&[group.clone()]).unwrap();
        group.id = 90;
        group.at_us = 3_000_000;
        group.deadline_us = 4_000_000;
        schedule.background(group).unwrap();
        let mut request = checkins().traffic[0].clone();
        request.recipients = vec![3];
        request.at_us = 6_000_000;
        request.deadline_us = 8_000_000;
        schedule.request_reply(request).unwrap();
        let imported = Schedule::import(&serde_json::to_vec(&schedule).unwrap()).unwrap();
        assert_eq!(imported, schedule);
        assert!(Schedule::import(br#"{"schema":1,"traffic":[],"secret":"bad"}"#).is_err());
        let a = schedule.prepare_for(s.clone()).unwrap();
        s.seed += 1;
        let b = imported.prepare_for(s).unwrap();
        assert_eq!(a.scenario().traffic, b.scenario().traffic);
        let mut s = a.scenario().clone();
        s.endpoints[0].id = 987654321;
        for m in &mut s.traffic {
            if m.source == 1 {
                m.source = 987654321;
            }
        }
        let input = study(s, |_, _| PowerEvidence::Known(-100.));
        let result = run(&input, &CancellationToken::new()).unwrap();
        assert_eq!(result.summary.opportunities, 4);
        assert_eq!(result.summary.required, 1);
        assert_eq!(result.summary.confirmed, 1);
        assert_eq!(result.summary.retries, Some(0));
        assert!(result.trace.iter().any(|r| r.message == 90));
        let json = serde_json::to_string(&result.redacted()).unwrap();
        assert!(!json.contains("76543210") && !json.contains("987654321"));
    }
}
