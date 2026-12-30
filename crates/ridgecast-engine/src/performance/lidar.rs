//! Full-path LiDAR calibration, kept separate from propagation work units.
use super::{BenchmarkMode, Estimate, MachineIdentity};
use crate::engine::gpu::GpuEngine;
use crate::engine::lidar::surface::{compiler::StageTiming, runtime::SurfaceBackend};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod display;
pub(crate) use display::{DisplayRow, display_rows};
mod fixture;
pub mod mixed;
mod storage;
#[cfg(test)]
mod tests;
pub use storage::{CacheState, StorageEvidence, storage_identity};

/// Bump when the LiDAR compiler changes enough to invalidate saved timings.
pub const COMPILER_VERSION: u32 = 2;
/// Bump when the synthetic fixture changes; probes from other versions fail `valid`.
pub const FIXTURE_VERSION: u32 = 3;
pub const MAX_PROBES: usize = 64;
pub const MAX_TRIALS: usize = 15;
/// Warm trials needed before a probe may select a CPU configuration or a GPU.
const REQUIRED_TRIALS: usize = 5;
pub(crate) const DESKTOP_FIXTURE_SIDE: usize = 1024;
/// The GPU must beat the fastest observed CPU time by this factor (15%) to be selected.
const GPU_MARGIN: f64 = 1.15;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LidarProbeKey {
    pub machine: MachineIdentity,
    pub compiler_version: u32,
    pub fixture_version: u32,
    pub adapter: Option<String>,
    pub workers: usize,
    pub side: usize,
    pub spacing_m: f64,
    pub dense: bool,
    pub cohort_jobs: usize,
    #[serde(default = "one_slot")]
    pub pipeline_slots: usize,
    pub storage_identity: Option<String>,
    /// The OS cache is never flushed. First use is not described as cold.
    pub warm: bool,
    #[serde(default)]
    pub session: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LidarTrial {
    pub cpu_wall_seconds: f64,
    pub gpu_wall_seconds: Option<f64>,
    pub stages: Vec<StageTiming>,
    #[serde(default)]
    pub gpu_stages: Vec<StageTiming>,
    #[serde(default)]
    pub gpu_unavailable_reason: Option<String>,
    pub correctness_verified: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LidarProbe {
    pub key: LidarProbeKey,
    pub trials: Vec<LidarTrial>,
    pub measured_at_unix: u64,
    #[serde(default)]
    pub storage: Option<StorageEvidence>,
    #[serde(default)]
    pub fixture_checksum: String,
}
fn one_slot() -> usize {
    1
}

impl LidarProbe {
    /// Bounds-checks a probe loaded from the user-editable calibration file. Only the fixture
    /// classes, worker counts, and cohort/slot shapes the benchmark produces are accepted, and
    /// every trial must be correctness-verified with finite positive times.
    pub fn valid(&self) -> bool {
        matches!(self.key.side, 256 | 1024 | 2048)
            && self.key.spacing_m.is_finite()
            && self.key.spacing_m > 0.0
            && self.fixture_checksum.len() == 64
            && self
                .fixture_checksum
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit())
            && self
                .key
                .adapter
                .as_ref()
                .is_none_or(|name| !name.is_empty() && name.len() <= 4096)
            && self
                .key
                .storage_identity
                .as_ref()
                .is_none_or(|name| !name.is_empty() && name.len() <= 4096)
            && self.key.workers > 0
            && self.key.workers <= self.key.machine.workers
            && matches!(self.key.cohort_jobs, 1 | 6)
            && (1..=self.key.cohort_jobs).contains(&self.key.pipeline_slots)
            && self.key.compiler_version == COMPILER_VERSION
            && self.key.fixture_version == FIXTURE_VERSION
            && !self.trials.is_empty()
            && self.trials.len() <= MAX_TRIALS
            && self.trials.iter().all(|trial| {
                trial.correctness_verified
                    && positive(trial.cpu_wall_seconds)
                    && trial.gpu_wall_seconds.is_none_or(positive)
                    && (trial.gpu_wall_seconds.is_none() || self.key.adapter.is_some())
                    && trial.stages.len() <= 32
                    && trial.gpu_stages.len() <= 32
                    && trial
                        .gpu_unavailable_reason
                        .as_ref()
                        .is_none_or(|message| message.len() <= 512)
                    && trial.stages.iter().chain(&trial.gpu_stages).all(|stage| {
                        stage.elapsed_seconds.is_finite() && stage.elapsed_seconds >= 0.0
                    })
            })
            && self.storage.as_ref().is_none_or(StorageEvidence::valid)
    }
    /// True when the probe is valid and was measured on exactly this machine/build identity.
    pub fn compatible_machine(&self, machine: &MachineIdentity) -> bool {
        self.valid() && &self.key.machine == machine
    }
}
fn positive(value: f64) -> bool {
    value.is_finite() && value > 0.0
}

/// Per-process nonzero id (start-time nanoseconds). Probes without a storage identity are only
/// trusted by the session that measured them, since the scratch volume is unknown.
pub fn session_id() -> u64 {
    static SESSION: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SESSION.get_or_init(|| {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |d| d.as_nanos() as u64)
            .max(1)
    })
}

