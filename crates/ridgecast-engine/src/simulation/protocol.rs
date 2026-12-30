//! Independent flood and direct policies and their clock adapter.
//! Policy input is local. No access to the medium, recipient list or future traffic.

use super::scenario::{CompanionRetry, DirectSettings};
use super::{EncodedFrame, RadioId, SimError, Tick, profiles::PacketClass};
mod direct;
use direct::Alarm;
pub use direct::{AttemptId, Body, Direct, DirectOutcome, FrameId, MessageId, Route};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Path {
    hashes: [u8; 63],
    count: u8,
}

impl Default for Path {
    fn default() -> Self {
        Self {
            hashes: [0; 63],
            count: 0,
        }
    }
}

impl Path {
    pub fn bytes(&self) -> &[u8] {
        &self.hashes[..usize::from(self.count)]
    }

    pub fn append(&mut self, hash: u8) -> Option<()> {
        *self.hashes.get_mut(usize::from(self.count))? = hash;
        self.count += 1;
        Some(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Header {
    Direct(Direct),
    /// Supplied opaque first eight digest bytes over type and payload.
    Group {
        hash: u64,
        path: Path,
    },
    Broadcast {
        sender: RadioId,
        id: u32,
        relay: u8,
        start: u8,
        left: u8,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    pub header: Header,
    pub channel: u64,
    pub bytes: u16,
}

impl Packet {
    pub fn frame(self) -> Result<EncodedFrame, SimError> {
        match self.header {
            Header::Direct(d) => d.frame(self.bytes),
            Header::Group { path, .. } => {
                EncodedFrame::for_packet(PacketClass::GroupFlood, self.bytes, path.count.into())
            }
            Header::Broadcast { .. } => {
                EncodedFrame::for_packet(PacketClass::Broadcast, self.bytes, 0)
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ProtocolEvent {
    Create(Packet),
    Decoded(Packet),
    DirectCreate(Packet, CompanionRetry, Option<u8>),
    LocalTimer(Packet, CompanionRetry),
    OverheardForward(Packet),
    PathReply(Packet),
    Acknowledgment(Packet),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NodeContext {
    /// Local reliable-send timer, distinct from a queued radio copy.
    pub awaiting: bool,
    pub at: Tick,
    pub draw: u32,
    pub snr_db: i8,
    pub utilization: u8,
    /// Override the local airtime estimate only during a hand trace replay.
    pub estimate_ms: Option<u64>,
    /// This node's queued copy of this identity, if any.
    pub pending: Option<Header>,
}

/// Install or replace a local eligibility timer as part of the queue action.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Timer {
    pub delay_us: u64,
    pub bounds_us: [u64; 2],
    pub priority: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum Op {
    Arm(u64, CompanionRetry),
    Implicit,
    Confirm,
    Timeout,
    Stop,
    Duplicate,
    Learn,
    Deliver,
    Queue(Timer),
    Amend(Timer),
    Cancel,
    Drop,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Action {
    pub rule: &'static str,
    pub packet: Packet,
    pub op: Op,
}

pub trait Protocol {
    fn step(&mut self, event: ProtocolEvent, ctx: &NodeContext) -> Vec<Action>;

    /// Commit local send state only after the queue accepted the packet.
    fn admitted(&mut self, _packet: Packet) {}
}

#[cfg(test)]
mod direct_tests;
mod meshcore;
mod meshtastic;
use super::{
    AccessDecision, AccessPolicy, AccessScheduler, Medium, PreparedScenario, RadioEvent, RadioMode,
    RadioSnapshot, Reception, ReceptionEvent, RunState,
    access::{AccessRecord, Request},
    clock::{Context, Event, EventKey, Kind, RadioModel},
    limits::Budget,
    medium::{ArrivalIndex, Background, Emission},
    profiles::Firmware,
    propagation::build_run_medium,
    random::{DrawKey, Draws, Purpose},
    report::Collector,
    trace::{Frame, Origin},
};
use crate::analysis::jobs::CancellationToken;
use std::sync::Arc;

const ACCESS: AccessPolicy = AccessPolicy {
    cad_us: 1_024,
    threshold_dbm: -112.,
    miss_ppm: 0,
    slot_us: 1_000,
    backoff_slots: 4,
    busy_retries: 8,
    turnaround_us: 500,
    airtime_limit_us: 600_000_000,
    capacity: 64,
};
const BACKGROUND: Background = Background::ResidualDbm(-120.);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Detail {
    Policy(Action),
    Access(AccessDecision),
    Radio(ReceptionEvent),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    pub at: Tick,
    pub actor: RadioId,
    pub message: MessageId,
    pub attempt: AttemptId,
    /// The actual emission or the incoming frame that triggered this decision.
    pub frame: Option<FrameId>,
    pub detail: Detail,
}

#[derive(Default)]
struct Trace {
    report: Option<Collector>,
    outcomes: Vec<DirectOutcome>,
    rows: Vec<Row>,
    limit: usize,
    truncated: bool,
    unknown: bool,
}

impl Trace {
    fn record(
        &mut self,
        cx: &mut Context<'_>,
        actor: RadioId,
        message: u64,
        packet: Packet,
        frame: Option<(FrameId, u32)>,
        detail: Detail,
    ) -> Result<(), SimError> {
        if matches!(
            detail,
            Detail::Radio(ReceptionEvent {
                outcome: Reception::Unknown,
                ..
            }) | Detail::Access(AccessDecision::UnknownCad)
        ) {
            self.unknown = true;
        }
        let at = match detail {
            Detail::Radio(r) => r.at,
            _ => cx.at(),
        };
        let row = Row {
            at,
            actor,
            message,
            attempt: packet.attempt(),
            frame: frame.map(|(id, _)| id),
            detail,
        };
        #[cfg(test)]
        super::oracle_tests::observe(|| {
            super::oracle_tests::Decision::Action(Box::new((row, packet)))
        });
        if let Some(report) = &mut self.report {
            let parent = frame
                .map(|(_, event)| event)
                .filter(|&id| cx.event().is_none_or(|event| event.id != id));
            return report.observe(row, packet, parent, cx);
        }
        if self.rows.len() >= self.limit {
            self.truncated = true;
            return Ok(());
        }
        cx.push(&mut self.rows, row)
    }
}

#[derive(Clone, Copy)]
struct Queued {
    message: u64,
    packet: Packet,
    due: Option<Tick>,
    priority: u8,
    received_from: Option<u32>,
}

#[derive(Clone, Copy)]
struct Flight {
    event: u32,
    emission: Emission,
    message: u64,
    packet: Packet,
    last_arrival: Tick,
}

struct Node {
    alarms: Vec<Alarm>,
    actor: RadioId,
    policy: Box<dyn Protocol + Send>,
    access: AccessScheduler,
    pending: Vec<Queued>,
    decoded: Option<(Flight, i8)>,
    busy_us: u64,
    unknown_busy: bool,
}

impl Node {
    fn remove(&mut self, message: u64) -> Result<Queued, SimError> {
        let i = self
            .pending
            .iter()
            .position(|e| e.message == message)
            .ok_or(SimError::InvalidInput("No pending flood"))?;
        Ok(self.pending.remove(i))
    }

    fn step(
        &mut self,
        message: u64,
        event: ProtocolEvent,
        snr_db: i8,
        incoming: Option<(FrameId, u32)>,
        cx: &mut Context<'_>,
        trace: &mut Trace,
    ) -> Result<(), SimError> {
        cx.checkpoint(160 + (self.pending.len() + self.alarms.len()) as u64)?;
        let actor = self.actor;
        let pending = self
            .pending
            .iter()
            .find(|q| q.message == message)
            .map(|q| q.packet.header);
        let ctx = NodeContext {
            awaiting: self
                .alarms
                .iter()
                .any(|a| matches!(a.packet.header,Header::Direct(d) if d.id==message)),
            pending,
            at: cx.at(),
            snr_db,
            estimate_ms: None,
            utilization: (self.busy_us * 100 / cx.at().0.max(1)).min(100) as u8,
            draw: cx.draws().draw(DrawKey {
                actor,
                packet: message,
                attempt: u64::from(event.packet().attempt().0)
                    + u64::from(matches!(event, ProtocolEvent::LocalTimer(..))),
                purpose: Purpose::Protocol,
                index: u64::from(pending.is_some()),
            }) as u32,
        };
        meshtastic::defer_alarms(actor, &mut self.alarms, event, cx)?;
        let actions = self.policy.step(event, &ctx);
        let needs_alarm = actions.iter().any(|a| matches!(a.op, Op::Arm(..)));
        for mut action in actions {
            if matches!(action.op, Op::Queue(_))
                && matches!(action.packet.header,Header::Direct(Direct{from,body:Body::Ack,route:Route::Mt{..},..}) if from==actor)
            {
                meshtastic::defer_alarms(
                    actor,
                    &mut self.alarms,
                    ProtocolEvent::Create(action.packet),
                    cx,
                )?;
            }
            if let Some(outcome) = trace.outcome(message) {
                match action.op {
                    Op::Deliver if outcome.delivered.is_some() => {
                        action.op = Op::Duplicate;
                        action.rule = "direct.duplicate";
                    }
                    Op::Deliver => outcome.delivered = Some(cx.at()),
                    Op::Implicit => {
                        outcome.implicit.get_or_insert(cx.at());
                    }
                    Op::Confirm => {
                        outcome.confirmed.get_or_insert(cx.at());
                    }
                    Op::Timeout => outcome.timed_out = Some(cx.at()),
                    _ => {}
                }
            }
            trace.record(
                cx,
                actor,
                message,
                action.packet,
                incoming,
                Detail::Policy(action),
            )?;
            if matches!(action.op, Op::Implicit | Op::Confirm | Op::Stop) {
                self.alarms.retain(
                    |alarm| !matches!(alarm.packet.header,Header::Direct(d) if d.id==message),
                );
                if self.pending.iter().any(|q| {
                    q.message == message
                        && matches!(
                            q.packet.header,
                            Header::Direct(Direct {
                                body: Body::Data,
                                ..
                            })
                        )
                }) && self.remove(message)?.due.is_none()
                {
                    self.access.cancel_waiting(message)?;
                }
            }
            if let Op::Arm(delay, retry) = action.op {
                self.alarms.retain(
                    |alarm| !matches!(alarm.packet.header,Header::Direct(d) if d.id==message),
                );
                let at = cx.at().checked_add(delay)?;
                self.alarms.push(Alarm {
                    at,
                    interval_us: delay,
                    packet: action.packet,
                    retry,
                });
                cx.schedule(EventKey {
                    at,
                    kind: Kind::Retry,
                    actor,
                    transmission: message,
                })?;
            }
            if matches!(action.op, Op::Amend(_) | Op::Cancel) && self.remove(message)?.due.is_none()
            {
                self.access.cancel_waiting(message)?;
            }
            if let Op::Queue(timer) | Op::Amend(timer) = action.op {
                if self.pending.len() >= usize::from(ACCESS.capacity)
                    || (needs_alarm
                        && !ctx.awaiting
                        && self.alarms.len() >= usize::from(ACCESS.capacity))
                    || self.pending.iter().any(|q| q.message == message)
                {
                    trace.record(
                        cx,
                        actor,
                        message,
                        action.packet,
                        incoming,
                        Detail::Access(AccessDecision::Drop(super::access::Reason::Full)),
                    )?;
                    // The paired timeout belongs only to an admitted send.
                    break;
                }
                let due = cx.at().checked_add(timer.delay_us)?;
                // Lower path counts get earlier service. S5 uses larger values first.
                let priority = u8::MAX - timer.priority;
                self.pending.push(Queued {
                    message,
                    packet: action.packet,
                    due: Some(due),
                    priority,
                    received_from: incoming.map(|(_, event)| event),
                });
                self.policy.admitted(action.packet);
                cx.schedule(EventKey {
                    at: due,
                    kind: Kind::Timer,
                    actor,
                    transmission: message,
                })?;
            }
        }
        Ok(())
    }

    fn begin(&mut self, cx: &mut Context<'_>) -> Result<(), SimError> {
        cx.checkpoint(1 + self.pending.len() as u64)?;
        if let Some((transmission, at)) = self.access.begin(cx.at())? {
            cx.schedule(EventKey {
                at,
                kind: Kind::Access,
                actor: self.actor,
                transmission,
            })?;
        }
        Ok(())
    }

    fn timer(&mut self, cx: &mut Context<'_>) -> Result<(), SimError> {
        let at = cx.at();
        let radio = &mut self.access.receiver.radio;
        if radio.mode_at(at)? == RadioMode::Standby {
            radio.transition(at, RadioEvent::Receive)?;
        }
        // Batch all local entries due now, even when this wake-up belonged
        // to a canceled or replaced copy. Eligibility is authoritative.
        for q in &mut self.pending {
            if q.due.is_some_and(|due| due <= at) {
                cx.checkpoint(u64::from(ACCESS.capacity))?;
                let request = Request {
                    transmission: q.message,
                    frame: q.packet.frame()?,
                    priority: q.priority,
                    // Application deadlines are evaluation cutoffs, not queue expiry.
                    expires: Tick(u64::MAX),
                };
                if !self
                    .access
                    .enqueue_indexed(at, request, q.packet.access_index())?
                    .is_empty()
                {
                    return Err(SimError::InvalidInput("Inconsistent flood queue"));
                }
                q.due = None;
            }
        }
        self.begin(cx)
    }
}

/// Worker-side reference model. The bounded detail trace is diagnostic only.
/// Neither queueing nor reception depends on retained rows.
pub struct Flood {
    pub(super) indexed: bool,
    input: Arc<PreparedScenario>,
    medium: Arc<Medium>,
    nodes: Vec<Node>,
    flights: Vec<Flight>,
    trace: Trace,
}

/// Build against this scenario's snapshot with reference or terrain paths.
/// Each run budgets its directional medium even when sharing a captured one.
pub fn flood_run(
    input: Arc<PreparedScenario>,
    snapshot: RadioSnapshot<'_>,
    trial: u64,
    cancel: &CancellationToken,
) -> Result<RunState<Flood>, SimError> {
    if snapshot.endpoints() != input.radios().endpoints() {
        return Err(SimError::InvalidInput(
            "Snapshot differs from prepared radios",
        ));
    }
    let scenario = input.scenario();
    cancel.check().map_err(|_| SimError::Canceled)?;
    for endpoint in snapshot.endpoints() {
        if endpoint.selectable_profile().is_none()
            || (scenario.ruleset == 2 && !endpoint.direct_capabilities().fixture_verified)
        {
            return Err(SimError::InvalidEndpoint(
                endpoint.id,
                "Unverified protocol policy",
            ));
        }
    }
    let mut budget = Budget::new(scenario.limits);
    let medium = build_run_medium(&snapshot, cancel, &mut budget)?;
    let model = Flood {
        indexed: false,
        input: input.clone(),
        medium,
        nodes: vec![],
        flights: vec![],
        trace: Trace {
            limit: scenario.limits.trace_rows as usize,
            ..Default::default()
        },
    };
    let mut state = RunState::with_budget(input.clone(), trial, model, budget);
    state.schedule(EventKey {
        actor: scenario.endpoints[0].id,
        at: Tick(0),
        kind: Kind::Initialize,
        transmission: 0,
    })?;
    for m in &scenario.traffic {
        cancel.check().map_err(|_| SimError::Canceled)?;
        state.schedule(EventKey {
            at: Tick(m.at_us),
            kind: Kind::Create,
            actor: m.source,
            transmission: m.id,
        })?;
    }
    Ok(state)
}

impl Flood {
    pub(super) fn medium(&self) -> &Medium {
        &self.medium
    }
    pub(super) fn collect(&mut self, collector: Collector) {
        self.trace.report = Some(collector);
    }
    pub(super) fn take_report(&mut self) -> Option<Collector> {
        self.trace.report.take()
    }
    pub fn trace(&self) -> &[Row] {
        &self.trace.rows
    }
    pub fn trace_truncated(&self) -> bool {
        self.trace.truncated
    }
    pub fn has_unknown(&self) -> bool {
        self.trace.unknown
    }
    pub fn airtime_us(&self, actor: RadioId) -> Option<u64> {
        Some(self.nodes.get(self.index(actor).ok()?)?.access.airtime_us())
    }
    pub fn busy_us(&self, actor: RadioId) -> Option<u64> {
        let node = self.nodes.get(self.index(actor).ok()?)?;
        (!node.unknown_busy).then_some(node.busy_us)
    }

    fn index(&self, actor: RadioId) -> Result<usize, SimError> {
        self.nodes
            .binary_search_by_key(&actor, |n| n.actor)
            .map_err(|_| SimError::InvalidEndpoint(actor, "Missing flood radio"))
    }

    fn initialize(&mut self, cx: &mut Context<'_>) -> Result<(), SimError> {
        for m in &self.input.scenario().traffic {
            cx.checkpoint(1)?;
            if m.packet == PacketClass::Direct {
                cx.push(
                    &mut self.trace.outcomes,
                    DirectOutcome {
                        message: m.id,
                        ..Default::default()
                    },
                )?;
            }
        }
        self.trace.outcomes.sort_unstable_by_key(|o| o.message);
        // Bounded scratch for one slice, its receptions and a policy response.
        cx.reserve_bytes(super::limits::RECEIVER_SCRATCH as u64)?;
        for (index, node) in self.input.radios().endpoints().iter().enumerate() {
            cx.checkpoint(1 + node.initial_seen.len() as u64)?;
            let actor = node.id;
            let channel = node
                .radio
                .ok_or(SimError::InvalidEndpoint(actor, "Missing radio"))?
                .channel;
            let capacity = usize::from(ACCESS.capacity);
            let alarm_capacity = if self.trace.outcomes.is_empty() {
                0
            } else {
                capacity
            };
            cx.reserve_bytes((alarm_capacity * size_of::<Alarm>()) as u64)?;
            cx.reserve_bytes(
                AccessScheduler::queue_bytes(ACCESS) + (capacity * size_of::<Queued>()) as u64,
            )?;
            let policy: Box<dyn Protocol + Send> = match node.firmware {
                Firmware::MeshCore118 => {
                    cx.reserve_bytes(size_of::<meshcore::Policy>() as u64)?;
                    Box::new(
                        meshcore::Policy::new(node.role, channel, actor, &node.initial_seen)
                            .with_study_group_listener(self.input.repeater_group_listeners[index]),
                    )
                }
                Firmware::Meshtastic2716 => {
                    cx.reserve_bytes(size_of::<meshtastic::Policy>() as u64)?;
                    Box::new(meshtastic::Policy::new(
                        actor,
                        node.role,
                        channel,
                        &node.initial_seen,
                    ))
                }
            };
            cx.push(
                &mut self.nodes,
                Node {
                    alarms: Vec::with_capacity(alarm_capacity),
                    actor,
                    policy,
                    access: AccessScheduler::new(actor, ACCESS)?,
                    pending: Vec::with_capacity(capacity),
                    decoded: None,
                    busy_us: 0,
                    unknown_busy: false,
                },
            )?;
        }
        Ok(())
    }
}

impl RadioModel for Flood {
    type Decision = AccessRecord;

    fn integrate(
        &mut self,
        actor: RadioId,
        mut from: Tick,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError> {
        let index = self.index(actor)?;
        let count = self.nodes.len();
        let node = &mut self.nodes[index];
        // Every remote arrival end wakes S2. At most one frame per remote
        // radio intersects this half-open interval, even over long paths.
        let mut emissions = Vec::with_capacity(count);
        let mut origins = Vec::new();
        for flight in &self.flights {
            cx.checkpoint(1)?;
            let e = flight.emission;
            if e.tx != actor {
                let arrival = self.medium.arrival(actor, e)?;
                if arrival.end > from && arrival.start < cx.at() {
                    emissions.push(e);
                    if cx.diagnostics().enabled() {
                        origins.push(Origin {
                            message: flight.message,
                            attempt: flight.packet.attempt().0,
                            part: flight.packet.into(),
                            frame: Frame {
                                tx: e.tx,
                                start_us: e.start.0,
                            },
                            event: flight.event,
                        });
                    }
                }
            }
        }
        let start = from;
        let mut index_by_time = None;
        while from < cx.at() {
            // Keep the oracle's work debit even when several slices share an index.
            cx.checkpoint(1 + (emissions.len() * emissions.len()) as u64)?;
            if self.indexed && from == start && emissions.len() > 1 {
                index_by_time = ArrivalIndex::build(
                    &self.medium,
                    actor,
                    from..cx.at(),
                    &emissions,
                    BACKGROUND,
                )?;
            }
            let exact;
            let slice = if let Some(arrivals) = &mut index_by_time {
                arrivals.advance(from)
            } else {
                exact = self
                    .medium
                    .slice(actor, from..cx.at(), &emissions, BACKGROUND)?;
                &exact
            };
            let transmitting = node.access.receiver.radio.mode_at(from)? == RadioMode::Transmit;
            let busy = if transmitting {
                Some(true)
            } else {
                match slice.noise_bounds_dbm(None) {
                    Some((low, _)) if low >= ACCESS.threshold_dbm => Some(true),
                    Some((_, high)) if high < ACCESS.threshold_dbm => Some(false),
                    _ => {
                        node.unknown_busy = true;
                        self.trace.unknown = true;
                        None
                    }
                }
            };
            if busy == Some(true) {
                node.busy_us += slice.interval.end.0 - from.0;
            }
            #[cfg(test)]
            super::oracle_tests::observe(|| {
                super::oracle_tests::Decision::Interval(slice.clone(), busy, transmitting)
            });
            if let Some(report) = &mut self.trace.report {
                report.interval(index, slice, busy, transmitting);
                cx.diagnostics().signals(slice, &origins)?;
            }
            from = slice.interval.end;
            for event in node.access.integrate(slice, cx)? {
                let flight = flight_for(&self.flights, &self.medium, event, cx)?;
                self.trace.record(
                    cx,
                    actor,
                    flight.message,
                    flight.packet,
                    Some((flight.id(), flight.event)),
                    Detail::Radio(event),
                )?;
                if event.outcome == Reception::Decoded {
                    let snr = slice
                        .sinr_bounds_db(event.tx)
                        .map(|(lo, hi)| (lo.clamp(-20., 10.) as i8, hi.clamp(-20., 10.) as i8));
                    let Some((low, high)) = snr else {
                        self.trace.unknown = true;
                        if let Some(report) = &mut self.trace.report {
                            report.uncertain(event.at.0);
                        }
                        continue;
                    };
                    if low != high
                        && matches!(
                            flight.packet.header,
                            Header::Broadcast { .. }
                                | Header::Direct(Direct {
                                    route: Route::Mt { .. },
                                    ..
                                })
                        )
                    {
                        self.trace.unknown = true;
                        if let Some(report) = &mut self.trace.report {
                            report.uncertain(event.at.0);
                        }
                    }
                    node.decoded = Some((flight, low));
                }
            }
        }
        Ok(())
    }

    fn process(&mut self, event: Event, cx: &mut Context<'_>) -> Result<(), SimError> {
        let key = event.key;
        if key.kind == Kind::Initialize {
            return self.initialize(cx);
        }
        let i = self.index(key.actor)?;
        let node = &mut self.nodes[i];
        match key.kind {
            Kind::EndTx => {
                // The radio remains in turnaround until the ready timer.
                if node.access.receiver.radio.mode_at(cx.at())? != RadioMode::Turnaround {
                    return Err(SimError::InvalidInput("Unexpected flood TX end"));
                }
            }
            Kind::EndRx => {
                if let Some((flight, _)) = node.decoded
                    && flight.emission.tx == key.transmission
                {
                    cx.schedule(EventKey {
                        kind: Kind::Decode,
                        transmission: flight.message,
                        ..key
                    })?;
                }
                cx.checkpoint(self.flights.len() as u64)?;
                self.flights.retain(|f| f.last_arrival > cx.at());
            }
            Kind::Decode => {
                let (flight, snr) = node
                    .decoded
                    .take()
                    .ok_or(SimError::InvalidInput("Missing completed reception"))?;
                node.step(
                    flight.message,
                    flight.packet.received(key.actor),
                    snr,
                    Some((flight.id(), flight.event)),
                    cx,
                    &mut self.trace,
                )?;
            }
            Kind::Create => {
                let traffic = &self.input.scenario().traffic;
                let message = traffic
                    .binary_search_by_key(&(key.at.0, key.transmission), |m| (m.at_us, m.id))
                    .ok()
                    .and_then(|i| traffic.get(i))
                    .filter(|m| m.source == key.actor)
                    .ok_or(SimError::InvalidInput("Unknown source event"))?;
                let header = match message.packet {
                    PacketClass::GroupFlood => Header::Group {
                        hash: message.id,
                        path: Path::default(),
                    },
                    PacketClass::Broadcast => Header::Broadcast {
                        sender: key.actor,
                        id: message.id as u32,
                        relay: 0,
                        start: 3,
                        left: 3,
                    },
                    PacketClass::Direct => Direct::create(message)?,
                };
                let channel = self.input.scenario().endpoints[i]
                    .radio
                    .ok_or(SimError::InvalidInput("Missing radio"))?
                    .channel;
                let packet = Packet {
                    header,
                    channel,
                    bytes: message.payload_bytes,
                };
                node.step(
                    message.id,
                    match message.direct {
                        Some(DirectSettings::MeshCore { retry, .. }) => {
                            ProtocolEvent::DirectCreate(packet, retry, None)
                        }
                        Some(DirectSettings::Meshtastic { next_hop }) => {
                            ProtocolEvent::DirectCreate(packet, CompanionRetry::None, next_hop)
                        }
                        None => ProtocolEvent::Create(packet),
                    },
                    0,
                    None,
                    cx,
                    &mut self.trace,
                )?;
            }
            Kind::Retry => {
                cx.checkpoint((node.alarms.len() + node.pending.len()) as u64)?;
                if let Some(i) = node.alarms.iter().position(|a| {
                    a.at == cx.at()
                        && matches!(a.packet.header, Header::Direct(d) if d.id==key.transmission)
                }) {
                    // Never spend a retry on an unsent copy. Keep the same
                    // attempt and wait another local interval while queued
                    // (including CAD/backoff) or unable to admit a retry.
                    let alarm = node.alarms[i];
                    let retry_blocked = node.pending.len() >= usize::from(ACCESS.capacity)
                        && matches!(alarm.packet.header, Header::Direct(d) if d.will_retry(key.actor, alarm.retry));
                    if retry_blocked || node.pending.iter().any(|q| q.message == key.transmission) {
                        let alarm = &mut node.alarms[i];
                        alarm.at = cx.at().checked_add(alarm.interval_us)?;
                        self.trace.record(
                            cx,
                            key.actor,
                            key.transmission,
                            alarm.packet,
                            None,
                            Detail::Policy(Action {
                                packet: alarm.packet,
                                rule: "direct.wait_queue",
                                op: Op::Arm(alarm.interval_us, alarm.retry),
                            }),
                        )?;
                        return cx.schedule(EventKey {
                            at: alarm.at,
                            ..key
                        });
                    }
                    let alarm = node.alarms.swap_remove(i);
                    node.step(
                        key.transmission,
                        ProtocolEvent::LocalTimer(alarm.packet, alarm.retry),
                        0,
                        None,
                        cx,
                        &mut self.trace,
                    )?;
                }
            }
            Kind::Timer => node.timer(cx)?,
            _ => return Err(SimError::InvalidInput("Unexpected flood event")),
        }
        Ok(())
    }

    fn decide(&self, event: Event, draws: Draws) -> Result<AccessRecord, SimError> {
        self.nodes[self.index(event.key.actor)?]
            .access
            .decide(event.key.at, draws)
    }

    fn apply(
        &mut self,
        event: Event,
        record: AccessRecord,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError> {
        let key = event.key;
        let i = self.index(key.actor)?;
        let node = &mut self.nodes[i];
        node.access.apply(record)?;
        let message = record.transmission();
        let queued = node
            .pending
            .iter()
            .find(|q| q.message == message)
            .ok_or(SimError::InvalidInput("Missing transmission"))?;
        let packet = queued.packet;
        let frame = if let AccessDecision::Transmit { emission, .. } = record.decision() {
            if let Header::Direct(d) = packet.header
                && d.from == key.actor
                && d.body == Body::Data
                && let Some(outcome) = self.trace.outcome(message)
            {
                outcome.attempts += 1;
            }
            Some((
                FrameId {
                    tx: emission.tx,
                    start: emission.start,
                },
                queued.received_from.unwrap_or(event.id),
            ))
        } else {
            None
        };
        self.trace.record(
            cx,
            key.actor,
            message,
            packet,
            frame,
            Detail::Access(record.decision()),
        )?;
        match record.decision() {
            AccessDecision::Transmit {
                emission, ready, ..
            } => {
                let queued = node.remove(message)?;
                cx.schedule(EventKey {
                    at: emission.end,
                    kind: Kind::EndTx,
                    ..key
                })?;
                cx.schedule(EventKey {
                    at: ready,
                    kind: Kind::Timer,
                    ..key
                })?;
                let mut last_arrival = emission.end;
                for remote in &self.nodes {
                    if remote.actor == key.actor {
                        continue;
                    }
                    let at = self.medium.arrival(remote.actor, emission)?.end;
                    last_arrival = last_arrival.max(at);
                    cx.schedule(EventKey {
                        at,
                        kind: Kind::EndRx,
                        actor: remote.actor,
                        transmission: key.actor,
                    })?;
                }
                cx.push(
                    &mut self.flights,
                    Flight {
                        event: event.id,
                        emission,
                        message,
                        packet: queued.packet,
                        last_arrival,
                    },
                )?;
            }
            AccessDecision::Defer { retry_at, .. } => {
                cx.schedule(EventKey {
                    at: retry_at,
                    kind: Kind::Timer,
                    ..key
                })?;
                node.begin(cx)?;
            }
            AccessDecision::UnknownCad | AccessDecision::Drop(_) => {
                node.remove(message)?;
                node.begin(cx)?;
            }
        }
        Ok(())
    }

    fn recompute(&mut self, actor: RadioId, cx: &mut Context<'_>) -> Result<(), SimError> {
        let i = self.index(actor)?;
        if let Some(event) = self.nodes[i].access.receiver.recompute(cx.at())? {
            let flight = flight_for(&self.flights, &self.medium, event, cx)?;
            self.trace.record(
                cx,
                actor,
                flight.message,
                flight.packet,
                Some((flight.id(), flight.event)),
                Detail::Radio(event),
            )?;
        }
        Ok(())
    }
}

fn flight_for(
    flights: &[Flight],
    medium: &Medium,
    event: ReceptionEvent,
    cx: &mut Context<'_>,
) -> Result<Flight, SimError> {
    cx.checkpoint(flights.len() as u64)?;
    for flight in flights {
        if flight.emission.tx == event.tx
            && medium.arrival(event.rx, flight.emission)?.start == event.arrival
        {
            return Ok(*flight);
        }
    }
    Err(SimError::InvalidInput("Missing arriving flood"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::{
        RadioId, Tick,
        profiles::{Firmware, Role},
    };
    use serde_json::{Value, json};
    use std::collections::BTreeMap;

    // Compare the entire ordered action list, including extra or missing actions.
    fn replay<P: Protocol>(
        firmware: Firmware,
        fixture: &str,
        new: impl Fn(RadioId, Role, &Value) -> P,
    ) -> BTreeMap<u64, Header> {
        let trace: Value = serde_json::from_str(fixture).unwrap();
        assert_eq!(trace["revision"], firmware.revision());
        let input = &trace["input"];
        assert_eq!(input["initial_seen"], json!([]));
        let number = |v: &Value| v.as_u64().unwrap();
        let mut policies = BTreeMap::new();
        let mut pending = BTreeMap::new();
        let mut actual = vec![];
        for (event, row) in input["events"].as_array().unwrap().iter().enumerate() {
            let actor = number(&row["node"]);
            let role = serde_json::from_value(row["role"].clone()).unwrap();
            let policy = policies
                .entry(actor)
                .or_insert_with(|| new(actor, role, input));
            let identity = &input["identity"];
            let (header, bytes) = match firmware {
                Firmware::MeshCore118 => {
                    assert_eq!(input["path_hash_bytes"], 1);
                    assert_eq!(input["unscoped"], true);
                    let mut path = Path::default();
                    for item in row["path"].as_array().into_iter().flatten() {
                        path.append(number(item) as u8).unwrap();
                    }
                    (
                        Header::Group {
                            hash: number(identity),
                            path,
                        },
                        number(&input["sender_prefix_and_text_bytes"]),
                    )
                }
                Firmware::Meshtastic2716 => {
                    assert_eq!(input["rebroadcast"], "all");
                    assert_eq!(input["transport"], "lora");
                    (
                        Header::Broadcast {
                            sender: number(&identity[0]),
                            id: number(&identity[1]) as u32,
                            relay: row["relay"].as_u64().unwrap_or_default() as u8,
                            start: number(&input["hop_start"]) as u8,
                            left: number(&row["hop_limit"]) as u8,
                        },
                        number(&input["encoded_payload_bytes"]),
                    )
                }
            };
            let packet = Packet {
                header,
                channel: number(&input["channel"]),
                bytes: bytes as u16,
            };
            let ctx = NodeContext {
                awaiting: false,
                at: Tick(number(&row["at_us"])),
                draw: row["draw"].as_u64().unwrap_or_default() as u32,
                estimate_ms: row["estimate_ms"].as_u64(),
                snr_db: row["snr_db"].as_i64().unwrap_or_default() as i8,
                utilization: row["utilization_percent"].as_u64().unwrap_or_default() as u8,
                pending: pending.get(&actor).copied(),
            };
            let stimulus = match row["event"].as_str().unwrap() {
                "create" => ProtocolEvent::Create(packet),
                "decode" => ProtocolEvent::Decoded(packet),
                _ => panic!(),
            };
            for action in policy.step(stimulus, &ctx) {
                let packet = action.packet;
                let mut out = json!({"event":event, "rule":action.rule});
                match packet.header {
                    Header::Direct(_) => panic!(),
                    Header::Group { hash, path } => {
                        out["identity"] = json!(hash);
                        out["path"] = json!(path.bytes());
                    }
                    Header::Broadcast { sender, id, .. } => out["identity"] = json!([sender, id]),
                }
                out["action"] = match action.op {
                    Op::Arm(..)
                    | Op::Confirm
                    | Op::Implicit
                    | Op::Timeout
                    | Op::Duplicate
                    | Op::Stop
                    | Op::Learn => panic!(),
                    Op::Deliver => json!("deliver"),
                    Op::Drop if firmware == Firmware::Meshtastic2716 => json!("drop_duplicate"),
                    Op::Drop => json!("drop"),
                    Op::Cancel => {
                        assert!(pending.remove(&actor).is_some());
                        json!("cancel")
                    }
                    Op::Amend(_) => panic!(),
                    Op::Queue(timer) => {
                        assert!(pending.insert(actor, packet.header).is_none());
                        out["bytes"] = json!(packet.frame().unwrap().payload_bytes().unwrap());
                        out["delay_us"] = json!(timer.delay_us);
                        if timer.bounds_us != [0, 0] {
                            out["delay_bounds_us"] = json!(timer.bounds_us);
                        }
                        match packet.header {
                            Header::Direct(_) => panic!(),
                            Header::Group { .. } => out["priority"] = json!(timer.priority),
                            Header::Broadcast {
                                relay, start, left, ..
                            } => {
                                out["relay"] = json!(relay);
                                out["hop_start"] = json!(start);
                                out["hop_limit"] = json!(left);
                            }
                        }
                        json!("queue")
                    }
                };
                actual.push(out);
            }
        }
        assert_eq!(json!(actual), trace["expected"]);
        pending
    }

    #[test]
    fn simulation_flood_parity_meshcore() {
        replay(
            Firmware::MeshCore118,
            include_str!("fixtures/profiles/meshcore.json"),
            |_, role, input| {
                meshcore::Policy::new(role, 1, input["repeater_hash"].as_u64().unwrap(), &[])
            },
        );
    }

    #[test]
    fn simulation_flood_parity_meshtastic() {
        let pending = replay(
            Firmware::Meshtastic2716,
            include_str!("fixtures/profiles/meshtastic.json"),
            |actor, role, _| meshtastic::Policy::new(actor, role, 1, &[]),
        );
        let client_pending = pending.contains_key(&5);
        let router_pending = pending.contains_key(&6);
        assert!(!client_pending && router_pending);
    }
}

#[cfg(test)]
mod integration {
    use super::*;
    use crate::simulation::{
        PowerEvidence, RunStatus, ScenarioV1,
        medium::ReferencePath,
        prepare,
        profiles::{Role, tests::mixed},
        receiver::Loss,
        run_until,
    };

    fn experiment(mut manifest: ScenarioV1) -> RunState<Flood> {
        manifest.seed = 3;
        let input = Arc::new(prepare(manifest).unwrap());
        let mut paths = vec![];
        for a in input.radios().endpoints() {
            for b in input.radios().endpoints() {
                let pair = (a.id, b.id);
                if a.id == b.id {
                    continue;
                }
                let power = if matches!(
                    pair,
                    (1, 2) | (2, 3) | (4, 2) | (4, 3) | (4, 5) | (4, 6) | (5, 6) | (6, 5) | (5, 7)
                ) {
                    -100.
                } else {
                    -140.
                };
                paths.push(ReferencePath::new(
                    a.id,
                    b.id,
                    300.,
                    PowerEvidence::Known(power),
                ));
            }
        }
        let snapshot = input.radios().with_reference_paths(&paths);
        let cancel = CancellationToken::new();
        let mut state = flood_run(input.clone(), snapshot, 0, &cancel).unwrap();
        for at in [57_601, 58_000, 2_000_000] {
            assert_eq!(
                run_until(&mut state, Tick(at), &cancel),
                Ok(RunStatus::Reached)
            );
        }
        state
    }

    fn emissions(run: &RunState<Flood>) -> Vec<(u64, u64, u64)> {
        run.model()
            .unwrap()
            .trace()
            .iter()
            .filter_map(|row| match row.detail {
                Detail::Access(AccessDecision::Transmit { emission: e, .. }) => {
                    Some((e.tx, e.start.0, e.end.0))
                }
                _ => None,
            })
            .collect()
    }

    fn with_paths(manifest: ScenarioV1, path: impl Fn(u64, u64) -> (f64, f64)) -> PreparedScenario {
        let mut paths = Vec::new();
        for a in &manifest.endpoints {
            for b in &manifest.endpoints {
                if a.id != b.id {
                    let (range_m, dbm) = path(a.id, b.id);
                    paths.push(ReferencePath::new(
                        a.id,
                        b.id,
                        range_m,
                        PowerEvidence::Known(dbm),
                    ));
                }
            }
        }
        prepare(manifest)
            .unwrap()
            .with_reference_paths(paths)
            .unwrap()
    }

    #[test]
    fn simulation_flood_collision_depends_on_receiver_arrival_time() {
        use crate::simulation::{
            receiver::collisions::FRAME, report::Outcome, simulate_indexed, simulate_reference,
        };

        let mut s = mixed();
        s.endpoints = (1..=4)
            .map(|id| {
                let mut radio = s.endpoints[0].clone();
                radio.id = id;
                radio
            })
            .collect();
        s.traffic[1] = s.traffic[0].clone();
        s.traffic[1].source = 2;
        s.traffic[1].id = 8;
        for message in &mut s.traffic {
            message.recipients = vec![3, 4];
        }
        let cancel = CancellationToken::new();
        for delay in [
            0,
            1,
            4_095,
            4_096,
            12_543,
            12_544,
            20_735,
            20_736,
            FRAME - 1,
            FRAME,
            FRAME + 1,
            70_000,
        ] {
            for power in [-90.0, -100.0, -110.0] {
                let input = with_paths(s.clone(), |tx, rx| match (tx, rx) {
                    (2, 3) => (299.792_458 * delay as f64, power),
                    (1, 3 | 4) | (2, 4) => (0., -100.),
                    _ => (0., -140.),
                });
                let report = simulate_indexed(&input, &cancel).unwrap();
                assert_eq!(report, simulate_reference(&input, &cancel).unwrap());
                assert_eq!(report.status, RunStatus::Reached);
                assert!(!report.has_unknown);
                let mut expected = [(7, 3, None), (7, 4, None), (8, 3, None), (8, 4, None)];
                if delay >= FRAME || power == -110. {
                    expected[0].2 = Some(FRAME + 1_024);
                }
                if delay >= FRAME || (delay < 4_096 && power == -90.) {
                    expected[2].2 = Some(FRAME + 1_024 + delay);
                }
                assert_eq!(
                    report
                        .recipients
                        .iter()
                        .map(|r| (r.message, r.recipient, r.delivered_us))
                        .collect::<Vec<_>>(),
                    expected,
                    "delay={delay} µs, second arrival power={power} dBm",
                );
                for recipient in &report.recipients {
                    assert_eq!(
                        recipient.delivery,
                        if recipient.delivered_us.is_some() {
                            Outcome::Timely
                        } else {
                            Outcome::Missed
                        }
                    );
                }
                assert_eq!(report.nodes[0].airtime_us, Some(FRAME));
                assert_eq!(report.nodes[1].airtime_us, Some(FRAME));
                assert_eq!(report.nodes[2].busy_us, Some(FRAME + delay.min(FRAME)));
                assert_eq!(report.nodes[3].busy_us, Some(FRAME));
                let fixed_overlap = report.nodes[3].reception.unwrap();
                assert_eq!((fixed_overlap.collisions, fixed_overlap.eligible()), (2, 2));
                let receiver = report.nodes[2].reception.unwrap();
                if delay == 0 {
                    assert_eq!(
                        (receiver.collisions, receiver.eligible()),
                        (if power == -100. { 2 } else { 1 }, 2)
                    );
                } else if delay >= FRAME {
                    assert_eq!((receiver.collisions, receiver.eligible()), (0, 2));
                }
            }
        }
    }

    #[test]
    fn simulation_flood_meshcore_loop_guard_uses_repeated_path_hashes() {
        let cancel = CancellationToken::new();
        for (chain, last_forwards) in [
            ([1, 2, 3, 4, 5, 6, 2048], true),
            ([1, 2, 258, 514, 770, 1026, 2048], false),
        ] {
            let mut s = mixed();
            s.endpoints = chain
                .iter()
                .enumerate()
                .map(|(i, &id)| {
                    let mut node = s.endpoints[usize::from((1..6).contains(&i))].clone();
                    node.id = id;
                    node
                })
                .collect();
            s.traffic.truncate(1);
            s.traffic[0].recipients = vec![2048];
            s.traffic[0].deadline_us = s.observation.end_us;
            let input = Arc::new(with_paths(s, |tx, rx| {
                let neighbor = chain.windows(2).any(|edge| edge == [tx, rx]);
                (300., if neighbor { -100. } else { -140. })
            }));
            let mut state = flood_run(input.clone(), input.radios(), 0, &cancel).unwrap();
            assert_eq!(
                run_until(&mut state, Tick(2_000_000), &cancel),
                Ok(RunStatus::Reached)
            );
            let frames = emissions(&state);
            let airtimes: Vec<_> = frames
                .iter()
                .map(|&(id, begin, end)| (id, end - begin))
                .collect();
            let expected: Vec<_> = chain
                .into_iter()
                .zip([56_576, 56_576, 61_696, 61_696, 61_696, 61_696])
                .take(if last_forwards { 6 } else { 5 })
                .collect();
            assert_eq!(airtimes, expected);
            let model = state.model().unwrap();
            let deliveries: Vec<_> = model
                .trace()
                .iter()
                .filter_map(|row| match row.detail {
                    Detail::Policy(Action {
                        op: Op::Deliver, ..
                    }) => Some((row.actor, row.at.0)),
                    _ => None,
                })
                .collect();
            if last_forwards {
                assert_eq!(deliveries, [(2048, frames.last().unwrap().2 + 1)]);
            } else {
                assert!(deliveries.is_empty());
                assert!(model.trace().iter().any(|row| row.actor == chain[5]
                    && matches!(
                        row.detail,
                        Detail::Policy(Action {
                            rule: "mc.loop",
                            op: Op::Drop,
                            ..
                        })
                    )));
            }
        }
    }

    #[test]
    fn simulation_flood_meshtastic_hop_limit_and_channel_boundary() {
        let cancel = CancellationToken::new();
        for blocked in [None, Some(2), Some(4), Some(5)] {
            let mut s = mixed();
            s.endpoints = (1..=6)
                .map(|id| {
                    let mut radio = s.endpoints[if id == 1 { 3 } else { 4 }].clone();
                    radio.id = id;
                    if blocked == Some(id) {
                        radio.radio.as_mut().unwrap().channel += 1;
                    }
                    radio
                })
                .collect();
            s.traffic.remove(0);
            s.traffic[0].source = 1;
            s.traffic[0].recipients = (2..=6).collect();
            let input = Arc::new(with_paths(s, |tx, rx| {
                (300., if rx == tx + 1 { -100. } else { -140. })
            }));
            let mut state = flood_run(input.clone(), input.radios(), 0, &cancel).unwrap();
            assert_eq!(
                run_until(&mut state, Tick(2_000_000), &cancel),
                Ok(RunStatus::Reached)
            );
            let last_tx = blocked.map_or(4, |id| id - 1);
            let frames = emissions(&state);
            assert_eq!(
                frames.iter().map(|frame| frame.0).collect::<Vec<_>>(),
                (1..=last_tx).collect::<Vec<_>>()
            );
            assert!(frames.iter().all(|&(_, begin, end)| end - begin == 56_576));
            let model = state.model().unwrap();
            let deliveries: Vec<_> = model
                .trace()
                .iter()
                .filter_map(|row| match row.detail {
                    Detail::Policy(Action {
                        op: Op::Deliver, ..
                    }) => Some((row.actor, row.at.0)),
                    _ => None,
                })
                .collect();
            let last_rx = blocked.map_or(5, |id| id - 1);
            assert_eq!(
                deliveries,
                (2..=last_rx)
                    .zip(frames.iter().map(|frame| frame.2 + 1))
                    .collect::<Vec<_>>()
            );
            if let Some(id) = blocked {
                assert!(model.trace().iter().any(|row| row.actor == id
                    && matches!(
                        row.detail,
                        Detail::Policy(Action {
                            rule: "mt.channel",
                            op: Op::Drop,
                            ..
                        })
                    )));
            }
        }
    }

    #[test]
    fn simulation_flood_parity_quiet_and_mixed_burst() {
        let mut quiet = mixed();
        quiet.traffic.pop();
        let quiet = experiment(quiet);
        assert_eq!(
            emissions(&quiet),
            [(1, 1_024, 57_600), (2, 130_625, 187_201)]
        );
        let model = quiet.model().unwrap();
        assert_eq!(model.airtime_us(2), Some(56_576));
        assert_eq!(model.busy_us(2), Some(113_152));
        assert!(model.trace().iter().any(|r| r.actor == 3
            && r.at == Tick(187_202)
            && matches!(
                r.detail,
                Detail::Policy(Action {
                    op: Op::Deliver,
                    ..
                })
            )));
        let burst = experiment(mixed());
        assert_eq!(
            emissions(&burst),
            [(1, 1_024, 57_600), (4, 1_024, 57_600), (5, 88_625, 145_201)]
        );
        let rows = burst.model().unwrap().trace();
        assert_eq!(
            rows.iter()
                .filter(|r| r.actor == 2
                    && matches!(
                        r.detail,
                        Detail::Radio(ReceptionEvent {
                            outcome: Reception::Lost(Loss::Acquisition),
                            ..
                        })
                    ))
                .count(),
            2
        );
        assert!(rows.iter().any(|r| r.actor == 3
            && r.message == 8
            && matches!(
                r.detail,
                Detail::Policy(Action {
                    rule: "mc.incompatible",
                    op: Op::Drop,
                    ..
                })
            )));
        assert_eq!(
            rows.iter()
                .filter(|r| matches!(
                    r.detail,
                    Detail::Policy(Action {
                        op: Op::Deliver,
                        ..
                    })
                ))
                .map(|r| (r.actor, r.message))
                .collect::<Vec<_>>(),
            [(5, 8)]
        );
        let mut reversed = mixed();
        reversed.endpoints.reverse();
        reversed.traffic.reverse();
        assert_eq!(emissions(&experiment(reversed)), emissions(&burst));
    }

    #[test]
    fn simulation_flood_parity_canceled_timer_cannot_emit() {
        let mut manifest = mixed();
        manifest.traffic.remove(0);
        let mut client = manifest.endpoints[4].clone();
        client.id = 6;
        client.role = Role::Client;
        manifest.endpoints.push(client);
        let run = experiment(manifest.clone());
        assert_eq!(emissions(&run), [(4, 1_024, 57_600), (5, 88_625, 145_201)]);
        assert!(run.model().unwrap().trace().iter().any(|r| r.actor == 6
            && r.at == Tick(145_202)
            && matches!(r.detail, Detail::Policy(Action { op: Op::Cancel, .. }))));
        manifest.endpoints[5].role = Role::Router;
        let router = experiment(manifest);
        assert_eq!(
            emissions(&router),
            [
                (4, 1_024, 57_600),
                (5, 88_625, 145_201),
                (6, 208_625, 265_201)
            ]
        );
    }

    #[test]
    fn simulation_flood_parity_seeded_cache_and_trace_limit() {
        use crate::simulation::scenario::Seen;
        let mut manifest = mixed();
        manifest.traffic.pop();
        manifest.endpoints[1]
            .initial_seen
            .push(Seen::MeshCore { hash: 7 });
        let cached = experiment(manifest.clone());
        assert_eq!(emissions(&cached), [(1, 1_024, 57_600)]);
        manifest.endpoints[1].initial_seen.clear();
        manifest.limits.trace_rows = 0;
        let no_rows = experiment(manifest);
        let model = no_rows.model().unwrap();
        assert!(model.trace_truncated() && model.trace().is_empty());
        assert_eq!(model.airtime_us(2), Some(56_576));
    }

    #[test]
    fn simulation_flood_parity_seeded_router_reaches_downstream() {
        use crate::simulation::scenario::Seen;
        let mut manifest = mixed();
        manifest.traffic.remove(0);
        let mut client = manifest.endpoints[3].clone();
        client.id = 7;
        manifest.endpoints.push(client);
        manifest.traffic[0].recipients.push(7);
        manifest.endpoints[4].initial_seen.push(Seen::Meshtastic {
            sender: 4,
            packet_id: 8,
            highest_hop_limit: 3,
        });
        let run = experiment(manifest);
        let rows = run.model().unwrap().trace();
        assert!(emissions(&run).contains(&(5, 88_625, 145_201)));
        let deliveries: Vec<_> = rows
            .iter()
            .filter(|r| {
                matches!(
                    r.detail,
                    Detail::Policy(Action {
                        op: Op::Deliver,
                        ..
                    })
                )
            })
            .map(|r| (r.actor, r.message, r.at))
            .collect();
        assert_eq!(deliveries, [(7, 8, Tick(145_202))]);
    }

    #[test]
    fn simulation_flood_parity_snapshot_and_budget() {
        let cancel = CancellationToken::new();
        let input = Arc::new(prepare(mixed()).unwrap());
        let mut other = mixed();
        other.endpoints[0].radio.as_mut().unwrap().channel = 2;
        other.limits.memory_bytes = 4096;
        let other = Arc::new(prepare(other).unwrap());
        assert!(flood_run(input, other.radios(), 0, &cancel).is_err());
        let mut run = flood_run(other.clone(), other.radios(), 0, &cancel).unwrap();
        assert_eq!(
            run_until(&mut run, Tick(1000), &cancel),
            Ok(RunStatus::Incomplete(
                crate::simulation::limits::Exhaustion::Memory
            ))
        );
        assert!(run.model().is_none());
    }

    #[test]
    fn simulation_flood_parity_populated_medium_budget() {
        use crate::simulation::limits::Exhaustion;
        let cancel = CancellationToken::new();
        let mut manifest = mixed();
        manifest.limits.memory_bytes = 4_096;
        let mut paths = vec![];
        for tx in 1..=5 {
            for rx in 1..=5 {
                if tx != rx {
                    paths.push(ReferencePath::new(
                        tx,
                        rx,
                        300.,
                        PowerEvidence::Known(-100.),
                    ));
                }
            }
        }
        let input = Arc::new(prepare(manifest.clone()).unwrap());
        let snapshot = input.radios().with_reference_paths(&paths);
        assert!(matches!(
            flood_run(input.clone(), snapshot, 0, &cancel),
            Err(SimError::Exhausted(Exhaustion::Memory))
        ));
        manifest.limits.memory_bytes = 1_048_576;
        manifest.limits.work_units = 24;
        let input = Arc::new(prepare(manifest.clone()).unwrap());
        let snapshot = input.radios().with_reference_paths(&paths);
        assert!(matches!(
            flood_run(input.clone(), snapshot, 0, &cancel),
            Err(SimError::Exhausted(Exhaustion::Work))
        ));
        // With the exact 25-unit medium charge, no event work remains.
        manifest.limits.work_units = 25;
        let input = Arc::new(prepare(manifest).unwrap());
        let snapshot = input.radios().with_reference_paths(&paths);
        let mut run = flood_run(input.clone(), snapshot, 0, &cancel).unwrap();
        assert_eq!(
            run_until(&mut run, Tick(1), &cancel),
            Ok(RunStatus::Incomplete(Exhaustion::Work))
        );
    }

    #[test]
    fn simulation_flood_parity_validates_broadcast_before_medium() {
        let mut manifest = mixed();
        manifest.traffic[1].id = u64::MAX;
        assert!(matches!(
            prepare(manifest),
            Err(SimError::InvalidMessage(u64::MAX, _))
        ));
    }

    #[test]
    fn simulation_flood_parity_other_family_defers_access() {
        let mut manifest = mixed();
        manifest.traffic[0].source = 3;
        manifest.traffic[0].recipients = vec![1];
        manifest.traffic[0].at_us = 50_000;
        let state = experiment(manifest);
        let model = state.model().unwrap();
        assert!(model.trace().iter().any(|r| r.actor == 3
            && r.at == Tick(51_024)
            && matches!(r.detail, Detail::Access(AccessDecision::Defer { .. }))));
        assert!(
            emissions(&state)
                .iter()
                .any(|&(tx, start, _)| tx == 3 && start >= 58_625)
        );
    }

    #[test]
    fn simulation_flood_parity_unknown_busy_is_not_zero() {
        let mut manifest = mixed();
        manifest.endpoints.truncate(3);
        manifest.traffic.pop();
        manifest.limits.trace_rows = 0;
        let input = Arc::new(prepare(manifest).unwrap());
        let paths = [
            ReferencePath::new(1, 2, 300., PowerEvidence::Unknown),
            ReferencePath::new(1, 3, 300., PowerEvidence::Known(-140.)),
        ];
        let cancel = CancellationToken::new();
        let mut state = flood_run(
            input.clone(),
            input.radios().with_reference_paths(&paths),
            0,
            &cancel,
        )
        .unwrap();
        assert_eq!(
            run_until(&mut state, Tick(100_000), &cancel),
            Ok(RunStatus::Reached)
        );
        let model = state.model().unwrap();
        assert!(model.has_unknown());
        assert_eq!(model.busy_us(2), None);
        assert_eq!(model.busy_us(3), Some(0));
    }
}
