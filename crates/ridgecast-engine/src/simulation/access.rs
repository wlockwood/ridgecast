//! Bounded, node-local synthetic channel access. Timer callbacks enqueue
//! frames after the protocol's initial delay and open CAD. Integrate only this
//! radio's slices up to the access tick. S2 decide reads a fixed view and apply
//! installs the recorded decision without sampling the channel again.

use super::{
    EncodedFrame, EnergySlice, Modem, RadioEvent, RadioId, RadioMode, SimError, Tick,
    medium::Emission,
    profiles::RADIO,
    random::{DrawKey, Draws, Purpose},
    receiver::{Receiver, ReceptionEvent},
    time_on_air_us,
};

pub const ACCESS_VERSION: &str = "synthetic-cad-v1";
const MAX_QUEUE: usize = 64;
pub type Draw = u64;

#[derive(Debug, Clone, Copy)]
pub struct AccessPolicy {
    pub cad_us: u32,
    pub threshold_dbm: f64,
    pub miss_ppm: u32,
    pub slot_us: u32,
    pub backoff_slots: u16,
    pub busy_retries: u16,
    pub turnaround_us: u32,
    /// Total time transmitting in this run, including warm-up.
    pub airtime_limit_us: u64,
    pub capacity: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum Reason {
    Full,
    Expired,
    Busy,
    BusyLimit,
    AirtimeLimit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessDecision {
    Transmit {
        emission: Emission,
        ready: Tick,
        missed_busy: bool,
    },
    Defer {
        retry_at: Tick,
        reason: Reason,
    },
    Drop(Reason),
    /// Missing evidence. Exclude from loss counts, and mark the run incomplete.
    UnknownCad,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessRecord {
    radio: RadioId,
    transmission: u64,
    at: Tick,
    decision: AccessDecision,
}

impl AccessRecord {
    pub fn radio(self) -> RadioId {
        self.radio
    }
    pub fn transmission(self) -> u64 {
        self.transmission
    }
    pub fn at(self) -> Tick {
        self.at
    }
    pub fn decision(self) -> AccessDecision {
        self.decision
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cad {
    Clear,
    Busy,
    Unknown,
}

#[derive(Debug, Clone, Copy)]
pub struct LocalRadioView {
    /// Stable packet discriminator. CAD retries have their own counter.
    pub draw_index: u64,
    pub radio: RadioId,
    pub transmission: u64,
    pub at: Tick,
    pub cad: Cad,
    pub retries: u16,
    pub expires: Tick,
    pub duration_us: u64,
    pub airtime_us: u64,
}

impl AccessPolicy {
    fn can_finish_cad(&self, at: Tick, expires: Tick) -> bool {
        at.0.saturating_add(u64::from(self.cad_us)) < expires.0
    }

    /// One addressed draw. High bits determine a miss, low bits choose a
    /// uniformly distributed slot (multiply-high, rounded down).
    pub fn decide(&self, view: &LocalRadioView, draw: Draw) -> AccessDecision {
        use AccessDecision::*;
        let at = view.at;
        if at >= view.expires {
            return Drop(Reason::Expired);
        }
        if view.duration_us > self.airtime_limit_us.saturating_sub(view.airtime_us) {
            return Drop(Reason::AirtimeLimit);
        }
        let miss = (((draw >> 32) * 1_000_000) >> 32) < u64::from(self.miss_ppm);
        match view.cad {
            Cad::Unknown => return UnknownCad,
            Cad::Busy if !miss => {
                if view.retries >= self.busy_retries {
                    return Drop(Reason::BusyLimit);
                }
                let slots = 1 + ((u64::from(draw as u32) * u64::from(self.backoff_slots)) >> 32);
                let retry_at = Tick(at.0.saturating_add(slots * u64::from(self.slot_us)));
                if !self.can_finish_cad(retry_at, view.expires) {
                    return Drop(Reason::Expired);
                }
                return Defer {
                    retry_at,
                    reason: Reason::Busy,
                };
            }
            _ => {}
        }
        let end = Tick(at.0.saturating_add(view.duration_us));
        Transmit {
            emission: Emission {
                tx: view.radio,
                start: at,
                end,
            },
            ready: Tick(end.0.saturating_add(u64::from(self.turnaround_us))),
            missed_busy: view.cad == Cad::Busy,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Request {
    pub transmission: u64,
    pub frame: EncodedFrame,
    /// Larger values first, then FIFO and stable transmission ID.
    pub priority: u8,
    /// Exclusive deadline to start TX.
    pub expires: Tick,
}

#[derive(Debug, Clone, Copy)]
struct Entry {
    draw_index: u64,
    request: Request,
    queued: Tick,
    eligible: Tick,
    retries: u16,
    duration_us: u64,
}

struct Window {
    entry: Entry,
    cursor: Tick,
    until: Tick,
    cad: Cad,
}

pub struct AccessScheduler {
    pub receiver: Receiver,
    policy: AccessPolicy,
    queue: Vec<Entry>,
    active: Option<Window>,
    airtime_us: u64,
}

impl AccessScheduler {
    /// The run owner reserves capacity × entry size before construction.
    pub fn queue_bytes(policy: AccessPolicy) -> u64 {
        u64::from(policy.capacity) * size_of::<Entry>() as u64
    }

    pub fn new(radio: RadioId, policy: AccessPolicy) -> Result<Self, SimError> {
        if !(1..=MAX_QUEUE).contains(&usize::from(policy.capacity))
            || !policy.threshold_dbm.is_finite()
            || policy.miss_ppm > 1_000_000
            || policy.slot_us == 0
            || policy.backoff_slots == 0
        {
            return Err(SimError::InvalidInput("Invalid synthetic access profile"));
        }
        Ok(Self {
            receiver: Receiver::listening(radio)?,
            policy,
            queue: Vec::with_capacity(policy.capacity.into()),
            active: None,
            airtime_us: 0,
        })
    }

    pub fn airtime_us(&self) -> u64 {
        self.airtime_us
    }

    /// A decoded duplicate can withdraw a waiting copy, including one in
    /// backoff. An active sensing window cannot receive a duplicate.
    pub(super) fn cancel_waiting(&mut self, transmission: u64) -> Result<(), SimError> {
        let i = self
            .queue
            .iter()
            .position(|e| e.request.transmission == transmission)
            .ok_or(SimError::InvalidInput("Missing queued radio copy"))?;
        self.queue.swap_remove(i);
        Ok(())
    }

    /// Remove waiting entries that cannot finish CAD before their deadline.
    /// The active entry is checked separately at its access tick.
    pub fn expire(&mut self, at: Tick) -> Vec<AccessRecord> {
        let mut records = vec![];
        self.queue.retain(|e| {
            if !self
                .policy
                .can_finish_cad(at.max(e.eligible), e.request.expires)
            {
                records.push(AccessRecord {
                    radio: self.receiver.radio.id(),
                    at,
                    transmission: e.request.transmission,
                    decision: AccessDecision::Drop(Reason::Expired),
                });
                false
            } else {
                true
            }
        });
        records
    }

    /// Return every drop, including an expired or refused incoming frame.
    pub fn enqueue(&mut self, at: Tick, request: Request) -> Result<Vec<AccessRecord>, SimError> {
        self.enqueue_indexed(at, request, 0)
    }

    pub(super) fn enqueue_indexed(
        &mut self,
        at: Tick,
        request: Request,
        draw_index: u64,
    ) -> Result<Vec<AccessRecord>, SimError> {
        let duration_us = time_on_air_us(&request.frame, &Modem::Sx127x(RADIO))?;
        let transmission = request.transmission;
        if self
            .queue
            .iter()
            .chain(self.active.iter().map(|w| &w.entry))
            .any(|e| e.request.transmission == transmission)
        {
            return Err(SimError::InvalidInput(
                "Duplicate transmission ID in radio queue",
            ));
        }
        let mut records = self.expire(at);
        let full = self.queue.len() + usize::from(self.active.is_some())
            >= usize::from(self.policy.capacity);
        let feasible = self.policy.can_finish_cad(at, request.expires);
        if !feasible || full {
            let reason = if !feasible {
                Reason::Expired
            } else {
                Reason::Full
            };
            records.push(AccessRecord {
                radio: self.receiver.radio.id(),
                at,
                transmission,
                decision: AccessDecision::Drop(reason),
            });
        } else {
            self.queue.push(Entry {
                draw_index,
                request,
                queued: at,
                eligible: at,
                retries: 0,
                duration_us,
            });
        }
        Ok(records)
    }

    /// Timer phase. Select one head after same-tick enqueues and expiry.
    /// Schedule one Access event for this transmission at the returned tick.
    pub fn begin(&mut self, at: Tick) -> Result<Option<(u64, Tick)>, SimError> {
        if self.active.is_some() || self.receiver.radio.mode_at(at)? != RadioMode::Receive {
            return Ok(None);
        }
        let Some((i, _)) = self
            .queue
            .iter()
            .enumerate()
            .filter(|(_, e)| e.eligible <= at && self.policy.can_finish_cad(at, e.request.expires))
            .min_by_key(|(_, e)| {
                (
                    std::cmp::Reverse(e.request.priority),
                    e.queued,
                    e.request.transmission,
                )
            })
        else {
            return Ok(None);
        };
        let until = at.checked_add(u64::from(self.policy.cad_us))?;
        if at < until {
            self.receiver.radio.transition(at, RadioEvent::Sense)?;
        }
        let entry = self.queue.swap_remove(i);
        self.active = Some(Window {
            entry,
            cursor: at,
            until,
            cad: Cad::Clear,
        });
        Ok(Some((entry.request.transmission, until)))
    }

    /// S2 integrate. The caller splits at S4 arrival boundaries and wakes
    /// the clock at each reception end. Charge the bounded reduction per slice.
    pub fn integrate(
        &mut self,
        slice: &EnergySlice,
        cx: &mut super::clock::Context<'_>,
    ) -> Result<Vec<ReceptionEvent>, SimError> {
        if slice.signals.len() >= 64 {
            return Err(SimError::InvalidInput(
                "Too many signals in receiver window",
            ));
        }
        let n = slice.signals.len() as u64;
        cx.checkpoint(1 + n * (n + 2))?;
        self.advance(slice)
    }

    /// Any above-threshold interval during CAD makes this window busy.
    /// Gaps in observation never imply a clear channel.
    fn advance(&mut self, slice: &EnergySlice) -> Result<Vec<ReceptionEvent>, SimError> {
        if slice.rx != self.receiver.radio.id() || slice.interval.is_empty() {
            return Err(SimError::InvalidInput("Invalid local energy slice"));
        }
        let mode = self.receiver.radio.mode_at(slice.interval.start)?;
        if let Some(w) = &mut self.active {
            if mode != RadioMode::Sensing
                || slice.interval.start != w.cursor
                || slice.interval.end > w.until
            {
                return Err(SimError::InvalidInput("Invalid CAD interval"));
            }
            w.cursor = slice.interval.end;
            if w.cad != Cad::Busy {
                match slice.noise_bounds_dbm(None) {
                    Some((lo, _)) if lo >= self.policy.threshold_dbm => w.cad = Cad::Busy,
                    Some((_, hi)) if hi < self.policy.threshold_dbm => {}
                    _ => w.cad = Cad::Unknown,
                }
            }
        }
        Ok(self.receiver.advance(slice))
    }

    /// Constant-time access to the completed local observation. No transmitter
    /// identities, remote queues or global busy state enter the policy.
    pub fn view(&self, at: Tick) -> Result<LocalRadioView, SimError> {
        let Some(w) = self.active.as_ref().filter(|w| w.until == at) else {
            return Err(SimError::InvalidInput("No access due at this tick"));
        };
        at.checked_add(w.entry.duration_us)?
            .checked_add(u64::from(self.policy.turnaround_us))?;
        Ok(LocalRadioView {
            draw_index: w.entry.draw_index,
            radio: self.receiver.radio.id(),
            transmission: w.entry.request.transmission,
            at,
            cad: if w.cursor == at { w.cad } else { Cad::Unknown },
            retries: w.entry.retries,
            expires: w.entry.request.expires,
            duration_us: w.entry.duration_us,
            airtime_us: self.airtime_us,
        })
    }

    pub fn decide(&self, at: Tick, draws: Draws) -> Result<AccessRecord, SimError> {
        let view = self.view(at)?;
        let transmission = view.transmission;
        let draw = draws.draw(DrawKey {
            actor: view.radio,
            packet: transmission,
            attempt: u64::from(view.retries),
            purpose: Purpose::Access,
            index: view.draw_index,
        });
        Ok(AccessRecord {
            radio: view.radio,
            transmission,
            at,
            decision: self.policy.decide(&view, draw),
        })
    }

    /// Apply once in S2's sealed phase. After TX the owner schedules EndTx,
    /// then explicitly reopens listening at ready (after turnaround).
    pub fn apply(&mut self, record: AccessRecord) -> Result<(), SimError> {
        let Some(w) = self.active.as_ref().filter(|w| {
            self.receiver.radio.id() == record.radio
                && w.until == record.at
                && w.entry.request.transmission == record.transmission
        }) else {
            return Err(SimError::InvalidInput("Stale access decision"));
        };
        let mut entry = w.entry;
        match record.decision {
            AccessDecision::Transmit { .. } => {
                self.receiver.radio.transition(
                    record.at,
                    RadioEvent::Transmit {
                        duration_us: entry.duration_us,
                        turnaround_us: u64::from(self.policy.turnaround_us),
                    },
                )?;
                self.airtime_us += entry.duration_us;
            }
            AccessDecision::Defer { retry_at, .. } => {
                self.receiver
                    .radio
                    .transition(record.at, RadioEvent::Receive)?;
                entry.eligible = retry_at;
                entry.retries = entry.retries.saturating_add(1);
                self.queue.push(entry);
            }
            AccessDecision::Drop(_) | AccessDecision::UnknownCad => {
                self.receiver
                    .radio
                    .transition(record.at, RadioEvent::Receive)?;
            }
        }
        self.active = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{AccessDecision::*, *};
    use crate::simulation::{PowerEvidence, receiver::collisions::*};

    fn next(s: &mut AccessScheduler, at: u64) -> AccessRecord {
        let (_, until) = s.begin(Tick(at)).unwrap().unwrap();
        let decision = s.decide(until, Draws::new(0, 0)).unwrap();
        s.apply(decision).unwrap();
        decision
    }

    #[test]
    fn simulation_direct_retry_access_draws_are_independent_and_repeatable() {
        let medium = channel(-100.);
        let delays = |index| {
            let mut radio = AccessScheduler::new(
                R,
                AccessPolicy {
                    backoff_slots: 256,
                    slot_us: 1,
                    ..policy()
                },
            )
            .unwrap();
            radio.enqueue_indexed(Tick(0), request(7), index).unwrap();
            let mut at = Tick(0);
            let mut waits = vec![];
            for _ in 0..2 {
                let (_, until) = radio.begin(at).unwrap().unwrap();
                radio
                    .advance(&medium.slice(R, at..until, &[frame(A, 0)], NOISE).unwrap())
                    .unwrap();
                let record = radio.decide(until, Draws::new(123, 4)).unwrap();
                radio.apply(record).unwrap();
                let Defer { retry_at, .. } = record.decision else {
                    panic!("expected busy CAD")
                };
                waits.push(retry_at.0 - until.0);
                at = retry_at;
            }
            waits
        };
        let data = delays(1);
        assert_eq!(data, delays(1));
        assert_ne!(data, delays(2));
        assert_ne!(data, delays(257));
    }

    #[test]
    fn simulation_access_rejects_foreign_decision_and_bad_profile() {
        let p = AccessPolicy {
            cad_us: 0,
            ..policy()
        };
        assert!(AccessScheduler::new(A, AccessPolicy { capacity: 65, ..p }).is_err());
        assert!(AccessScheduler::new(A, AccessPolicy { slot_us: 0, ..p }).is_err());
        let mut a = AccessScheduler::new(A, p).unwrap();
        let mut b = AccessScheduler::new(B, p).unwrap();
        for radio in [&mut a, &mut b] {
            radio.enqueue(Tick(0), request(1)).unwrap();
            radio.begin(Tick(0)).unwrap();
        }
        let record = a.decide(Tick(0), Draws::new(1, 0)).unwrap();
        assert!(b.apply(record).is_err());
        assert_eq!(b.airtime_us(), 0);
        a.apply(record).unwrap();
        assert_eq!(a.airtime_us(), FRAME);
    }

    #[test]
    fn simulation_access_priority_expiry_and_airtime() {
        let mut s = AccessScheduler::new(
            A,
            AccessPolicy {
                capacity: 2,
                cad_us: 0,
                airtime_limit_us: FRAME,
                ..policy()
            },
        )
        .unwrap();
        let low = request(1);
        let high = Request {
            priority: 2,
            ..request(2)
        };
        let expired = Request {
            expires: Tick(1),
            ..request(3)
        };
        assert!(s.enqueue(Tick(0), low).unwrap().is_empty());
        assert!(s.enqueue(Tick(0), expired).unwrap().is_empty());
        assert_eq!(
            s.enqueue(Tick(0), high).unwrap()[0].decision,
            Drop(Reason::Full)
        );
        assert_eq!(
            s.enqueue(Tick(1), high).unwrap(),
            [AccessRecord {
                radio: A,
                at: Tick(1),
                transmission: 3,
                decision: Drop(Reason::Expired)
            }]
        );
        let record = next(&mut s, 1);
        assert_eq!(record.transmission, 2);
        assert_eq!(
            record.decision,
            Transmit {
                emission: frame(A, 1),
                ready: Tick(1 + FRAME),
                missed_busy: false
            }
        );
        assert!(s.apply(record).is_err());
        assert!(s.begin(Tick(2)).unwrap().is_none());
        s.receiver
            .radio
            .transition(Tick(1 + FRAME), RadioEvent::Receive)
            .unwrap();
        assert_eq!(next(&mut s, 1 + FRAME).decision, Drop(Reason::AirtimeLimit));
        assert_eq!(s.airtime_us(), FRAME);
    }

    #[test]
    fn simulation_access_busy_retry_backoff_and_miss() {
        let medium = channel(-100.);
        let mut s = AccessScheduler::new(R, policy()).unwrap();
        s.enqueue(Tick(0), request(7)).unwrap();
        let mut at = Tick(0);
        for retry in 0..=policy().busy_retries {
            let (_, until) = s.begin(at).unwrap().unwrap();
            s.advance(&medium.slice(R, at..until, &[frame(A, 0)], NOISE).unwrap())
                .unwrap();
            let view = s.view(until).unwrap();
            assert_eq!(view.cad, Cad::Busy);
            assert_eq!(view.retries, retry);
            let record = s.decide(until, Draws::new(123, 4)).unwrap();
            s.apply(record).unwrap();
            if retry == policy().busy_retries {
                assert_eq!(record.decision, Drop(Reason::BusyLimit));
                break;
            }
            assert_eq!(
                policy().decide(&view, 0),
                Defer {
                    retry_at: Tick(until.0 + 100),
                    reason: Reason::Busy
                }
            );
            assert_eq!(
                policy().decide(&view, u64::MAX),
                Defer {
                    retry_at: Tick(until.0 + 400),
                    reason: Reason::Busy
                }
            );
            let Defer {
                retry_at,
                reason: Reason::Busy,
            } = record.decision
            else {
                panic!("expected busy defer")
            };
            assert!(s.begin(Tick(retry_at.0 - 1)).unwrap().is_none());
            at = retry_at;
        }
        assert_eq!(s.airtime_us(), 0);

        let mut miss = AccessScheduler::new(
            R,
            AccessPolicy {
                miss_ppm: 1_000_000,
                ..policy()
            },
        )
        .unwrap();
        miss.enqueue(Tick(0), request(8)).unwrap();
        let (_, until) = miss.begin(Tick(0)).unwrap().unwrap();
        for slice in [
            medium
                .slice(R, Tick(0)..Tick(1), &[frame(A, 0)], NOISE)
                .unwrap(),
            medium.slice(R, Tick(1)..until, &[], NOISE).unwrap(),
        ] {
            miss.advance(&slice).unwrap();
        }
        let record = miss.decide(until, Draws::new(0, 0)).unwrap();
        assert!(matches!(
            record.decision,
            Transmit {
                missed_busy: true,
                ..
            }
        ));
    }

    #[test]
    fn simulation_access_infeasible_cad_preserves_receive_and_queue_priority() {
        let medium = channel(-100.);
        let mut s = AccessScheduler::new(R, policy()).unwrap();
        let rx = [frame(A, 0)];
        let now = Tick(30_000);
        let first = medium.slice(R, Tick(0)..now, &rx, NOISE).unwrap();
        s.advance(&first).unwrap();
        let urgent = Request {
            expires: Tick(30_001),
            priority: 3,
            ..request(1)
        };
        let drops = s.enqueue(now, urgent).unwrap();
        assert_eq!(s.begin(now).unwrap(), None);
        assert_eq!(drops[0].decision(), Drop(Reason::Expired));
        assert_eq!(s.receiver.radio.mode_at(now).unwrap(), RadioMode::Receive);
        let rest = medium.slice(R, now..Tick(FRAME), &rx, NOISE).unwrap();
        assert_eq!(
            s.advance(&rest).unwrap()[0].outcome,
            crate::simulation::Reception::Decoded
        );

        // Feasible when queued, but a one-tick delay makes the deadline
        // coincide with CAD completion. Start the other request immediately.
        let at = Tick(FRAME);
        let urgent = Request {
            expires: Tick(FRAME + 1_025),
            ..urgent
        };
        assert!(s.enqueue(at, urgent).unwrap().is_empty());
        assert!(s.enqueue(at, request(2)).unwrap().is_empty());
        let start = Tick(FRAME + 1);
        assert_eq!(s.begin(start).unwrap(), Some((2, urgent.expires)));
        let drops = s.expire(start);
        assert_eq!(drops[0].transmission(), 1);
        assert_eq!(drops[0].decision(), Drop(Reason::Expired));
    }

    #[test]
    fn simulation_access_hidden_senders_and_unknown() {
        let medium = channel(-100.);
        for (rx, tx) in [(A, B), (B, A), (R, A)] {
            for missing in [false, true] {
                let mut s = AccessScheduler::new(rx, policy()).unwrap();
                s.enqueue(Tick(0), request(1)).unwrap();
                let (_, until) = s.begin(Tick(0)).unwrap().unwrap();
                let mut slice = medium
                    .slice(rx, Tick(0)..until, &[frame(tx, 0)], NOISE)
                    .unwrap();
                if missing {
                    slice.signals[0].power = PowerEvidence::Unknown;
                }
                s.advance(&slice).unwrap();
                let record = s.decide(until, Draws::new(0, 0)).unwrap();
                match (missing, rx) {
                    (true, _) => assert_eq!(record.decision, UnknownCad),
                    (_, R) => assert!(matches!(
                        record.decision,
                        Defer {
                            reason: Reason::Busy,
                            ..
                        }
                    )),
                    _ => assert!(matches!(
                        record.decision,
                        Transmit {
                            missed_busy: false,
                            ..
                        }
                    )),
                }
            }
        }
        let mut s = AccessScheduler::new(A, policy()).unwrap();
        s.enqueue(Tick(2_000), request(2)).unwrap();
        assert_eq!(next(&mut s, 2_000).decision, UnknownCad);
    }
}