/// The upcoming LiDAR work, matched against probes by `select_lidar_execution`.
/// `dense` is `None` when the workload is outside the measured classes.
pub struct LidarWorkDescriptor {
    pub machine: MachineIdentity,
    pub adapter: Option<String>,
    pub side: usize,
    pub spacing_m: f64,
    pub dense: Option<bool>,
    pub remaining_jobs: usize,
    pub pipeline_slots: usize,
    pub available_workers: usize,
    pub storage_identity: Option<String>,
    pub device_ready: bool,
    pub session: u64,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LidarDecisionReason {
    QualifiedGpu,
    MeasuredCpu,
    InsufficientEvidence,
    UnknownWork,
    DeviceUnavailable,
}
/// Chosen backend and worker count. `estimate` is `None` without a qualified CPU baseline;
/// `qualified_cpu_upper_seconds` is the slowest CPU trial, the bar a GPU batch must stay under.
pub struct LidarDecision {
    pub backend: SurfaceBackend,
    pub workers: usize,
    pub estimate: Option<Estimate>,
    pub reason: LidarDecisionReason,
    pub qualified_cpu_upper_seconds: Option<f64>,
}

/// Runtime observations suspend a batch; they never replace controlled trials.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LidarCompletionKind {
    Cpu,
    Gpu,
    GpuFallback,
    GpuFailure,
    Canceled,
}
pub struct LidarObservation {
    pub kind: LidarCompletionKind,
    pub wall_seconds: f64,
    pub qualified_cpu_upper_seconds: f64,
}
#[derive(Default)]
pub struct LidarBatchHealth {
    recent_gpu_seconds: std::collections::VecDeque<f64>,
    pub gpu_suspended: bool,
}
impl LidarBatchHealth {
    /// Suspends the GPU for the rest of the batch on any failure or fallback, or when the
    /// median of the last `REQUIRED_TRIALS` GPU completions exceeds the qualified CPU upper bound.
    pub fn observe_lidar_completion(&mut self, observation: LidarObservation) {
        match observation.kind {
            LidarCompletionKind::GpuFailure | LidarCompletionKind::GpuFallback => {
                self.gpu_suspended = true;
                self.recent_gpu_seconds.clear();
            }
            LidarCompletionKind::Gpu => {
                if !positive(observation.wall_seconds)
                    || !positive(observation.qualified_cpu_upper_seconds)
                {
                    self.gpu_suspended = true;
                } else {
                    self.recent_gpu_seconds.push_back(observation.wall_seconds);
                    if self.recent_gpu_seconds.len() > REQUIRED_TRIALS {
                        self.recent_gpu_seconds.pop_front();
                    }
                    if self.recent_gpu_seconds.len() == REQUIRED_TRIALS {
                        self.gpu_suspended |=
                            median(self.recent_gpu_seconds.iter().copied().collect())
                                > observation.qualified_cpu_upper_seconds;
                    }
                }
            }
            LidarCompletionKind::Canceled | LidarCompletionKind::Cpu => {}
        }
    }
}

