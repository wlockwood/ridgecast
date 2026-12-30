//! Synthetic v1 receiver for S3's SF7, 125 kHz, explicit-header profile.
//! One demodulator. Require four uninterrupted symbols for acquisition,
//! then keep the lock through the frame (even if a later check fails).
//! Every positive-duration interval must meet its phase threshold. This is
//! an idealized deterministic sensitivity test, not a measured chip curve.
//! Protocol identity and acceptance are deliberately outside this layer.

use super::{
    EnergySlice, RadioEvent, RadioId, RadioMode, RadioState, SimError, Tick,
    medium::Signal,
    profiles::{RADIO, RadioProfile},
};

pub const RECEIVER_VERSION: &str = "synthetic-sf7-threshold-v1";
const SENSITIVITY_DBM: f64 = -115.;
const LOCK_DB: f64 = 3.;
const HEADER_DB: f64 = 3.;
const PAYLOAD_DB: f64 = 3.;
const SYMBOL: u64 = 1_024;
const LOCK: u64 = 4 * SYMBOL;
const PREAMBLE: u64 = 12 * SYMBOL + SYMBOL / 4;
const HEADER: u64 = PREAMBLE + 8 * SYMBOL;

#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Loss {
    Deaf(RadioMode),
    Interrupted(RadioMode),
    BelowSensitivity,
    IncompatibleModem,
    DemodulatorBusy,
    Acquisition,
    Preamble,
    Header,
    Payload,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize)]
pub enum Reception {
    Detected,
    Locked,
    HeaderChecked,
    Decoded,
    Lost(Loss),
    Unknown,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Collision {
    pub phase: Loss,
    pub start_us: u64,
    pub end_us: u64,
    /// Strongest contributor by lower bound on received power after coupling.
    pub interferer: RadioId,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct ReceptionEvent {
    pub rx: RadioId,
    pub tx: RadioId,
    pub arrival: Tick,
    pub arrival_end: Tick,
    pub at: Tick,
    pub outcome: Reception,
    pub collision: Option<Collision>,
}

#[derive(Debug)]
struct Candidate {
    tx: RadioId,
    start: Tick,
    end: Tick,
    failure: Option<Reception>,
    collision: Option<Collision>,
}

impl Candidate {
    fn event(&self, rx: RadioId, at: Tick, outcome: Reception) -> ReceptionEvent {
        ReceptionEvent {
            rx,
            tx: self.tx,
            arrival: self.start,
            arrival_end: self.end,
            at,
            outcome,
            collision: self.collision,
        }
    }

    // A constant-power slice may span several phase boundaries. Evaluate
    // the minimum SINR for each phase by checking every intersecting slice.
    fn integrate(&mut self, slice: &EnergySlice, events: &mut Vec<ReceptionEvent>) {
        let from = slice.interval.start.0.saturating_sub(self.start.0);
        let until = slice.interval.end.0.saturating_sub(self.start.0);
        let sinr = slice.sinr_bounds_db(self.tx);
        for (begin, end, threshold, reason, pass) in [
            (0, LOCK, LOCK_DB, Loss::Acquisition, Some(Reception::Locked)),
            (LOCK, PREAMBLE, LOCK_DB, Loss::Preamble, None),
            (
                PREAMBLE,
                HEADER,
                HEADER_DB,
                Loss::Header,
                Some(Reception::HeaderChecked),
            ),
            (
                HEADER,
                self.end.0 - self.start.0,
                PAYLOAD_DB,
                Loss::Payload,
                None,
            ),
        ] {
            if self.failure.is_some() || from >= end || until <= begin {
                continue;
            }
            match sinr {
                Some((low, _)) if low >= threshold => {
                    if until >= end
                        && let Some(outcome) = pass
                    {
                        events.push(self.event(slice.rx, Tick(self.start.0 + end), outcome));
                    }
                }
                Some((_, high)) if high < threshold => {
                    self.failure = Some(Reception::Lost(reason));
                    if let Some(interferer) = self.interferer(slice, threshold) {
                        self.collision = Some(Collision {
                            phase: reason,
                            start_us: slice.interval.start.0.max(self.start.0 + begin),
                            end_us: slice.interval.end.0.min(self.start.0 + end),
                            interferer,
                        });
                    }
                }
                _ => self.failure = Some(Reception::Unknown),
            }
        }
    }

    fn interferer(&self, slice: &EnergySlice, threshold: f64) -> Option<RadioId> {
        let residual = slice.residual_dbm?;
        let desired = slice.signals.iter().find(|signal| signal.tx == self.tx)?;
        let (weakest, _) = desired.power.bounds()?;
        if weakest - residual < threshold {
            return None;
        }
        slice
            .signals
            .iter()
            .filter(|signal| signal.tx != self.tx)
            .filter_map(|signal| {
                let (low, _) = signal.power.bounds()?;
                Some((signal.tx, low + 10. * signal.coupling?.log10()))
            })
            .max_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(tx, _)| tx)
    }
}

pub struct Receiver {
    pub radio: RadioState,
    current: Option<Candidate>,
    // An uncertain acquisition can still be displaced. Keep at most one
    // per remote radio in the bounded S4 slice until it fails or locks.
    acquiring: [RadioId; 63],
    acquiring_count: usize,
    possible_lock_until: Tick,
}

impl Receiver {
    pub fn listening(rx: RadioId) -> Result<Self, SimError> {
        let mut radio = RadioState::new(rx)?;
        radio.transition(Tick(0), RadioEvent::Receive)?;
        Ok(Self {
            radio,
            current: None,
            acquiring: [0; 63],
            acquiring_count: 0,
            possible_lock_until: Tick(0),
        })
    }

