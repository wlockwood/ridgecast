//! Optional worker diagnostics. Each constant-power interval has one row per
//! contributing signal, keyed by receiver and interval. Keep *every* overlapping
//! signal for selected frames, including energy from unrelated protocol families.
//! A truncated trace cannot prove absence of a contributor or a later success.
use super::{
    AccessDecision, EnergySlice, RadioId, Reception, SimError,
    access::Reason,
    clock::Context,
    protocol::{Body, Detail, Header, Op, Packet, Row},
    receiver::Collision,
};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Part {
    Group,
    Request,
    Ack,
    PathReply,
    Reciprocal,
}

impl From<Packet> for Part {
    fn from(packet: Packet) -> Self {
        match packet.header {
            Header::Direct(d) => match d.body {
                Body::Data => Self::Request,
                Body::Ack => Self::Ack,
                Body::PathReply(_) => Self::PathReply,
                Body::Reciprocal(_) => Self::Reciprocal,
            },
            _ => Self::Group,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub enum Decision {
    Policy(Op),
    Transmit {
        end_us: u64,
        ready_us: u64,
        missed_busy: bool,
    },
    Defer {
        retry_us: u64,
        reason: Reason,
    },
    Drop(Reason),
    UnknownCad,
    Radio {
        arrival_us: u64,
        outcome: Reception,
        #[serde(skip_serializing_if = "Option::is_none")]
        collision: Option<Collision>,
    },
    Signal {
        end_us: u64,
        arrival_us: u64,
        power_dbm: Option<(f64, f64)>,
        coupling: Option<f64>,
        snr_db: Option<(f64, f64)>,
        sinr_db: Option<(f64, f64)>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Frame {
    pub tx: RadioId,
    pub start_us: u64,
}

#[derive(Clone, Copy)]
pub(super) struct Origin {
    pub message: u64,
    pub attempt: u8,
    pub part: Part,
    pub frame: Frame,
    pub event: u32,
}

/// Local identities are for the active study. Export with SimulationReport::redacted.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TraceRow {
    /// This decision is diagnostic only, at or beyond uncertain RF evidence.
    pub provisional: bool,
    pub at_us: u64,
    pub actor: RadioId,
    pub message: u64,
    pub attempt: u8,
    pub part: Part,
    pub frame: Option<Frame>,
    /// Scheduler ID, absent for integration between scheduled events.
    pub event: Option<u32>,
    /// RF observations and forwards point to the access event that emitted
    /// the incoming frame. Other scheduled events carry their scheduling parent.
    pub parent_event: Option<u32>,
    pub rule: &'static str,
    pub decision: Decision,
}

impl TraceRow {
    pub(super) fn from_row(
        row: Row,
        packet: Packet,
        cx: &Context<'_>,
        emission_event: Option<u32>,
    ) -> Self {
        let (rule, decision) = match row.detail {
            Detail::Policy(action) => (action.rule, Decision::Policy(action.op)),
            Detail::Access(AccessDecision::Transmit {
                emission,
                ready,
                missed_busy,
            }) => (
                "access.transmit",
                Decision::Transmit {
                    end_us: emission.end.0,
                    ready_us: ready.0,
                    missed_busy,
                },
            ),
            Detail::Access(AccessDecision::Defer { retry_at, reason }) => (
                "access.defer",
                Decision::Defer {
                    retry_us: retry_at.0,
                    reason,
                },
            ),
            Detail::Access(AccessDecision::Drop(reason)) => ("access.drop", Decision::Drop(reason)),
            Detail::Access(AccessDecision::UnknownCad) => {
                ("access.unknown_cad", Decision::UnknownCad)
            }
            Detail::Radio(r) => (
                if r.collision.is_some() {
                    "receiver.collision"
                } else {
                    "receiver.phase"
                },
                Decision::Radio {
                    arrival_us: r.arrival.0,
                    outcome: r.outcome,
                    collision: r.collision,
                },
            ),
        };
        Self {
            provisional: false,
            at_us: row.at.0,
            actor: row.actor,
            message: row.message,
            attempt: row.attempt.0,
            part: packet.into(),
            frame: row.frame.map(|f| Frame {
                tx: f.tx,
                start_us: f.start.0,
            }),
            event: cx.event().map(|e| e.id),
            parent_event: emission_event.or_else(|| cx.event().and_then(|e| e.parent)),
            rule,
            decision,
        }
    }
}

#[derive(Default)]
pub(super) struct Recorder {
    pub rows: Vec<TraceRow>,
    pub truncated: bool,
    limit: usize,
    allowance: u64,
    selected: Option<u64>,
    pub collision_receiver: Option<RadioId>,
    pub live: Option<LiveBatch>,
}

/// Display events from one complete scheduler boundary. The display can omit
/// events at crowded boundaries without changing model outcomes or the trace.
#[derive(Default)]
pub struct LiveBatch {
    pub until_us: u64,
    pub events: Vec<TraceRow>,
    pub omitted: usize,
}

impl LiveBatch {
    pub(super) fn record(&mut self, row: &TraceRow) {
        if matches!(
            row.decision,
            Decision::Transmit { .. }
                | Decision::Radio {
                    outcome: Reception::Decoded,
                    ..
                }
                | Decision::Radio {
                    collision: Some(_),
                    ..
                }
                | Decision::Policy(Op::Deliver | Op::Confirm)
        ) {
            if self.events.len() < 512 {
                self.events.push(row.clone());
            } else {
                self.omitted += 1;
            }
        }
    }
}

impl Recorder {
    pub fn configure(&mut self, limit: u32, selected: Option<u64>) {
        self.limit = limit as usize;
        self.selected = selected;
    }

    /// The model has priority. Releasing the whole buffer avoids a second
    /// allocation to shrink it and keeps the retained prefix unambiguous.
    pub fn fit_in(&mut self, bytes: u64) {
        self.allowance = bytes;
        if (self.rows.capacity() * size_of::<TraceRow>()) as u64 > bytes {
            self.rows = Vec::new();
            self.truncated = true;
        }
        #[cfg(feature = "test-support")]
        super::benchmarks::remaining(bytes - (self.rows.capacity() * size_of::<TraceRow>()) as u64);
    }

    pub fn selected(&self, message: u64) -> bool {
        self.enabled()
            && self.collision_receiver.is_none()
            && self.selected.is_none_or(|id| id == message)
    }
    pub fn enabled(&self) -> bool {
        self.limit != 0 && !self.truncated
    }

    pub fn push(&mut self, row: TraceRow) {
        if self.truncated || self.rows.len() >= self.limit {
            self.truncated = true;
            return;
        }
        let old = self.rows.capacity();
        if self.rows.len() == old {
            // Both buffers may coexist while Vec grows. The v1 detail cap
            // bounds capacity arithmetic to at most 100,000 rows.
            let next = (old * 2).max(1).min(self.limit);
            if ((old + next) * size_of::<TraceRow>()) as u64 > self.allowance
                || self.rows.try_reserve_exact(next - old).is_err()
            {
                self.truncated = true;
                return;
            }
            #[cfg(feature = "test-support")]
            super::benchmarks::remaining(
                self.allowance - ((old + next) * size_of::<TraceRow>()) as u64,
            );
        }
        self.rows.push(row);
    }

    pub fn signals(&mut self, slice: &EnergySlice, origins: &[Origin]) -> Result<(), SimError> {
        if self.limit == 0 || self.truncated {
            return Ok(());
        }
        let lookup = |tx| origins.iter().find(|o| o.frame.tx == tx);
        if !slice
            .signals
            .iter()
            .any(|s| lookup(s.tx).is_some_and(|o| self.selected(o.message)))
        {
            return Ok(());
        }
        for signal in &slice.signals {
            let origin =
                lookup(signal.tx).ok_or(SimError::InvalidInput("Missing signal origin"))?;
            let power_dbm = signal.power.bounds();
            let snr_db = power_dbm
                .zip(slice.residual_dbm)
                .map(|((low, high), noise)| (low - noise, high - noise));
            let rule = if power_dbm.is_none() {
                "rf.unknown_power"
            } else if signal.coupling.is_none() {
                "rf.unknown_coupling"
            } else {
                "rf.energy"
            };
            let decision = Decision::Signal {
                end_us: slice.interval.end.0,
                arrival_us: signal.arrival.start.0,
                power_dbm,
                coupling: signal.coupling,
                snr_db,
                sinr_db: slice.sinr_bounds_db(signal.tx),
            };
            self.push(TraceRow {
                provisional: false,
                at_us: slice.interval.start.0,
                actor: slice.rx,
                message: origin.message,
                attempt: origin.attempt,
                part: origin.part,
                frame: Some(origin.frame),
                event: None,
                parent_event: Some(origin.event),
                rule,
                decision,
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::{limits::Budget, scenario::Limits};

    #[test]
    fn simulation_trace_budget_reclaims_before_model_growth() {
        let bytes = size_of::<TraceRow>() as u64;
        let mut budget = Budget::new(Limits {
            memory_bytes: 4 * bytes,
            ..Limits::default()
        });
        budget.reserve(bytes).unwrap();
        budget.diagnostics.configure(100, None);
        let row = TraceRow {
            provisional: false,
            at_us: 1,
            actor: 1,
            message: 1,
            attempt: 0,
            part: Part::Group,
            frame: None,
            event: Some(1),
            parent_event: None,
            rule: "access.unknown_cad",
            decision: Decision::UnknownCad,
        };
        budget.diagnostics.push(row.clone());
        budget.diagnostics.push(row.clone());
        assert_eq!(budget.diagnostics.rows.len(), 2);
        assert!(!budget.diagnostics.truncated);
        // Reallocating a one-row model vector temporarily needs two more
        // rows, even though the final extra capacity is only one row.
        assert_eq!(budget.growth::<TraceRow>(1).unwrap(), 1);
        assert!(budget.diagnostics.truncated);
        assert_eq!(budget.diagnostics.rows.capacity(), 0);
        budget.diagnostics.push(row);
        assert!(budget.diagnostics.rows.is_empty());
        budget.reserve(2 * bytes).unwrap();
        assert!(budget.reserve(1).is_err());
    }
}
