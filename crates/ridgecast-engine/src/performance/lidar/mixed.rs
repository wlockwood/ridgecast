//! Diagnostic mixed-device cohorts. Results never qualify production routing.
use super::fixture::{Fixture, Reference};
use crate::engine::gpu::GpuEngine;
use crate::engine::lidar::surface::{
    compiler::BuildTimings,
    memory,
    runtime::{self, BenchmarkGpu, SurfaceBackend},
};
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

mod process;

pub struct MixedRequest {
    pub cache_path: PathBuf,
    pub adapters: Vec<Arc<GpuEngine>>,
    pub workers: Vec<usize>,
    pub side: usize,
    pub dense: bool,
    pub jobs: usize,
    pub trials: usize,
    pub budget: Duration,
}

#[derive(Serialize)]
pub struct MixedReport {
    pub fixture_checksum: String,
    pub side: usize,
    pub dense: bool,
    pub jobs: usize,
    pub compiler_initialization_seconds: f64,
    pub host_limit_bytes: u64,
    pub aggregate_device_limit_bytes: u64,
    pub scratch_limit_bytes: u64,
    pub records: Vec<MixedRecord>,
}
#[derive(Serialize)]
pub struct MixedRecord {
    pub workers: usize,
    pub slots: usize,
    pub adapters: Vec<String>,
    pub first_observation: Option<CohortTiming>,
    pub warm_trials: Vec<CohortTiming>,
    pub unavailable_reason: Option<String>,
}
#[derive(Serialize)]
pub struct CohortTiming {
    pub wall_seconds: f64,
    pub process: process::Delta,
    pub lanes: Vec<LaneTiming>,
    pub correctness_verified: bool,
}
#[derive(Serialize)]
pub struct LaneTiming {
    pub lane: usize,
    pub adapter: Option<String>,
    pub completed_jobs: Vec<usize>,
    pub jobs: Vec<BuildTimings>,
}

struct Scenario {
    lanes: Vec<Option<Arc<BenchmarkGpu>>>,
    identities: Vec<Option<String>>,
    unavailable: Option<String>,
}

