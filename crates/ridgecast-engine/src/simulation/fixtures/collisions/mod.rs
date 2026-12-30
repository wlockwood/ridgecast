//! Shared synthetic collision experiment. Distances give zero delay.
use crate::{
    analysis::jobs::CancellationToken,
    simulation::{
        EncodedFrame, EnergySlice, Medium, Modem,
        PowerEvidence::Known,
        RadioId, Tick, build_medium,
        medium::{Background, Emission, ReferencePath},
        prepare,
        profiles::{RADIO, tests::mixed},
        time_on_air_us,
    },
};

pub const A: RadioId = 1;
pub const B: RadioId = 2;
pub const R: RadioId = 3;
pub const Q: RadioId = 4;
pub const C: RadioId = 5;
pub const FRAME: u64 = 56_576;
pub const NOISE: Background = Background::ResidualDbm(-120.);

pub fn frame(tx: RadioId, start: u64) -> Emission {
    let packet = EncodedFrame {
        app_bytes: 20,
        ..Default::default()
    };
    let duration = time_on_air_us(&packet, &Modem::Sx127x(RADIO)).unwrap();
    assert_eq!(duration, FRAME);
    Emission {
        tx,
        start: Tick(start),
        end: Tick(start + duration),
    }
}

pub fn channel(b_at_r: f64) -> Medium {
    let paths = [
        (A, R, -100.),
        (B, R, b_at_r),
        (A, Q, -90.),
        (B, Q, -110.),
        (A, B, -130.),
        (B, A, -131.),
        (R, A, -130.),
        (R, B, -130.),
        (R, Q, -130.),
        (C, R, -104.),
        (C, Q, -114.),
    ]
    .map(|(tx, rx, p)| ReferencePath::new(tx, rx, 0., Known(p)));
    let input = prepare(mixed()).unwrap();
    let medium = build_medium(
        &input.radios().with_reference_paths(&paths),
        &CancellationToken::new(),
    )
    .unwrap();
    assert_eq!(medium.received(A, B), Known(-130.));
    assert_eq!(medium.received(B, A), Known(-131.));
    medium
}

pub fn trace(medium: &Medium, rx: RadioId, frames: &[Emission]) -> Vec<EnergySlice> {
    let mut slices = vec![];
    let mut at = Tick(0);
    let until = frames.iter().map(|f| f.end).max().unwrap();
    while at < until {
        let slice = medium.slice(rx, at..until, frames, NOISE).unwrap();
        at = slice.interval.end;
        slices.push(slice);
    }
    slices
}

/// B's first microsecond overlaps the end of an unknown-power A.
/// Vary C's start across B's four-symbol acquisition boundary.
pub fn uncertain_overlap(c_start: u64) -> Vec<EnergySlice> {
    let paths = [
        ReferencePath::new(A, R, 0., crate::simulation::PowerEvidence::Unknown),
        ReferencePath::new(B, R, 0., Known(-100.)),
        ReferencePath::new(C, R, 0., Known(-90.)),
    ];
    let input = prepare(mixed()).unwrap();
    let medium = build_medium(
        &input.radios().with_reference_paths(&paths),
        &CancellationToken::new(),
    )
    .unwrap();
    trace(
        &medium,
        R,
        &[frame(A, 0), frame(B, FRAME - 1), frame(C, c_start)],
    )
}

use crate::simulation::{
    EventKey, RadioEvent, RadioMode, RunState, RunStatus, SimError,
    access::{AccessDecision, AccessPolicy, AccessRecord, AccessScheduler, Request},
    clock::{Context, Event, Kind, RadioModel},
    random::Draws,
    receiver::{Loss, Reception, ReceptionEvent},
    run_until,
};

pub fn policy() -> AccessPolicy {
    AccessPolicy {
        cad_us: 1_024,
        threshold_dbm: -112.,
        miss_ppm: 0,
        slot_us: 100,
        backoff_slots: 4,
        busy_retries: 2,
        turnaround_us: 0,
        airtime_limit_us: 1_000_000,
        capacity: 4,
    }
}

pub fn request(transmission: u64) -> Request {
    Request {
        transmission,
        frame: EncodedFrame {
            app_bytes: 20,
            ..Default::default()
        },
        priority: 0,
        expires: Tick(1_000_000),
    }
}

// S2 adapter for this zero-delay, zero-turnaround experiment only. Arrival
// boundaries coincide with TX boundaries, so each integration has one slice.
struct Experiment {
    medium: Medium,
    radios: Vec<AccessScheduler>,
    active: Vec<Emission>,
    starts: Vec<Emission>,
    receptions: Vec<ReceptionEvent>,
}

impl RadioModel for Experiment {
    type Decision = AccessRecord;

