use super::{medium::ReferencePath, profiles::tests::mixed, *};
use crate::analysis::jobs::CancellationToken;

// Observe uncapped scheduler and receiver decisions only in these small tests.
// No dependency on diagnostic selection, capacity, or serialization.
#[derive(Debug, PartialEq)]
pub(super) enum Decision {
    Event(clock::Event),
    Action(Box<(protocol::Row, protocol::Packet)>),
    Interval(EnergySlice, Option<bool>, bool),
    IndexedOverlap,
}

thread_local! {
    static LOG: std::cell::RefCell<Option<Vec<Decision>>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn observe(decision: impl FnOnce() -> Decision) {
    LOG.with_borrow_mut(|log| {
        if let Some(log) = log {
            log.push(decision());
        }
    });
}

struct Trial {
    report: SimulationReport,
    decisions: Vec<Decision>,
    indexed_overlaps: usize,
}

fn capture(run: impl FnOnce() -> Result<SimulationReport, SimError>) -> Trial {
    LOG.set(Some(vec![]));
    let report = run().unwrap();
    let mut decisions = LOG.take().unwrap();
    // Test the execution path separately from the scientific decisions.
    let observations = decisions.len();
    decisions.retain(|d| !matches!(d, Decision::IndexedOverlap));
    assert!(decisions.iter().any(|d| matches!(d, Decision::Action(..))));
    Trial {
        report,
        indexed_overlaps: observations - decisions.len(),
        decisions,
    }
}

fn matrix(
    count: u64,
    mut link: impl FnMut(u64, u64) -> (f64, PowerEvidence),
) -> Vec<ReferencePath> {
    let mut paths = vec![];
    for tx in 1..=count {
        for rx in 1..=count {
            if tx != rx {
                let (range, power) = link(tx, rx);
                paths.push(ReferencePath::new(tx, rx, range, power));
            }
        }
    }
    paths
}

#[test]
fn simulation_indexed_oracle() {
    let cancel = CancellationToken::new();
    for seed in 0..32 {
        let mut s = mixed();
        s.seed = seed;
        let mut state = seed;
        let mut draw = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            state >> 32
        };
        for id in 6..=6 + draw() % 4 {
            let mut node = s.endpoints[0].clone();
            node.id = id;
            s.endpoints.push(node);
            let mut msg = s.traffic[0].clone();
            msg.id = id + 10;
            msg.source = id;
            msg.at_us = [0, 1024, 4096, 30_000, draw() % 100_000][draw() as usize % 5];
            s.traffic.push(msg);
        }
        let mut paths = matrix(s.endpoints.len() as u64, |_, _| {
            let power = match (seed % 4, draw() % 10) {
                (0, 0) => PowerEvidence::Unknown,
                (1, 0) => PowerEvidence::Bounded {
                    lower_dbm: -116.,
                    upper_dbm: -110.,
                },
                _ => PowerEvidence::Known(
                    [-140., -115., -112., -104., -100., -90.][draw() as usize % 6],
                ),
            };
            (300. * (draw() % 8) as f64, power)
        });
        let input = prepare(s.clone())
            .unwrap()
            .with_reference_paths(paths.clone())
            .unwrap();
        let reference = capture(|| simulate_reference(&input, &cancel));
        assert_eq!(reference.report.status, RunStatus::Reached);
        assert!(!reference.report.trace_truncated && !reference.report.trace.is_empty());
        s.endpoints.reverse();
        s.traffic.reverse();
        paths.reverse();
        for rows in [100_000, 1, 0] {
            s.limits.trace_rows = rows;
            let input = prepare(s.clone())
                .unwrap()
                .with_reference_paths(paths.clone())
                .unwrap();
            let indexed = capture(|| simulate_indexed(&input, &cancel));
            assert_eq!(reference.decisions, indexed.decisions);
            if rows == 100_000 {
                assert_eq!(reference.report, indexed.report);
            } else {
                assert_eq!(indexed.report.trace_truncated, rows == 1);
                assert_eq!(indexed.report.trace.len(), rows as usize);
                assert_eq!(reference.report.summary, indexed.report.summary);
                assert_eq!(reference.report.nodes, indexed.report.nodes);
                assert_eq!(reference.report.recipients, indexed.report.recipients);
            }
        }
    }
}