/// Separate experiment results: multi-device records must never be interpreted
/// as single-adapter calibration by the application's conservative selector.
/// Runs on a worker. Compares CPU-only cohorts at 1..N slots, each adapter paired with a CPU
/// lane, and (with 2+ adapters) every device together. Each record gets one first-use
/// observation plus `trials` warm ones; records that cannot run carry `unavailable_reason`.
/// Cancellation returns `Err`; a failing scenario only marks its own record.
pub fn benchmark_mixed(
    request: MixedRequest,
    cancel: &AtomicBool,
    progress: &mut dyn FnMut(&str),
) -> Result<MixedReport, String> {
    if !matches!(request.side, 256 | 1024 | 2048)
        || !(1..=128).contains(&request.jobs)
        || !(5..=15).contains(&request.trials)
        || request.workers.is_empty()
        || request.workers.len() > 64
        || request.workers.contains(&0)
        || request.adapters.len() >= 64
        || request.jobs <= request.adapters.len()
        || request.budget.is_zero()
    {
        return Err("Invalid mixed benchmark geometry, worker allowance, trials or budget.".into());
    }
    std::fs::create_dir_all(&request.cache_path).map_err(|e| e.to_string())?;
    let scratch = tempfile::Builder::new()
        .prefix("mixed-lidar-")
        .tempdir_in(&request.cache_path)
        .map_err(|e| e.to_string())?;
    let fixture = Fixture::new(scratch.path(), request.side, request.dense, &|| {
        cancel.load(Ordering::Relaxed)
    })?;
    let reference = fixture.reference(cancel, &|| cancel.load(Ordering::Relaxed))?;
    let initialization = Instant::now();
    let compilers = request
        .adapters
        .iter()
        .map(|gpu| BenchmarkGpu::new(gpu).map_err(|e| e.to_string()))
        .collect::<Vec<_>>();
    let mut scenarios = Vec::new();
    // CPU-only at each matching concurrency, plus the existing two-slot policy.
    let maximum_slots = (compilers.len() + 1).max(2).min(request.jobs);
    for slots in 1..=maximum_slots {
        scenarios.push(Scenario {
            lanes: vec![None; slots],
            identities: vec![None; slots],
            unavailable: None,
        });
    }
    if request.jobs >= 2 {
        for (gpu, compiler) in request.adapters.iter().zip(&compilers) {
            scenarios.push(Scenario {
                lanes: vec![None, compiler.as_ref().ok().cloned()],
                identities: vec![None, Some(gpu.identity().to_owned())],
                unavailable: compiler.as_ref().err().cloned(),
            });
        }
    }
    if compilers.len() > 1 && request.jobs > compilers.len() {
        scenarios.push(Scenario {
            lanes: std::iter::once(None)
                .chain(
                    compilers
                        .iter()
                        .map(|compiler| compiler.as_ref().ok().cloned()),
                )
                .collect(),
            unavailable: compilers
                .iter()
                .filter_map(|compiler| compiler.as_ref().err())
                .next()
                .map(|error| format!("All-device cohort unavailable: {error}")),
            identities: std::iter::once(None)
                .chain(
                    request
                        .adapters
                        .iter()
                        .map(|gpu| Some(gpu.identity().to_owned())),
                )
                .collect(),
        });
    }
    let mut report = MixedReport {
        fixture_checksum: fixture.checksum.clone(),
        side: request.side,
        dense: request.dense,
        jobs: request.jobs,
        compiler_initialization_seconds: initialization.elapsed().as_secs_f64(),
        host_limit_bytes: memory::available(),
        aggregate_device_limit_bytes: 256 * 1024 * 1024,
        scratch_limit_bytes: 256 * 1024 * 1024,
        records: Vec::new(),
    };
    let started = Instant::now();
    let hardware_workers = std::thread::available_parallelism().map_or(1, usize::from);
    let mut workers = request.workers;
    workers
        .iter_mut()
        .for_each(|n| *n = (*n).min(hardware_workers));
    workers.sort_unstable();
    workers.dedup();
    for workers in workers {
        let base = report.records.len();
        for scenario in &scenarios {
            report.records.push(MixedRecord {
                workers,
                slots: scenario.lanes.len(),
                adapters: scenario.identities.iter().flatten().cloned().collect(),
                first_observation: None,
                warm_trials: Vec::new(),
                unavailable_reason: scenario
                    .unavailable
                    .clone()
                    .or_else(|| fixture.admit_slots(scenario.lanes.len()).err()),
            });
        }
        for trial in 0..=request.trials {
            // Rotate order to reduce systematic cache/thermal advantages.
            for offset in 0..scenarios.len() {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Mixed benchmark canceled.".into());
                }
                let index = (offset + trial) % scenarios.len();
                let record = &mut report.records[base + index];
                if record.unavailable_reason.is_some() {
                    continue;
                }
                if started.elapsed() >= request.budget {
                    record.unavailable_reason = Some(
                        "Budget expired before five or more requested complete warm trials.".into(),
                    );
                    continue;
                }
                progress(&format!(
                    "{} workers, {} slots, {} GPUs: observation {trial}/{}",
                    workers,
                    record.slots,
                    record.adapters.len(),
                    request.trials
                ));
                // Previous cohorts have joined. Idle cards must not consume
                // another card's aggregate reservation (especially 2048 grids).
                for compiler in compilers
                    .iter()
                    .filter_map(|compiler| compiler.as_ref().ok())
                {
                    if !scenarios[index]
                        .lanes
                        .iter()
                        .flatten()
                        .any(|active| Arc::ptr_eq(active, compiler))
                    {
                        compiler.release_idle_buffers();
                    }
                }
                match cohort(
                    &fixture,
                    &reference,
                    &scenarios[index],
                    workers,
                    request.jobs,
                    cancel,
                ) {
                    Ok(timing) if trial == 0 => record.first_observation = Some(timing),
                    Ok(timing) => record.warm_trials.push(timing),
                    Err(error) => record.unavailable_reason = Some(error),
                }
            }
        }
    }
    Ok(report)
}