/// Conservative paired full-path policy. No vendor or utilization heuristic.
pub fn select_lidar_execution(probes: &[LidarProbe], work: &LidarWorkDescriptor) -> LidarDecision {
    let allowance = work.available_workers.max(1);
    let mut decision = LidarDecision {
        backend: SurfaceBackend::Cpu,
        workers: allowance,
        estimate: None,
        reason: LidarDecisionReason::InsufficientEvidence,
        qualified_cpu_upper_seconds: None,
    };
    let Some(dense) = work.dense else {
        decision.reason = LidarDecisionReason::UnknownWork;
        return decision;
    };
    let cohort = if work.remaining_jobs >= 6 { 6 } else { 1 };
    let matching: Vec<_> = probes
        .iter()
        .filter(|probe| {
            let key = &probe.key;
            probe.compatible_machine(&work.machine)
                && key.workers <= allowance
                && key.side == work.side
                && key.spacing_m == work.spacing_m
                && key.dense == dense
                && key.cohort_jobs == cohort
                && key.pipeline_slots == work.pipeline_slots.max(1)
                && key.storage_identity == work.storage_identity
                && (key.storage_identity.is_some()
                    || key.session != 0 && key.session == work.session)
        })
        .collect();
    // CPU calibration describes five complete warm trials independently of
    // whether the current GPU compiler has been initialized. First-use samples
    // remain diagnostics and cannot select a CPU worker configuration or ETA.
    let matching_cpu: Vec<_> = matching
        .iter()
        .copied()
        .filter(|probe| probe.key.warm && probe.trials.len() >= REQUIRED_TRIALS)
        .collect();
    // A smaller runtime allowance cannot reuse a one-worker comparison from
    // a benchmark whose optimized CPU configuration is no longer admissible.
    if !matching_cpu
        .iter()
        .any(|probe| probe.key.workers == allowance)
    {
        return decision;
    }
    let best_cpu = matching_cpu
        .iter()
        .min_by(|a, b| median_cpu(a).total_cmp(&median_cpu(b)));
    let Some(cpu) = best_cpu else {
        return decision;
    };
    decision.workers = cpu.key.workers;
    decision.reason = LidarDecisionReason::MeasuredCpu;
    let multiplier = work.remaining_jobs.max(1) as f64 / cohort as f64;
    let cpu_min = cpu
        .trials
        .iter()
        .map(|t| t.cpu_wall_seconds)
        .fold(f64::INFINITY, f64::min);
    let cpu_max = cpu
        .trials
        .iter()
        .map(|t| t.cpu_wall_seconds)
        .fold(0.0, f64::max);
    // Even a partial warm observation can veto a claimed GPU gain. It does
    // not become a worker recommendation or calibrated ETA without five trials.
    let fastest_cpu = matching
        .iter()
        .filter(|sample| sample.key.warm)
        .flat_map(|sample| sample.trials.iter().map(|trial| trial.cpu_wall_seconds))
        .fold(f64::INFINITY, f64::min);
    decision.estimate = Some(Estimate {
        seconds: median_cpu(cpu) * multiplier,
        lower_seconds: cpu_min * multiplier,
        upper_seconds: cpu_max * multiplier,
        calibrated: true,
    });
    if work.adapter.is_none() {
        decision.reason = LidarDecisionReason::DeviceUnavailable;
        return decision;
    }
    // The strongest measured CPU configuration is the baseline, not a slower
    // worker count that would make an otherwise losing GPU look attractive.
    let gpu = matching
        .iter()
        .filter(|probe| {
            probe.key.adapter == work.adapter
                && probe.key.warm == work.device_ready
                && probe.trials.len() >= REQUIRED_TRIALS
                && probe.trials.iter().all(|t| t.gpu_wall_seconds.is_some())
                && cpu.trials.len() >= REQUIRED_TRIALS
                && fastest_cpu
                    / probe
                        .trials
                        .iter()
                        .filter_map(|t| t.gpu_wall_seconds)
                        .fold(0.0, f64::max)
                    >= GPU_MARGIN
        })
        .min_by(|a, b| median_gpu(a).total_cmp(&median_gpu(b)));
    if let Some(gpu) = gpu {
        let low = gpu
            .trials
            .iter()
            .filter_map(|t| t.gpu_wall_seconds)
            .fold(f64::INFINITY, f64::min);
        let high = gpu
            .trials
            .iter()
            .filter_map(|t| t.gpu_wall_seconds)
            .fold(0.0, f64::max);
        decision.backend = SurfaceBackend::Gpu;
        decision.workers = gpu.key.workers;
        decision.reason = LidarDecisionReason::QualifiedGpu;
        decision.qualified_cpu_upper_seconds = Some(cpu_max);
        decision.estimate = Some(Estimate {
            seconds: median_gpu(gpu) * multiplier,
            lower_seconds: low * multiplier,
            upper_seconds: high * multiplier,
            calibrated: true,
        });
    }
    decision
}
/// Upper median for even lengths. Panics on an empty vec; callers guarantee at least one value.
fn median(mut values: Vec<f64>) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}
fn median_cpu(probe: &LidarProbe) -> f64 {
    median(probe.trials.iter().map(|t| t.cpu_wall_seconds).collect())
}
fn median_gpu(probe: &LidarProbe) -> f64 {
    median(
        probe
            .trials
            .iter()
            .filter_map(|t| t.gpu_wall_seconds)
            .collect(),
    )
}

