//! Materialize source events once, then apply the same schedule to every
//! variant. Warm-up traffic is explicit. State starts with the endpoint caches
//! and direct path preferences, and continues through the drain without resets.
//! All times are absolute microseconds except the periodic interval and jitter.
use super::{
    PreparedScenario, ScenarioV1, SimError, prepare,
    profiles::PacketClass,
    random::{DrawKey, Draws, Purpose},
    scenario::{MAX_MESSAGES, MAX_RADIOS, Message, bounded},
};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    schema: u16,
    #[serde(deserialize_with = "bounded::<_, _, MAX_MESSAGES>")]
    traffic: Vec<Message>,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            schema: 1,
            traffic: vec![],
        }
    }
}

impl Schedule {
    /// Accept opaque IDs and lengths only. No payload, key or recording fields.
    /// Endpoint, packet, deadline and ID checks run in prepare_for.
    pub fn import(bytes: &[u8]) -> Result<Self, SimError> {
        if bytes.len() > 8 * 1024 * 1024 {
            return Err(SimError::InvalidInput("Schedule exceeds 8 MiB"));
        }
        let schedule: Self = serde_json::from_slice(bytes)
            .map_err(|_| SimError::InvalidInput("Invalid sanitized schedule"))?;
        schedule.check_room(0)?;
        Ok(schedule)
    }

    fn check_room(&self, count: usize) -> Result<(), SimError> {
        if self.schema != 1 || count > MAX_MESSAGES.saturating_sub(self.traffic.len()) {
            return Err(SimError::InvalidInput(
                "Expected schedule v1 and at most 4096 messages",
            ));
        }
        Ok(())
    }

    pub fn messages(&self) -> &[Message] {
        &self.traffic
    }

    /// Replace just the application schedule. Keep the requested policy seed,
    /// observation window, drain, initial state, limits and profile overrides.
    pub fn prepare_for(&self, mut variant: ScenarioV1) -> Result<PreparedScenario, SimError> {
        self.check_room(0)?;
        variant.traffic.clone_from(&self.traffic);
        prepare(variant)
    }

    /// Independent offsets in `[0, jitter_us]` relative to each nominal creation
    /// time. Shift deadlines by the same amount and never accumulate drift.
    pub fn periodic(
        &mut self,
        first: &Message,
        count: usize,
        period_us: u64,
        jitter_us: u64,
        seed: u64,
    ) -> Result<(), SimError> {
        self.check_room(count)?;
        if first.packet == PacketClass::Direct
            || first.direct.is_some()
            || first.recipients.len() > MAX_RADIOS
            || count == 0
            || period_us <= jitter_us
        {
            return Err(SimError::InvalidInput(
                "Expected beacons with jitter below the period",
            ));
        }
        let draws = Draws::new(seed, 0);
        let mut events = Vec::with_capacity(count);
        let overflow = SimError::InvalidInput("Beacon schedule overflow");
        for index in 0..count as u64 {
            let mut next = first.clone();
            let jitter = draws.draw(DrawKey {
                actor: first.source,
                packet: first.id,
                attempt: 0,
                purpose: Purpose::Traffic,
                index,
            }) % (jitter_us + 1);
            let delta = index
                .checked_mul(period_us)
                .and_then(|v| v.checked_add(jitter))
                .ok_or(overflow)?;
            next.id = first.id.checked_add(index).ok_or(overflow)?;
            next.at_us = first.at_us.checked_add(delta).ok_or(overflow)?;
            next.deadline_us = first.deadline_us.checked_add(delta).ok_or(overflow)?;
            events.push(next);
        }
        self.traffic.extend(events);
        Ok(())
    }

    /// Scheduled group sends may share a tick. The clock resolves simultaneous starts.
    pub fn burst(&mut self, events: &[Message]) -> Result<(), SimError> {
        self.check_room(events.len())?;
        if events.iter().any(|m| {
            m.packet == PacketClass::Direct
                || m.direct.is_some()
                || m.background
                || !(1..=MAX_RADIOS).contains(&m.recipients.len())
        }) {
            return Err(SimError::InvalidInput("Expected addressed group traffic"));
        }
        self.traffic.extend_from_slice(events);
        Ok(())
    }

    /// The recipient policy generates the ACK or path reply only after decode.
    /// Do not inject a second copy of that transmission into the schedule.
    pub fn request_reply(&mut self, request: Message) -> Result<(), SimError> {
        self.check_room(1)?;
        if request.packet != PacketClass::Direct
            || request.direct.is_none()
            || request.recipients.len() != 1
            || request.background
        {
            return Err(SimError::InvalidInput("Expected a direct request"));
        }
        self.traffic.push(request);
        Ok(())
    }

    /// Unaddressed group load uses real queue, policy and airtime accounting.
    pub fn background(&mut self, mut group: Message) -> Result<(), SimError> {
        self.check_room(1)?;
        if group.packet == PacketClass::Direct || group.direct.is_some() {
            return Err(SimError::InvalidInput("Expected group background load"));
        }
        group.background = true;
        group.recipients.clear();
        self.traffic.push(group);
        Ok(())
    }
}
