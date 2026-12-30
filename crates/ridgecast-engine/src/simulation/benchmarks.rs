//! Opt-in, offline scale measurements for the desktop test harness.
use std::{cell::Cell, sync::mpsc};

thread_local! {
    static REMAINING: Cell<u64> = const { Cell::new(u64::MAX) };
    static START: Cell<Option<mpsc::Sender<()>>> = const { Cell::new(None) };
}

pub(super) fn remaining(bytes: u64) {
    REMAINING.set(REMAINING.get().min(bytes));
}

pub(super) fn integrating() {
    if let Some(tx) = START.take() {
        let _ = tx.send(());
    }
}

use super::{
    PowerEvidence, PreparedScenario, RunStatus, SimError, medium::ReferencePath, prepare,
    scenario::Limits, simulate_indexed, simulate_reference,
};
use crate::{analysis::jobs::CancellationToken, headless::simulation::ScenarioArtifact};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug)]
enum Load {
    Quiet,
    Burst,
    Saturated,
}

fn workload(n: u64, load: Load, trace_rows: u32) -> PreparedScenario {
    let mut s = ScenarioArtifact::example("relay-v1").unwrap().scenario;
    s.limits = Limits {
        trace_rows,
        ..Default::default()
    };
    let mut endpoint = s.endpoints[0].clone();
    s.endpoints = (1..=n)
        .map(|id| {
            endpoint.id = id;
            endpoint.clone()
        })
        .collect();
    let mut message = s.traffic.remove(0);
    message.recipients = vec![n];
    message.deadline_us = 1_900_000;
    let waves = match load {
        Load::Quiet => 5,
        Load::Burst => 1,
        Load::Saturated => 8,
    };
    for wave in 0..waves {
        let senders = match load {
            Load::Quiet => 1,
            _ => n - 1,
        };
        for source in 1..=senders {
            message.id += 1;
            message.source = source;
            message.at_us = wave * if senders == 1 { 400_000 } else { 10_000 };
            s.traffic.push(message.clone());
        }
    }
    let mut paths = vec![];
    for tx in 1..=n {
        for rx in 1..=n {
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
    prepare(s).unwrap().with_reference_paths(paths).unwrap()
}

fn p95(mut times: Vec<Duration>) -> f64 {
    times.sort_unstable();
    times[(times.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1e3
}

fn cancel_ms(input: &PreparedScenario) -> f64 {
    let mut samples = vec![];
    // Ignore races that finish normally. Allow a bounded number of retries.
    for _ in 0..60 {
        let (tx, rx) = mpsc::channel();
        let cancel = CancellationToken::new();
        thread::scope(|scope| {
            let token = cancel.clone();
            let worker = scope.spawn(move || {
                START.set(Some(tx));
                let report = simulate_indexed(input, &token).unwrap();
                (report.status, Instant::now())
            });
            rx.recv().unwrap();
            let at = Instant::now();
            cancel.cancel();
            let (status, finished) = worker.join().unwrap();
            if status == RunStatus::Canceled {
                samples.push(finished.duration_since(at));
            }
        });
        if samples.len() == 20 {
            return p95(samples);
        }
    }
    panic!("Too few in-flight cancellations");
}

/// Called by the ignored desktop benchmark with a real headless egui frame.
pub fn simulation_scale_matrix(mut frame: impl FnMut()) {
    frame();
    for n in [8, 32, 64] {
        for load in [Load::Quiet, Load::Burst, Load::Saturated] {
            for cap in [0, 16_384] {
                let input = workload(n, load, cap);
                let token = CancellationToken::new();
                let reference = simulate_reference(&input, &token).unwrap();
                assert_eq!(reference.status, RunStatus::Reached);
                assert_eq!(reference, simulate_indexed(&input, &token).unwrap());
                let done = AtomicBool::new(false);
                let (tx, rx) = mpsc::channel();
                let (wall, peak, ui) = thread::scope(|scope| {
                    let worker = scope.spawn(|| {
                        REMAINING.set(u64::MAX);
                        let mut times = vec![];
                        tx.send(()).unwrap();
                        while times.len() < 3
                            || (times.len() < 1000 && !done.load(Ordering::Acquire))
                        {
                            let at = Instant::now();
                            let report = simulate_indexed(&input, &token).unwrap();
                            times.push(at.elapsed());
                            assert_eq!(report.status, RunStatus::Reached);
                        }
                        times.sort_unstable();
                        (
                            times[times.len() / 2],
                            input.scenario().limits.memory_bytes - REMAINING.get(),
                        )
                    });
                    rx.recv().unwrap();
                    let mut frames = vec![];
                    while frames.len() < 40 || !worker.is_finished() {
                        let at = Instant::now();
                        frame();
                        frames.push(at.elapsed());
                        if frames.len() == 40 {
                            done.store(true, Ordering::Release);
                        }
                    }
                    let (wall, peak) = worker.join().unwrap();
                    (wall, peak, p95(frames))
                });
                let cancel = cancel_ms(&input);
                let speed = reference.observed_until_us as f64 / 1e6 / wall.as_secs_f64();
                eprintln!(
                    "n={n} {load:?} cap={cap} rows={} truncated={} events={} speed={speed:.2} peak={peak} egui_ms={ui:.3} cancel_ms={cancel:.3}",
                    reference.trace.len(),
                    reference.trace_truncated,
                    reference.processed_events
                );
            }
        }
    }
    let mut oversized = ScenarioArtifact::example("relay-v1").unwrap().scenario;
    oversized.endpoints = (1..=500)
        .map(|id| {
            let mut node = oversized.endpoints[0].clone();
            node.id = id;
            node
        })
        .collect();
    let at = Instant::now();
    assert_eq!(
        prepare(oversized).unwrap_err(),
        SimError::InvalidInput("Expected 1–64 radios and at most 4096 messages")
    );
    eprintln!("500 radios rejected in {:?}", at.elapsed());
}