    /// Call in S2 recompute after installing *all* same-tick starts.
    pub fn recompute(&mut self, at: Tick) -> Result<Option<ReceptionEvent>, SimError> {
        let mode = self.radio.mode_at(at)?;
        if mode == RadioMode::Receive {
            return Ok(None);
        }
        self.acquiring_count = 0;
        self.possible_lock_until = at;
        Ok(self.current.take().map(|c| {
            c.event(
                self.radio.id(),
                at,
                c.failure
                    .unwrap_or(Reception::Lost(Loss::Interrupted(mode))),
            )
        }))
    }

    // The outcome was already reported as unknown. Only carry forward
    // possible contention for the demodulator, without a second decision.
    fn track_possible(&mut self, slice: &EnergySlice, tx: RadioId) {
        let Some(signal) = slice.signals.iter().find(|s| s.tx == tx) else {
            return;
        };
        if slice
            .sinr_bounds_db(tx)
            .is_some_and(|(_, best)| best < LOCK_DB)
        {
            return;
        }
        if slice.interval.end.0.saturating_sub(signal.arrival.start.0) >= LOCK {
            self.possible_lock_until = self.possible_lock_until.max(signal.arrival.end);
        } else if let Some(slot) = self.acquiring.get_mut(self.acquiring_count) {
            *slot = tx;
            self.acquiring_count += 1;
        }
    }