pub(super) fn is_desktop_warm_probe(probe: &LidarProbe) -> bool {
    let key = &probe.key;
    key.side == DESKTOP_FIXTURE_SIDE
        && key.spacing_m == fixture::SPACING_M
        && !key.dense
        && key.cohort_jobs == 1
        && key.workers == key.machine.workers.clamp(1, 64)
        && key.warm
        && probe.trials.len() >= REQUIRED_TRIALS
        && probe.valid()
}

pub(super) fn desktop_score(probes: &[LidarProbe], volume: Option<&str>) -> Option<f64> {
    probes
        .iter()
        .filter(|probe| {
            probe.key.storage_identity.as_deref() == volume
                && (volume.is_some() || probe.key.session == session_id())
                && is_desktop_warm_probe(probe)
        })
        .max_by_key(|probe| probe.measured_at_unix)
        .map(median_cpu)
}

/// Worker counts to benchmark, ascending and capped at the captured CPU allowance.
pub fn worker_counts(mode: BenchmarkMode, allowance: usize) -> Vec<usize> {
    let cap = allowance.max(1);
    let mut workers = if mode == BenchmarkMode::Quick {
        vec![1, cap]
    } else {
        vec![1, 4, 8, 16, cap]
    };
    for worker in &mut workers {
        *worker = (*worker).min(cap);
    }
    workers.sort_unstable();
    workers.dedup();
    workers
}

pub struct LidarBenchmarkRequest {
    pub mode: BenchmarkMode,
    pub budget: Duration,
    pub machine: MachineIdentity,
    pub gpu: Option<Arc<GpuEngine>>,
    pub cache_path: PathBuf,
    pub storage_identity: Option<String>,
    pub measure_cpu: bool,
    pub measure_gpu: bool,
    pub available_workers: usize,
}

struct LidarTarget {
    machine: MachineIdentity,
    gpu: Option<Arc<GpuEngine>>,
    cache_path: PathBuf,
    storage_identity: Option<String>,
}

enum LidarRun {
    Desktop {
        deadline: Instant,
    },
    Qualification {
        mode: BenchmarkMode,
        budget: Duration,
    },
}

pub(super) fn run_desktop_benchmark(
    cache_path: PathBuf,
    machine: MachineIdentity,
    gpu: Option<Arc<GpuEngine>>,
    deadline: Instant,
    cancel_flag: &AtomicBool,
    is_canceled: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(String, f32),
) -> Result<Vec<LidarProbe>, String> {
    let workers = machine.workers.min(64);
    let target = LidarTarget {
        storage_identity: None,
        cache_path,
        machine,
        gpu,
    };
    run(
        target,
        LidarRun::Desktop { deadline },
        workers,
        true,
        cancel_flag,
        is_canceled,
        progress,
    )
}

/// Called only from the performance worker. Cancellation discards all records.
/// Deadlines prevent starting new cohorts; an admitted cohort finishes safely.
/// Each probe pairs CPU and GPU runs of the same fixture per trial, alternating which goes
/// first so neither always benefits from a warmer cache. The developer measurement budget
/// excludes the separately recorded first-use probe.
pub fn run_lidar_benchmark(
    request: LidarBenchmarkRequest,
    cancel_flag: &AtomicBool,
    is_canceled: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(String, f32),
) -> Result<Vec<LidarProbe>, String> {
    if request.budget.is_zero() || request.budget > request.mode.budget() {
        return Err(
            "LiDAR measurement budget must be positive and within the selected mode budget.".into(),
        );
    }
    if !request.measure_cpu {
        return Err("LiDAR comparison requires the production CPU baseline.".into());
    }
    let gpu = request.gpu.filter(|_| request.measure_gpu);
    run(
        LidarTarget {
            machine: request.machine,
            gpu,
            cache_path: request.cache_path,
            storage_identity: request.storage_identity,
        },
        LidarRun::Qualification {
            mode: request.mode,
            budget: request.budget,
        },
        request.available_workers,
        request.measure_gpu,
        cancel_flag,
        is_canceled,
        progress,
    )
}