/// Builds `jobs` copies of the fixture across the scenario's lanes (a `None` lane is CPU),
/// splitting the host build-memory budget evenly per lane, and returns per-lane timings.
/// Errs unless every job completed exactly once.
fn cohort(
    fixture: &Fixture,
    reference: &Reference,
    scenario: &Scenario,
    workers: usize,
    jobs: usize,
    cancel: &AtomicBool,
) -> Result<CohortTiming, String> {
    fixture.admit_slots(scenario.lanes.len())?;
    let allowance = memory::available() / scenario.lanes.len() as u64;
    let before = process::Snapshot::capture();
    let started = Instant::now();
    let mut completed = run_queue(jobs, scenario.lanes.len(), cancel, &|lane, job| {
        let gpu = scenario.lanes[lane].clone();
        let backend = if gpu.is_some() {
            SurfaceBackend::Gpu
        } else {
            SurfaceBackend::Cpu
        };
        let timing = memory::with_available(allowance, || {
            runtime::with_benchmark_gpu(gpu, || {
                fixture.run(backend, workers, 1, reference, cancel, &|| {
                    cancel.load(Ordering::Relaxed)
                })
            })
        })?;
        Ok((lane, job, timing))
    })?;
    let wall_seconds = started.elapsed().as_secs_f64();
    let process = process::Snapshot::capture().delta(before);
    completed.sort_by_key(|(_, job, _)| *job);
    if completed.len() != jobs
        || completed
            .iter()
            .enumerate()
            .any(|(expected, (_, job, _))| expected != *job)
    {
        return Err("Mixed cohort did not publish every requested job exactly once.".into());
    }
    let mut lanes = scenario
        .identities
        .iter()
        .enumerate()
        .map(|(lane, adapter)| LaneTiming {
            lane,
            adapter: adapter.clone(),
            completed_jobs: Vec::new(),
            jobs: Vec::new(),
        })
        .collect::<Vec<_>>();
    for (lane, job, timing) in completed {
        lanes[lane].completed_jobs.push(job);
        lanes[lane].jobs.push(timing);
    }
    Ok(CohortTiming {
        wall_seconds,
        process,
        lanes,
        correctness_verified: true,
    })
}