    /// Feed consecutive S4 slices, splitting at each local mode transition.
    /// A start is eligible exactly once, even if sensing or TX ends mid-frame.
    /// Finish the preceding slice before changing the radio at its end tick.
    pub fn advance(&mut self, slice: &EnergySlice) -> Vec<ReceptionEvent> {
        let mut events = vec![];
        let at = slice.interval.start;
        let rx = slice.rx;
        if rx != self.radio.id() || slice.interval.is_empty() {
            return events;
        }
        if let Ok(Some(abort)) = self.recompute(at) {
            events.push(abort);
        }
        let mode = self.radio.mode_at(at).ok();
        // Sample capacity at the start before integrating any candidate
        // through a lock boundary within this constant-power interval.
        let uncertain = at < self.possible_lock_until;
        let previous = self.acquiring_count;
        self.acquiring_count = 0;
        for i in 0..previous {
            self.track_possible(slice, self.acquiring[i]);
        }
        let mut occupied = false;
        if let Some(c) = self.current.as_mut() {
            // Only contenders arriving strictly before lock can displace it.
            let acquiring = at.0.saturating_sub(c.start.0) < LOCK;
            c.integrate(slice, &mut events);
            if acquiring && let Some(failure) = c.failure {
                let tx = c.tx;
                events.push(c.event(rx, at, failure));
                self.current = None;
                if failure == Reception::Unknown {
                    self.track_possible(slice, tx);
                }
            } else {
                occupied = !acquiring;
            }
        }
        for signal in slice.signals.iter().filter(|s| s.arrival.start == at) {
            let mut next = Candidate {
                tx: signal.tx,
                start: at,
                end: signal.arrival.end,
                failure: None,
                collision: None,
            };
            if let Some(outcome) = detect(signal, slice.receiver, mode) {
                if !occupied && outcome == Reception::Unknown {
                    self.track_possible(slice, signal.tx);
                }
                events.push(next.event(rx, at, outcome));
                continue;
            }
            events.push(next.event(rx, at, Reception::Detected));
            if occupied {
                events.push(next.event(rx, at, Reception::Lost(Loss::DemodulatorBusy)));
                continue;
            }
            // All eligible signals couple at unity. At +3 dB at most one
            // can pass against the full set. Never break ties by actor ID.
            if uncertain {
                self.track_possible(slice, signal.tx);
                events.push(next.event(rx, at, Reception::Unknown));
                continue;
            }
            next.integrate(slice, &mut events);
            if let Some(failure) = next.failure {
                if failure == Reception::Unknown {
                    self.track_possible(slice, signal.tx);
                }
                events.push(next.event(rx, at, failure));
            } else {
                self.current = Some(next);
            }
        }
        if self
            .current
            .as_ref()
            .is_some_and(|c| c.end == slice.interval.end)
            && let Some(c) = self.current.take()
        {
            events.push(c.event(rx, c.end, c.failure.unwrap_or(Reception::Decoded)));
        }
        events.sort_by_key(|e| (e.at, e.tx));
        events
    }
}

fn detect(signal: &Signal, receiver: RadioProfile, mode: Option<RadioMode>) -> Option<Reception> {
    let Some(mode) = mode else {
        return Some(Reception::Unknown);
    };
    if mode != RadioMode::Receive {
        return Some(Reception::Lost(Loss::Deaf(mode)));
    }
    if signal.profile.frequency_hz != receiver.frequency_hz
        || signal.profile.bandwidth_hz != receiver.bandwidth_hz
        || signal.profile.spreading_factor != receiver.spreading_factor
    {
        return Some(Reception::Lost(Loss::IncompatibleModem));
    }
    let supported = RadioProfile {
        frequency_hz: receiver.frequency_hz,
        ..RADIO
    };
    if receiver != supported
        || signal.profile != supported
        || signal.arrival.end.0.saturating_sub(signal.arrival.start.0) < HEADER
    {
        return Some(Reception::Unknown);
    }
    match signal.power.bounds() {
        Some((lo, _)) if lo >= SENSITIVITY_DBM => None,
        Some((_, hi)) if hi < SENSITIVITY_DBM => Some(Reception::Lost(Loss::BelowSensitivity)),
        _ => Some(Reception::Unknown),
    }
}

#[cfg(test)]
#[path = "fixtures/collisions/mod.rs"]
pub(super) mod collisions;

#[cfg(test)]
mod tests {
    use super::{collisions::*, *};
    use crate::simulation::medium::Emission;

    fn replay(trace: &[EnergySlice]) -> Vec<ReceptionEvent> {
        let mut receiver = Receiver::listening(trace[0].rx).unwrap();
        trace
            .iter()
            .flat_map(|slice| receiver.advance(slice))
            .collect()
    }

    fn decoded(events: &[ReceptionEvent]) -> usize {
        events
            .iter()
            .filter(|e| e.outcome == Reception::Decoded)
            .count()
    }

    #[test]
    fn simulation_capture_timing() {
        let medium = channel(-100.);
        let mut frames = [frame(A, 0), frame(B, 0)];
        let r = trace(&medium, R, &frames);
        let q = trace(&medium, Q, &frames);
        for tx in [A, B] {
            assert!((r[0].sinr_db(tx).unwrap() + 0.043).abs() < 0.001);
        }
        assert!((q[0].sinr_db(A).unwrap() - 19.59).abs() < 0.01);
        let decoded_at_r = decoded(&replay(&r));
        let decoded_at_q = decoded(&replay(&q));
        assert_eq!((decoded_at_r, decoded_at_q), (0, 1));
        frames.reverse();
        assert_eq!(replay(&r), replay(&trace(&medium, R, &frames)));
        assert_eq!(replay(&q), replay(&trace(&medium, Q, &frames)));
        for rx in [R, Q] {
            let adjacent = trace(&medium, rx, &[frame(A, 0), frame(B, FRAME)]);
            assert_eq!(decoded(&replay(&adjacent)), 2);
            let busy_us: u64 = adjacent
                .iter()
                .filter(|s| !s.signals.is_empty())
                .map(|s| s.interval.end.0 - s.interval.start.0)
                .sum();
            assert_eq!(busy_us, 113_152);
        }
        for (power, offset, count, want) in [
            (-104., 0, 2, 1),
            (-104., 0, 3, 0),
            (-90., 1_024, 2, 1),
            (-90., 30_000, 2, 0),
        ] {
            let frames = [frame(A, 0), frame(B, offset), frame(C, 0)];
            let events = replay(&trace(&channel(power), R, &frames[..count]));
            assert_eq!(decoded(&events), want, "{events:?}");
        }
    }