fn run(
    target: LidarTarget,
    run: LidarRun,
    workers: usize,
    measure_gpu: bool,
    cancel_flag: &AtomicBool,
    is_canceled: &(dyn Fn() -> bool + Sync),
    progress: &mut dyn FnMut(String, f32),
) -> Result<Vec<LidarProbe>, String> {
    let canceled = || cancel_flag.load(Ordering::Relaxed) || is_canceled();
    let cancel: &(dyn Fn() -> bool + Sync) = &canceled;
    if cancel() {
        return Err("LiDAR benchmark canceled.".into());
    }
    let available = std::thread::available_parallelism().map_or(1, usize::from);
    let allowance = workers.min(available).max(1);
    let (mut measured, classes, densities, cohorts, counts, target_trials) = match run {
        LidarRun::Desktop { deadline } => (
            MeasurementBudget::wall_clock(deadline),
            &[DESKTOP_FIXTURE_SIDE][..],
            &[false][..],
            &[1][..],
            vec![allowance],
            REQUIRED_TRIALS,
        ),
        LidarRun::Qualification { mode, budget } => {
            let mut counts = worker_counts(mode, allowance);
            // Measure the full-worker baseline first.
            counts.rotate_right(1);
            let (classes, trials) = match mode {
                BenchmarkMode::Quick => (&[1024, 256, 2048], REQUIRED_TRIALS),
                BenchmarkMode::Extended => (&[2048, 1024, 256], 7),
            };
            (
                MeasurementBudget::timed(budget),
                classes.as_slice(),
                &[false, true][..],
                &[1, 6][..],
                counts,
                trials,
            )
        }
    };
    if !measured.can_start() {
        return Ok(Vec::new());
    }
    let directory = storage::scratch(&target.cache_path)?;
    let storage_identity = match run {
        LidarRun::Desktop { .. } => storage_identity(directory.path()),
        LidarRun::Qualification { .. } => target.storage_identity,
    };
    let storage_evidence = match run {
        LidarRun::Desktop { .. } => None,
        LidarRun::Qualification { .. } => Some(storage::measure(directory.path(), cancel)?),
    };
    let mut probes = Vec::new();
    let gpu = target.gpu;
    let mut gpu_failure: Option<String> = None;
    if gpu.is_some() {
        crate::engine::lidar::surface::runtime::set_gpu(gpu.clone());
    }
    for &side in classes {
        for &dense in densities {
            if cancel() {
                return Err("LiDAR benchmark canceled.".into());
            }
            if !measured.can_start() {
                return Ok(probes);
            }
            progress(
                format!("Generating local {side}×{side} LiDAR fixture"),
                measured.fraction(),
            );
            let fixture = fixture::Fixture::new(directory.path(), side, dense, cancel)?;
            if !measured.can_start() {
                return Ok(probes);
            }
            let reference = fixture.reference(cancel_flag, cancel)?;
            // Measure the captured full CPU allowance before lower budgets;
            // deadline exhaustion must not make one worker the only baseline.
            for &workers in &counts {
                for &cohort_jobs in cohorts {
                    if !measured.can_start() {
                        return Ok(probes);
                    }
                    let mut probe = LidarProbe {
                        key: LidarProbeKey {
                            machine: target.machine.clone(),
                            compiler_version: COMPILER_VERSION,
                            fixture_version: FIXTURE_VERSION,
                            adapter: gpu.as_ref().map(|g| g.identity().to_string()),
                            workers,
                            side,
                            spacing_m: fixture::SPACING_M,
                            dense,
                            cohort_jobs,
                            pipeline_slots: fixture.pipeline_slots(cohort_jobs)?,
                            storage_identity: storage_identity.clone(),
                            warm: true,
                            session: if storage_identity.is_none() {
                                session_id()
                            } else {
                                0
                            },
                        },
                        trials: Vec::new(),
                        measured_at_unix: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map_or(0, |d| d.as_secs()),
                        storage: storage_evidence.clone(),
                        fixture_checksum: fixture.checksum.clone(),
                    };
                    // Separate the first admitted sample; it is not called a
                    // cold read and never qualifies a warm GPU recommendation.
                    let mut first_use = probe.clone();
                    first_use.key.warm = false;
                    for trial in 0..=target_trials {
                        if cancel() {
                            return Err("LiDAR benchmark canceled.".into());
                        }
                        if !measured.can_start() {
                            break;
                        }
                        progress(
                            format!(
                                "LiDAR {side}×{side}, {workers} workers, {cohort_jobs} builds, {}",
                                if trial == 0 {
                                    "first use".to_string()
                                } else {
                                    format!("trial {trial} of {target_trials}")
                                }
                            ),
                            measured.fraction(),
                        );
                        let interval = Instant::now();
                        let gpu_first = trial % 2 == 1;
                        let mut gpu_result = None;
                        if gpu_first && gpu.is_some() && gpu_failure.is_none() {
                            gpu_result = Some(fixture.run(
                                SurfaceBackend::Gpu,
                                workers,
                                cohort_jobs,
                                &reference,
                                cancel_flag,
                                cancel,
                            ));
                        }
                        let cpu = fixture.run(
                            SurfaceBackend::Cpu,
                            workers,
                            cohort_jobs,
                            &reference,
                            cancel_flag,
                            cancel,
                        )?;
                        if !gpu_first && gpu.is_some() && gpu_failure.is_none() {
                            gpu_result = Some(fixture.run(
                                SurfaceBackend::Gpu,
                                workers,
                                cohort_jobs,
                                &reference,
                                cancel_flag,
                                cancel,
                            ));
                        }
                        if cancel() {
                            return Err("LiDAR benchmark canceled.".into());
                        }
                        let unavailable = match &gpu_result {
                            None => gpu_failure.clone().or_else(|| {
                                Some(
                                    if measure_gpu {
                                        "No initialized GPU adapter"
                                    } else {
                                        "GPU measurement not requested"
                                    }
                                    .to_string(),
                                )
                            }),
                            Some(Err(error)) => {
                                crate::engine::lidar::surface::runtime::suspend_gpu();
                                let reason: String = error.chars().take(128).collect();
                                gpu_failure = Some(reason.clone());
                                Some(reason)
                            }
                            Some(Ok(_)) => None,
                        };
                        let gpu_sample = gpu_result.and_then(Result::ok);
                        let gpu_stages = gpu_sample
                            .as_ref()
                            .map_or_else(Vec::new, |g| g.stages.clone());
                        let sample = LidarTrial {
                            cpu_wall_seconds: cpu.wall_seconds,
                            gpu_wall_seconds: gpu_sample.map(|g| g.wall_seconds),
                            stages: cpu.stages,
                            gpu_stages,
                            gpu_unavailable_reason: unavailable,
                            correctness_verified: true,
                        };
                        if trial == 0 {
                            first_use.trials.push(sample);
                        } else {
                            measured.charge(interval.elapsed());
                            probe.trials.push(sample);
                        }
                    }
                    if first_use.valid() {
                        probes.push(first_use);
                    }
                    if probe.valid() {
                        probes.push(probe);
                    }
                    if probes.len() >= MAX_PROBES {
                        probes.truncate(MAX_PROBES);
                        return Ok(probes);
                    }
                }
            }
        }
    }
    Ok(probes)
}