#[test]
fn simulation_indexed_oracle_weak_energy() {
    let cancel = CancellationToken::new();
    let mut scenario = mixed();
    for i in [1, 3, 4] {
        scenario.endpoints[i] = scenario.endpoints[0].clone();
        scenario.endpoints[i].id = i as u64 + 1;
    }
    scenario.traffic.truncate(1);
    for tx in [2, 4] {
        let mut message = scenario.traffic[0].clone();
        message.id += tx;
        message.source = tx;
        scenario.traffic.push(message);
        let paths = matrix(5, |source, rx| {
            let power = match (source, rx) {
                (1, 3) => -100.,
                (_, 3) => -104.,
                _ => -145.,
            };
            (300., PowerEvidence::Known(power))
        });
        let input = prepare(scenario.clone())
            .unwrap()
            .with_reference_paths(paths)
            .unwrap();
        let reference = capture(|| simulate_reference(&input, &cancel));
        let indexed = capture(|| simulate_indexed(&input, &cancel));
        assert_eq!(reference.indexed_overlaps, 0);
        assert!(indexed.indexed_overlaps > 0);
        assert_eq!(reference.decisions, indexed.decisions);
        assert_eq!(reference.report, indexed.report);
        assert_eq!(indexed.report.summary.delivered, u32::from(tx == 2));
    }
}

#[test]
fn simulation_indexed_oracle_trial_order() {
    use crate::headless::simulation::{ScenarioArtifact, SimulationRequest};
    let cancel = CancellationToken::new();
    let batch = |workers| {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .unwrap();
        let mut variants =
            ["relay-v1", "relay-off-v1"].map(|id| ScenarioArtifact::example(id).unwrap());
        for v in &mut variants {
            v.scenario.limits.memory_bytes /= 2;
        }
        let request =
            SimulationRequest::new(variants.to_vec(), vec![8, 1, 7, 2, 4], 128, &cancel).unwrap();
        pool.install(|| request.run(&cancel).unwrap())
    };
    let serial = batch(1);
    let parallel = batch(4);
    assert_eq!(
        serde_json::to_vec(&serial).unwrap(),
        serde_json::to_vec(&parallel).unwrap()
    );
    for (left, right) in serial.trials.iter().zip(parallel.trials) {
        assert_eq!(left.runs, right.runs);
    }
}

#[test]
fn simulation_indexed_oracle_sweep_and_fallback() {
    use medium::{ArrivalIndex, Background, Emission};
    let s = prepare(mixed())
        .unwrap()
        .with_reference_paths(matrix(5, |tx, _| {
            (300. * (tx % 3) as f64, PowerEvidence::Known(-117.))
        }))
        .unwrap();
    let mut medium = build_medium(&s.radios(), &CancellationToken::new()).unwrap();
    medium.profiles.get_mut(&2).unwrap().frequency_hz += 62_500;
    medium.profiles.get_mut(&3).unwrap().spreading_factor = 8;
    let mut frames = [4, 2, 1, 3].map(|tx| Emission {
        tx,
        start: Tick(0),
        end: Tick(300),
    });
    let bg = Background::ResidualDbm(-120.);
    for _ in 0..4 {
        let window = Tick(0)..Tick(300);
        let mut index = ArrivalIndex::build(&medium, 5, window.clone(), &frames, bg)
            .unwrap()
            .unwrap();
        for from in [Tick(0), Tick(1), Tick(2)] {
            assert_eq!(
                *index.advance(from),
                medium.slice(5, from..window.end, &frames, bg).unwrap()
            );
        }
        frames.rotate_left(1);
    }
    // An intervening end requires the exact splitter. Never reuse a stale signal.
    assert!(
        ArrivalIndex::build(&medium, 5, Tick(0)..Tick(301), &frames, bg)
            .unwrap()
            .is_none()
    );
}

#[test]
fn simulation_indexed_oracle_limits() {
    let cancel = CancellationToken::new();
    let paths = matrix(5, |_, _| (300., PowerEvidence::Known(-97.)));
    for (bytes, work, why) in [
        (1024, 64_000_000, limits::Exhaustion::Memory),
        (256 * 1024 * 1024, 125, limits::Exhaustion::Work),
    ] {
        let mut scenario = mixed();
        scenario.limits.memory_bytes = bytes;
        scenario.limits.work_units = work;
        let input = prepare(scenario)
            .unwrap()
            .with_reference_paths(paths.clone())
            .unwrap();
        let reference = simulate_reference(&input, &cancel).unwrap();
        let indexed = simulate_indexed(&input, &cancel).unwrap();
        assert_eq!(reference, indexed);
        assert_eq!(indexed.status, RunStatus::Incomplete(why));
        assert!(indexed.recipients.is_empty());
    }
}