    fn outcomes(events: &[ReceptionEvent], tx: RadioId) -> Vec<Reception> {
        events
            .iter()
            .filter(|e| e.tx == tx)
            .map(|e| e.outcome)
            .collect()
    }

    #[test]
    fn simulation_capture_timing_acquisition_window_and_capacity() {
        use Reception::*;
        let frames = [frame(A, 0), frame(B, 0)];
        for tx in [A, B] {
            assert_eq!(
                outcomes(&replay(&trace(&channel(-100.), R, &frames)), tx),
                [Detected, Lost(Loss::Acquisition)]
            );
        }
        let three = replay(&trace(
            &channel(-104.),
            R,
            &[frame(A, 0), frame(B, 0), frame(C, 0)],
        ));
        for tx in [A, B, C] {
            assert_eq!(outcomes(&three, tx), [Detected, Lost(Loss::Acquisition)]);
        }
        let stronger = channel(-90.);
        let early = replay(&trace(&stronger, R, &[frame(A, 0), frame(B, 4_095)]));
        assert_eq!(outcomes(&early, A), [Detected, Lost(Loss::Acquisition)]);
        assert_eq!(
            outcomes(&early, B),
            [Detected, Locked, HeaderChecked, Decoded]
        );
        let late = replay(&trace(&stronger, R, &[frame(A, 0), frame(B, 4_096)]));
        assert_eq!(outcomes(&late, A), [Detected, Locked, Lost(Loss::Preamble)]);
        assert_eq!(outcomes(&late, B), [Detected, Lost(Loss::DemodulatorBusy)]);
        assert_eq!(decoded(&late), 0);
    }

    #[test]
    fn simulation_capture_timing_single_microsecond_interference() {
        use Reception::*;

        // A shifted 1 µs interferer isolates the radio's phase boundaries.
        // Its own waveform is too short to decode, but still contributes power.
        let medium = channel(-90.);
        for (at, want, milestones) in [
            (0, Lost(Loss::Acquisition), vec![Detected]),
            (1, Lost(Loss::Acquisition), vec![Detected]),
            (4_095, Lost(Loss::Acquisition), vec![Detected]),
            (4_096, Lost(Loss::Preamble), vec![Detected, Locked]),
            (12_543, Lost(Loss::Preamble), vec![Detected, Locked]),
            (12_544, Lost(Loss::Header), vec![Detected, Locked]),
            (20_735, Lost(Loss::Header), vec![Detected, Locked]),
            (
                20_736,
                Lost(Loss::Payload),
                vec![Detected, Locked, HeaderChecked],
            ),
            (
                56_575,
                Lost(Loss::Payload),
                vec![Detected, Locked, HeaderChecked],
            ),
            (56_576, Decoded, vec![Detected, Locked, HeaderChecked]),
        ] {
            let burst = Emission {
                tx: B,
                start: Tick(at),
                end: Tick(at + 1),
            };
            let frames = [frame(A, 0), burst];
            let events = replay(&trace(&medium, R, &frames));
            assert_eq!(
                outcomes(&events, A),
                [milestones.as_slice(), &[want]].concat(),
                "interference starts at {at} µs"
            );
            assert_eq!(outcomes(&events, B), [Unknown]);
        }
    }

    #[test]
    fn simulation_capture_timing_uncertain_acquisition_still_competes() {
        use Reception::*;
        for start in [56_576, 56_575 + 4_095] {
            let events = replay(&uncertain_overlap(start));
            assert_eq!(outcomes(&events, A), [Unknown]);
            assert_eq!(
                outcomes(&events, C),
                [Detected, Locked, HeaderChecked, Decoded]
            );
            assert_eq!(decoded(&events), 1);
        }
        // At the lock boundary B might already own the demodulator.
        let events = replay(&uncertain_overlap(56_575 + 4_096));
        assert_eq!(outcomes(&events, C), [Detected, Unknown]);
        assert_eq!(decoded(&events), 0);
    }