/// Desktop admission includes setup and first use. Developer qualification budgets only
/// warm measurements. An admitted CPU/GPU pair can finish beyond either soft limit.
enum MeasurementBudget {
    WallClock { start: Instant, deadline: Instant },
    Timed { elapsed: Duration, limit: Duration },
}
impl MeasurementBudget {
    fn wall_clock(deadline: Instant) -> Self {
        Self::WallClock {
            start: Instant::now(),
            deadline,
        }
    }
    fn timed(limit: Duration) -> Self {
        Self::Timed {
            elapsed: Duration::ZERO,
            limit,
        }
    }
    fn can_start(&self) -> bool {
        match self {
            Self::WallClock { deadline, .. } => Instant::now() < *deadline,
            Self::Timed { elapsed, limit } => elapsed < limit,
        }
    }
    fn charge(&mut self, elapsed: Duration) {
        if let Self::Timed { elapsed: total, .. } = self {
            *total = total.saturating_add(elapsed);
        }
    }
    fn fraction(&self) -> f32 {
        let (elapsed, limit) = match self {
            Self::WallClock { start, deadline } => {
                (start.elapsed(), deadline.saturating_duration_since(*start))
            }
            Self::Timed { elapsed, limit } => (*elapsed, *limit),
        };
        (elapsed.as_secs_f64() / limit.as_secs_f64()).min(0.99) as f32
    }
}