    fn integrate(
        &mut self,
        actor: RadioId,
        from: Tick,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError> {
        let remote: Vec<_> = self
            .active
            .iter()
            .copied()
            .filter(|e| e.tx != actor)
            .collect();
        let slice = self.medium.slice(actor, from..cx.at(), &remote, NOISE)?;
        let radio = &mut self.radios[actor as usize - 1];
        self.receptions.extend(radio.integrate(&slice, cx)?);
        Ok(())
    }

    fn process(&mut self, event: Event, cx: &mut Context<'_>) -> Result<(), SimError> {
        let key = event.key;
        let radio = &mut self.radios[key.actor as usize - 1];
        match key.kind {
            Kind::Timer => {
                assert!(
                    radio
                        .enqueue(cx.at(), request(key.transmission))?
                        .is_empty()
                );
                let (transmission, at) = radio.begin(cx.at())?.unwrap();
                cx.schedule(EventKey {
                    at,
                    kind: Kind::Access,
                    transmission,
                    ..key
                })?;
            }
            Kind::EndTx => {
                self.active.retain(|e| e.tx != key.actor);
                radio
                    .receiver
                    .radio
                    .transition(cx.at(), RadioEvent::Receive)?;
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    fn decide(&self, event: Event, draws: Draws) -> Result<AccessRecord, SimError> {
        self.radios[event.key.actor as usize - 1].decide(event.key.at, draws)
    }

    fn apply(
        &mut self,
        event: Event,
        record: AccessRecord,
        cx: &mut Context<'_>,
    ) -> Result<(), SimError> {
        let key = event.key;
        self.radios[key.actor as usize - 1].apply(record)?;
        let AccessDecision::Transmit { emission, .. } = record.decision() else {
            panic!("unexpected deferral")
        };
        self.active.push(emission);
        self.starts.push(emission);
        cx.schedule(EventKey {
            at: emission.end,
            kind: Kind::EndTx,
            ..key
        })
    }

    fn recompute(&mut self, actor: RadioId, cx: &mut Context<'_>) -> Result<(), SimError> {
        if let Some(abort) = self.radios[actor as usize - 1]
            .receiver
            .recompute(cx.at())?
        {
            self.receptions.push(abort);
        }
        Ok(())
    }
}

fn experiment(timers: &[(RadioId, u64)], cad_us: u32) -> (Vec<Emission>, Vec<ReceptionEvent>) {
    let mut manifest = mixed();
    manifest.traffic.clear();
    manifest.endpoints.truncate(4);
    let input = prepare(manifest).unwrap();
    let radios = (A..=Q)
        .map(|rx| AccessScheduler::new(rx, AccessPolicy { cad_us, ..policy() }).unwrap())
        .collect();
    let mut run = RunState::new(
        input,
        0,
        Experiment {
            medium: channel(-100.),
            radios,
            active: vec![],
            starts: vec![],
            receptions: vec![],
        },
    );
    for &(actor, t) in timers {
        run.schedule(EventKey {
            actor,
            at: Tick(t),
            kind: Kind::Timer,
            transmission: actor,
        })
        .unwrap();
    }
    assert_eq!(
        run_until(&mut run, Tick(120_000), &CancellationToken::new()),
        Ok(RunStatus::Reached)
    );
    let model = run.model().unwrap();
    (model.starts.clone(), model.receptions.clone())
}

#[test]
fn simulation_access_same_tick_clear_and_listening() {
    for cad_us in [0, 1_024] {
        let run = experiment(&[(A, 0), (B, 0)], cad_us);
        assert_eq!(run, experiment(&[(B, 0), (A, 0)], cad_us));
        assert_eq!(run.0, [frame(A, cad_us.into()), frame(B, cad_us.into())]);
        let decoded: Vec<_> = run
            .1
            .iter()
            .filter(|e| e.outcome == Reception::Decoded)
            .map(|e| (e.rx, e.tx))
            .collect();
        assert_eq!(decoded, [(Q, A)]);
    }
    let (starts, adjacent) = experiment(&[(A, 0), (B, FRAME)], 0);
    assert_eq!(starts, [frame(A, 0), frame(B, FRAME)]);
    for rx in [R, Q] {
        assert_eq!(
            adjacent
                .iter()
                .filter(|e| e.rx == rx && e.outcome == Reception::Decoded)
                .map(|e| (e.tx, e.at))
                .collect::<Vec<_>>(),
            [(A, Tick(FRAME)), (B, Tick(113_152))]
        );
    }
    let (_, same) = experiment(&[(R, 0), (A, 0)], 0);
    let (_, late) = experiment(&[(A, 0), (R, 30_000)], 0);
    for (events, loss) in [
        (same, Loss::Deaf(RadioMode::Transmit)),
        (late, Loss::Interrupted(RadioMode::Transmit)),
    ] {
        let mut at_r = events.iter().filter(|e| e.rx == R);
        assert!(at_r.any(|e| e.outcome == Reception::Lost(loss)));
        assert!(
            !events
                .iter()
                .any(|e| e.rx == R && e.outcome == Reception::Decoded)
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| e.rx == Q && e.outcome == Reception::Decoded)
                .count(),
            1
        );
    }
}