    #[test]
    fn simulation_capture_timing_payload_and_partition() {
        use Reception::*;
        for (offset, reason) in [
            (12_544, Loss::Header),
            (20_736, Loss::Payload),
            (56_575, Loss::Payload),
        ] {
            let slices = trace(&channel(-90.), R, &[frame(A, 0), frame(B, offset)]);
            let events = replay(&slices);
            assert_eq!(decoded(&events), 0);
            assert_eq!(outcomes(&events, A).last(), Some(&Lost(reason)));
            assert_eq!(
                outcomes(&events, B),
                [Detected, Lost(Loss::DemodulatorBusy)]
            );
        }
        let mut slices = trace(&channel(-100.), Q, &[frame(A, 0), frame(B, 30_000)]);
        let expected = replay(&slices);
        assert_eq!(
            outcomes(&expected, A),
            [Detected, Locked, HeaderChecked, Decoded]
        );
        assert_eq!(
            expected
                .iter()
                .filter(|e| e.tx == A)
                .map(|e| e.at.0)
                .collect::<Vec<_>>(),
            [0, 4_096, 20_736, FRAME]
        );
        assert_eq!(decoded(&expected), 1);
        for t in [1, 4_096, 8_000, 12_544, 15_000, 20_736, 40_000] {
            let index = slices
                .iter()
                .position(|s| s.interval.contains(&Tick(t)))
                .unwrap();
            let mut first = slices[index].clone();
            first.interval.end = Tick(t);
            slices[index].interval.start = Tick(t);
            slices.insert(index, first);
        }
        assert_eq!(replay(&slices), expected);
    }

    #[test]
    fn simulation_capture_timing_half_duplex() {
        let medium = channel(-100.);
        let tx = RadioEvent::Transmit {
            duration_us: FRAME,
            turnaround_us: 100,
        };
        for (start, mode) in [(0, RadioMode::Transmit), (FRAME, RadioMode::Turnaround)] {
            let mut receiver = Receiver::listening(R).unwrap();
            receiver.radio.transition(Tick(0), tx).unwrap();
            let slice = medium
                .slice(R, Tick(start)..Tick(start + 1), &[frame(A, start)], NOISE)
                .unwrap();
            let events = receiver.advance(&slice);
            assert_eq!(decoded(&events), 0);
            assert_eq!(outcomes(&events, A), [Reception::Lost(Loss::Deaf(mode))]);
        }
        let mut receiver = Receiver::listening(R).unwrap();
        let first = medium
            .slice(R, Tick(0)..Tick(30_000), &[frame(A, 0)], NOISE)
            .unwrap();
        let mut events = receiver.advance(&first);
        receiver.radio.transition(Tick(30_000), tx).unwrap();
        let abort = receiver.recompute(Tick(30_000)).unwrap().unwrap();
        assert_eq!(
            abort.outcome,
            Reception::Lost(Loss::Interrupted(RadioMode::Transmit))
        );
        let rest = medium
            .slice(R, Tick(30_000)..Tick(FRAME), &[frame(A, 0)], NOISE)
            .unwrap();
        events.extend(receiver.advance(&rest));
        assert_eq!(decoded(&events), 0);
        assert_eq!(events.len(), 3);
    }

    #[test]
    fn simulation_capture_timing_incompatible_and_missing_power() {
        use super::super::PowerEvidence;
        use Reception::*;
        let medium = channel(-100.);
        let mut trace = trace(&medium, R, &[frame(A, 0), frame(B, 0)]);
        let b = &mut trace[0].signals[1];
        b.profile.spreading_factor = 8;
        b.coupling = Some(0.1);
        b.power = PowerEvidence::Known(-90.);
        let events = replay(&trace);
        assert_eq!(outcomes(&events, A), [Detected, Lost(Loss::Acquisition)]);
        assert_eq!(outcomes(&events, B), [Lost(Loss::IncompatibleModem)]);
        trace[0].signals[1].power = PowerEvidence::Unknown;
        assert_eq!(outcomes(&replay(&trace), A), [Detected, Unknown]);
        trace[0].signals[1].profile = trace[0].receiver;
        trace[0].signals[1].coupling = Some(1.);
        trace[0].signals[1].power = PowerEvidence::Known(-116.);
        assert_eq!(outcomes(&replay(&trace), B), [Lost(Loss::BelowSensitivity)]);
        assert_eq!(decoded(&replay(&trace)), 1);
    }
}