/// Runs jobs `0..jobs` on `lanes` threads. Lane `n` starts with job `n`; later jobs are taken
/// from a shared counter, so faster lanes do more. Any failure stops the other lanes at their
/// next job boundary, and all threads are joined before returning.
fn run_queue<T: Send>(
    jobs: usize,
    lanes: usize,
    cancel: &AtomicBool,
    work: &(impl Fn(usize, usize) -> Result<T, String> + Sync),
) -> Result<Vec<T>, String> {
    if lanes == 0 || lanes > jobs || cancel.load(Ordering::Relaxed) {
        return Err("Invalid or canceled cohort.".into());
    }
    let next = AtomicUsize::new(lanes);
    let failed = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let handles = (0..lanes)
            .map(|lane| {
                let next = &next;
                let failed = &failed;
                scope.spawn(move || {
                    let mut output = Vec::new();
                    let mut job = lane;
                    while job < jobs {
                        if cancel.load(Ordering::Relaxed) || failed.load(Ordering::Relaxed) {
                            return Err("Mixed cohort canceled or another lane failed.".into());
                        }
                        match work(lane, job) {
                            Ok(value) => output.push(value),
                            Err(error) => {
                                failed.store(true, Ordering::Relaxed);
                                return Err(error);
                            }
                        }
                        job = next.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(output)
                })
            })
            .collect::<Vec<_>>();
        // Join all lanes before freeing fixtures, device reservations or scratch.
        let results = handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("Mixed benchmark lane terminated.".into()))
            })
            .collect::<Vec<_>>();
        let errors = results
            .iter()
            .filter_map(|result| result.as_ref().err())
            .cloned()
            .collect::<Vec<_>>();
        if !errors.is_empty() {
            return Err(errors.join("; "));
        }
        results
            .into_iter()
            .try_fold(Vec::new(), |mut output, result| {
                output.extend(result?);
                Ok(output)
            })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Barrier, Mutex};

    #[test]
    fn shared_queue_runs_every_job_once_and_starts_each_lane() {
        let starts = Barrier::new(3);
        let seen = Mutex::new(Vec::new());
        let output = run_queue(17, 3, &AtomicBool::new(false), &|lane, job| {
            if job < 3 {
                assert_eq!(lane, job);
                starts.wait();
            }
            seen.lock().unwrap().push(job);
            Ok(job)
        })
        .unwrap();
        assert_eq!(output.len(), 17);
        let mut seen = seen.into_inner().unwrap();
        seen.sort();
        assert_eq!(seen, (0..17).collect::<Vec<_>>());
    }

    #[test]
    fn cancellation_and_failure_never_produce_a_successful_cohort() {
        let cancel = AtomicBool::new(true);
        assert!(run_queue(6, 3, &cancel, &|_, _| Ok(())).is_err());
        let cancel = AtomicBool::new(false);
        assert!(run_queue(6, 3, &cancel, &|_, _| Err::<(), _>("device failed".into())).is_err());
        // A diagnostic failure does not cancel the caller's next CPU baseline.
        assert!(!cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn cpu_cohorts_publish_all_jobs_with_one_shared_worker_allowance() {
        let root = tempfile::tempdir().unwrap();
        let report = benchmark_mixed(
            MixedRequest {
                cache_path: root.path().to_owned(),
                adapters: Vec::new(),
                workers: vec![2],
                side: 256,
                dense: false,
                jobs: 6,
                trials: 5,
                // A ceiling, not a delay: the run takes about 9 s alone, but the whole suite
                // competing for CPU on a CI runner stretched it past the old 60 s.
                budget: Duration::from_secs(600),
            },
            &AtomicBool::new(false),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(report.records.len(), 2);
        for record in &report.records {
            assert!(
                record.unavailable_reason.is_none(),
                "{:?}",
                record.unavailable_reason
            );
            assert_eq!(record.warm_trials.len(), 5);
            for trial in &record.warm_trials {
                assert!(trial.correctness_verified);
                assert_eq!(
                    trial
                        .lanes
                        .iter()
                        .map(|lane| lane.completed_jobs.len())
                        .sum::<usize>(),
                    6
                );
            }
        }
        assert_eq!(
            std::fs::read_dir(root.path()).unwrap().count(),
            0,
            "scratch must be removed"
        );
    }

    #[test]
    fn mixed_lanes_share_one_cpu_pool() {
        let cancel = AtomicBool::new(false);
        let workers = std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(2);
        // Keep this cohort's pool alive across jobs. Concurrent tests may
        // otherwise retire an idle configuration and later recreate its threads.
        let ids = runtime::with_config(
            runtime::CompileConfig {
                backend: SurfaceBackend::Cpu,
                workers,
            },
            || {
                runtime::cpu_stage(&cancel, || {
                    run_queue(18, 3, &cancel, &|_, _| {
                        runtime::with_config(
                            runtime::CompileConfig {
                                backend: SurfaceBackend::Cpu,
                                workers,
                            },
                            || {
                                runtime::cpu_stage(&cancel, || {
                                    assert_eq!(rayon::current_num_threads(), workers);
                                    std::thread::sleep(Duration::from_millis(2));
                                    Ok(std::thread::current().id())
                                })
                                .map_err(|e| e.to_string())
                            },
                        )
                    })
                    .map_err(|detail| {
                        crate::engine::lidar::SurfaceError::new(
                            crate::engine::lidar::SurfaceErrorCode::SurfaceTooLarge,
                            detail,
                        )
                    })
                })
            },
        )
        .unwrap();
        let unique = ids.into_iter().collect::<std::collections::HashSet<_>>();
        assert!(unique.len() <= workers, "lanes must share the same workers");
    }

    #[test]
    fn canceled_real_cohort_leaves_no_scratch_artifacts() {
        let root = tempfile::tempdir().unwrap();
        assert!(
            benchmark_mixed(
                MixedRequest {
                    cache_path: root.path().to_owned(),
                    adapters: Vec::new(),
                    workers: vec![1],
                    side: 256,
                    dense: true,
                    jobs: 6,
                    trials: 5,
                    budget: Duration::from_secs(60),
                },
                &AtomicBool::new(true),
                &mut |_| {}
            )
            .is_err()
        );
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
