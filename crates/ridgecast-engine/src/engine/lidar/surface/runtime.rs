//! Bounded worker-side surface execution. CPU pools and native slots are distinct.
use super::{SurfaceBuild, SurfacePair, SurfaceResult, compiler, memory};
use crate::engine::{download_tracker, gpu::GpuEngine};
use std::cell::Cell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::Duration;
pub(crate) mod execution;
pub(crate) mod health;
use crate::performance::lidar::LidarCompletionKind;
use std::cell::RefCell;

/// Which engine finishes a surface. `Auto` lets calibration evidence choose per job.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum SurfaceBackend {
    #[default]
    Cpu,
    Gpu,
    Auto,
}
/// Per-thread build configuration, installed with `with_config`.
#[derive(Clone, Copy, Debug)]
pub struct CompileConfig {
    pub backend: SurfaceBackend,
    /// CPU worker threads for the shared rayon pool, bounded by the machine's parallelism.
    pub workers: usize,
}
impl Default for CompileConfig {
    fn default() -> Self {
        Self {
            backend: SurfaceBackend::Auto,
            workers: std::thread::available_parallelism().map_or(1, usize::from),
        }
    }
}
// Per-thread build context. `install` copies these onto the rayon pool thread that runs a
// stage, because thread-locals do not follow work into the pool.
thread_local! {
    static CONFIG: Cell<Option<CompileConfig>> = const { Cell::new(None) };
    static LAST_BACKEND: Cell<SurfaceBackend> = const { Cell::new(SurfaceBackend::Cpu) };
    static RESERVED: Cell<bool> = const { Cell::new(false) };
    static BATCH: Cell<(usize, usize)> = const { Cell::new((1, 1)) };
    static COMPILED: Cell<bool> = const { Cell::new(false) };
    static PIPELINE_LIMIT: Cell<Option<usize>> = const { Cell::new(None) };
    static HEALTH: RefCell<Option<Arc<health::BuildRuntimeHealth>>> = const { RefCell::new(None) };
    static QUALIFIED: RefCell<Option<(String, usize, usize, f64)>> = const { RefCell::new(None) };
    static FALLBACK: Cell<bool> = const { Cell::new(false) };
    static BENCHMARK_GPU: RefCell<Option<Arc<BenchmarkGpu>>> = const { RefCell::new(None) };
}
/// Rayon pools keyed by worker count; see `install` for the one-configuration-at-a-time rule.
type Pools = Mutex<HashMap<usize, Arc<rayon::ThreadPool>>>;
static POOLS: LazyLock<Pools> = LazyLock::new(|| Mutex::new(HashMap::new()));
static GPU: LazyLock<RwLock<Option<Arc<GpuEngine>>>> = LazyLock::new(|| RwLock::new(None));
struct CachedGpuCompiler {
    identity: String,
    compiler: compiler::gpu::GpuSurfaceCompiler,
    reservation: Option<BuildReservation>,
}
/// Explicit scratch-only compiler binding. Never replaces the application's
/// selected adapter or changes its readiness, health or calibration.
pub(crate) struct BenchmarkGpu {
    cached: Mutex<CachedGpuCompiler>,
}
impl BenchmarkGpu {
    pub(crate) fn release_idle_buffers(&self) {
        let mut cached = self.cached.lock().unwrap_or_else(|e| e.into_inner());
        cached.compiler.release_buffers();
        cached.reservation = None;
    }
    pub(crate) fn new(gpu: &GpuEngine) -> SurfaceResult<Arc<Self>> {
        Ok(Arc::new(Self {
            cached: Mutex::new(CachedGpuCompiler {
                identity: gpu.identity().to_owned(),
                compiler: compiler::gpu::GpuSurfaceCompiler::new(gpu.compute_device())
                    .map_err(|error| error.surface_error())?,
                reservation: None,
            }),
        }))
    }
}
pub(crate) fn with_benchmark_gpu<T>(gpu: Option<Arc<BenchmarkGpu>>, work: impl FnOnce() -> T) -> T {
    let old = BENCHMARK_GPU.with(|v| v.replace(gpu));
    struct Restore(Option<Arc<BenchmarkGpu>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BENCHMARK_GPU.with(|v| v.replace(self.0.take()));
        }
    }
    let _restore = Restore(old);
    work()
}
static GPU_COMPILER: LazyLock<Mutex<Option<CachedGpuCompiler>>> =
    LazyLock::new(|| Mutex::new(None));
/// True once a compiler for the registered device exists; read by UI/status code without locking.
static GPU_READY: AtomicBool = AtomicBool::new(false);
/// Shared across all builds: host bytes (the allowance) and a 256 MiB device-byte budget.
static BUILD_BUDGET: LazyLock<Arc<BuildBudget>> = LazyLock::new(|| {
    BuildBudget::with_host_limit(
        crate::engine::itm_dsm::decoded_cache_limit,
        256 * 1024 * 1024,
    )
});

struct CalibrationState {
    probes: Vec<crate::performance::lidar::LidarProbe>,
    machine: crate::performance::MachineIdentity,
    storage_identity: Option<String>,
    session: u64,
    cache_root: Option<std::path::PathBuf>,
}
static CALIBRATION: LazyLock<RwLock<Option<CalibrationState>>> =
    LazyLock::new(|| RwLock::new(None));
/// Set when GPU initialization fails or `suspend_gpu` is called; stops further warm-up.
static GPU_SUSPENDED: AtomicBool = AtomicBool::new(false);

/// Called by the service worker after bounded calibration loading/publication.
pub fn set_calibration(
    probes: Vec<crate::performance::lidar::LidarProbe>,
    machine: crate::performance::MachineIdentity,
    storage_identity: Option<String>,
    session: u64,
) {
    *CALIBRATION.write().unwrap_or_else(|e| e.into_inner()) = Some(CalibrationState {
        probes,
        machine,
        storage_identity,
        session,
        cache_root: super::super::cache::root(),
    });
    warm_qualified_gpu();
}

/// Builds the cached GPU compiler ahead of use, but only when some warm calibration probe says
/// the GPU would win for this adapter. Runs on the worker that registered the device or
/// calibration; a failed build suspends the GPU instead of retrying.
fn warm_qualified_gpu() {
    if GPU_SUSPENDED.load(Ordering::Relaxed) {
        return;
    }
    let gpu = GPU.read().unwrap_or_else(|e| e.into_inner()).clone();
    let Some(gpu) = gpu else {
        return;
    };
    let eligible = CALIBRATION
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|state| {
            state.probes.iter().any(|probe| {
                let key = &probe.key;
                key.warm
                    && crate::performance::lidar::select_lidar_execution(
                        &state.probes,
                        &crate::performance::lidar::LidarWorkDescriptor {
                            machine: state.machine.clone(),
                            adapter: Some(gpu.identity().to_owned()),
                            side: key.side,
                            spacing_m: key.spacing_m,
                            dense: Some(key.dense),
                            remaining_jobs: key.cohort_jobs,
                            pipeline_slots: key.pipeline_slots,
                            available_workers: key.workers,
                            storage_identity: state.storage_identity.clone(),
                            device_ready: true,
                            session: state.session,
                        },
                    )
                    .backend
                        == SurfaceBackend::Gpu
            })
        });
    if !eligible {
        return;
    }
    // Prepare only after evidence warrants this compiler. An arriving short
    // batch still uses CPU until worker-side initialization has completed.
    let mut cached = GPU_COMPILER.lock().unwrap_or_else(|e| e.into_inner());
    if cached.is_none() {
        match compiler::gpu::GpuSurfaceCompiler::new(gpu.compute_device()) {
            Ok(compiler) => {
                *cached = Some(CachedGpuCompiler {
                    identity: gpu.identity().to_owned(),
                    compiler,
                    reservation: None,
                });
                GPU_READY.store(true, Ordering::Release);
            }
            Err(_) => {
                GPU_SUSPENDED.store(true, Ordering::Relaxed);
            }
        }
    }
}

/// `Err(canceled)` if the caller canceled, the task is gone, or the download-cancel generation
/// the policy was issued under has been superseded.
fn active(cancel: &AtomicBool) -> SurfaceResult<()> {
    if cancel.load(Ordering::Relaxed)
        || !download_tracker::current_task_active()
        || download_tracker::current_download_policy()
            .generation
            .is_some_and(|generation| !download_tracker::is_cancel_generation_current(generation))
    {
        Err(super::SurfaceError::canceled())
    } else {
        Ok(())
    }
}

/// Reserve the complete remaining allowance, including native, encoder and
/// reopen peaks. A batch splits that allowance before any job starts.
pub(crate) fn with_build_reservation<T, E: From<super::SurfaceError>>(
    cancel: &AtomicBool,
    work: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if RESERVED.with(Cell::get) {
        return work();
    }
    let bytes = memory::available();
    let _reservation = BUILD_BUDGET.reserve_waiting(bytes, 0, &|| active(cancel))?;
    RESERVED.with(|v| v.set(true));
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            RESERVED.with(|v| v.set(false));
        }
    }
    let _restore = Restore;
    work()
}

/// This thread's config, or the default (`Auto`, all available cores) when none is installed.
pub fn current_config() -> CompileConfig {
    CONFIG.with(|config| config.get().unwrap_or_default())
}
/// Runs `work` with `config` installed on this thread (restored afterward). `workers` is
/// bounded by the machine's available parallelism, with at least one worker.
pub fn with_config<T>(mut config: CompileConfig, work: impl FnOnce() -> T) -> T {
    config.workers = config
        .workers
        .max(1)
        .min(std::thread::available_parallelism().map_or(1, usize::from));
    let old = CONFIG.with(|value| value.replace(Some(config)));
    struct Restore(Option<CompileConfig>);
    impl Drop for Restore {
        fn drop(&mut self) {
            CONFIG.with(|value| value.set(self.0));
        }
    }
    let _restore = Restore(old);
    work()
}
/// Worker-only registration; a new device invalidates compiled handles even
/// when its adapter/driver label is unchanged.
pub fn set_gpu(gpu: Option<Arc<GpuEngine>>) {
    let changed = {
        let mut current = GPU.write().unwrap_or_else(|e| e.into_inner());
        let changed = match (&*current, &gpu) {
            (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
            (None, None) => false,
            _ => true,
        };
        *current = gpu;
        changed
    };
    if changed {
        GPU_READY.store(false, Ordering::Release);
        *GPU_COMPILER.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }
    warm_qualified_gpu();
}
/// Backend that finished the most recent build on this thread (`Cpu` after a GPU fallback).
pub fn actual_backend() -> SurfaceBackend {
    LAST_BACKEND.with(Cell::get)
}
pub(crate) fn gpu_initialized() -> bool {
    GPU_READY.load(Ordering::Acquire)
}
/// Stops warming the GPU compiler; already-built compilers remain usable.
pub(crate) fn suspend_gpu() {
    GPU_SUSPENDED.store(true, Ordering::Relaxed);
}
pub(crate) fn reset_compiled() {
    COMPILED.with(|v| v.set(false));
    FALLBACK.with(|v| v.set(false));
    QUALIFIED.with(|v| v.borrow_mut().take());
    LAST_BACKEND.with(|v| v.set(SurfaceBackend::Cpu));
}
pub(crate) fn mark_compiled() {
    COMPILED.with(|v| v.set(true));
}
pub(crate) fn was_compiled() -> bool {
    COMPILED.with(Cell::get)
}
pub(crate) fn had_gpu_fallback() -> bool {
    FALLBACK.with(Cell::get)
}
pub(crate) fn with_health<T>(
    health: Arc<health::BuildRuntimeHealth>,
    work: impl FnOnce() -> T,
) -> T {
    let old = HEALTH.with(|v| v.replace(Some(health)));
    struct Restore(Option<Arc<health::BuildRuntimeHealth>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            HEALTH.with(|v| v.replace(self.0.take()));
        }
    }
    let _restore = Restore(old);
    work()
}
/// Reports one finished job to this thread's health tracker, classifying it as canceled, GPU
/// fallback, GPU failure, GPU, or CPU. Samples without a qualified-CPU bound are recorded as
/// plain CPU so they cannot bias the GPU-vs-CPU health comparison.
pub(crate) fn observe_job(started: std::time::Instant, succeeded: bool, canceled: bool) {
    let qualified = QUALIFIED.with(|v| v.borrow_mut().take());
    let kind = if canceled {
        LidarCompletionKind::Canceled
    } else if had_gpu_fallback() {
        LidarCompletionKind::GpuFallback
    } else if !succeeded {
        LidarCompletionKind::GpuFailure
    } else if actual_backend() == SurfaceBackend::Gpu {
        LidarCompletionKind::Gpu
    } else {
        LidarCompletionKind::Cpu
    };
    let (scope, cohort_jobs, pipeline_slots, upper) = qualified.unwrap_or_default();
    HEALTH.with(|health| {
        if let Some(health) = health.borrow().as_ref() {
            health.observe(health::RuntimeSample {
                scope,
                kind: if qualified_cpu_kind(kind, upper) {
                    kind
                } else {
                    LidarCompletionKind::Cpu
                },
                started,
                finished: std::time::Instant::now(),
                cohort_jobs,
                pipeline_slots,
                qualified_cpu_upper_seconds: upper,
            });
        }
    });
}
fn qualified_cpu_kind(kind: LidarCompletionKind, upper: f64) -> bool {
    kind == LidarCompletionKind::Canceled || kind == LidarCompletionKind::GpuFallback || upper > 0.0
}
pub fn pipeline_limit() -> usize {
    PIPELINE_LIMIT.with(|v| v.get().unwrap_or_else(|| current_config().workers))
}
/// Worker-side benchmark control. Production admits up to one job per CPU worker.
pub fn with_pipeline_limit<T>(slots: usize, work: impl FnOnce() -> T) -> T {
    let old = PIPELINE_LIMIT.with(|v| v.replace(Some(slots.max(1))));
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            PIPELINE_LIMIT.with(|v| v.set(self.0));
        }
    }
    let _restore = Restore(old);
    work()
}
/// Largest contiguous prefix whose peaks fit the equal per-job allowances used by
/// `compile_cohort`. An unavailable plan ends the wave. A single oversized plan is
/// returned alone so normal admission can report its memory shortfall.
pub(crate) fn admitted_wave_len(
    peaks: impl IntoIterator<Item = Option<u64>>,
    slots: usize,
    available: u64,
) -> usize {
    let mut count = 0;
    let mut largest = 0;
    for peak in peaks.into_iter().take(slots.max(1)) {
        let Some(peak) = peak else { break };
        largest = largest.max(peak);
        if largest > available / (count + 1) as u64 {
            break;
        }
        count += 1;
    }
    count.max(1)
}

/// Whether the caller is a worker in the shared LiDAR CPU pool. Matching an unrelated
/// pool's width is insufficient for enabling nested parallel codecs.
pub(crate) fn in_cpu_pool() -> bool {
    POOLS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .values()
        .any(|pool| pool.current_thread_index().is_some())
}
/// Declares how many jobs remain in the current cohort and how many pipeline slots they
/// share; backend selection reads this. Defaults to `(1, 1)`.
pub(crate) fn with_batch<T>(remaining: usize, slots: usize, work: impl FnOnce() -> T) -> T {
    let old = BATCH.with(|v| v.replace((remaining, slots)));
    struct Restore((usize, usize));
    impl Drop for Restore {
        fn drop(&mut self) {
            BATCH.with(|v| v.set(self.0));
        }
    }
    let _restore = Restore(old);
    work()
}

/// Installs captured policies in the pool caller. Child native workers must
/// install their own remaining byte allowance and download policy explicitly.
pub(crate) fn cpu_stage<T: Send>(
    cancel: &AtomicBool,
    work: impl FnOnce() -> SurfaceResult<T> + Send,
) -> SurfaceResult<T> {
    install(cancel, work)
}
/// Runs `work` on the rayon pool sized for the current config, re-installing this thread's
/// context (allowance, download policy, cancellation, batch, health, trace) on the pool thread.
/// Only one worker-count configuration may have live users at a time: a caller wanting a
/// different count polls (checking cancel) until the others finish, so benchmark sweeps do not
/// multiply thread allowances.
pub(super) fn install<T: Send>(
    cancel: &AtomicBool,
    work: impl FnOnce() -> SurfaceResult<T> + Send,
) -> SurfaceResult<T> {
    let config = current_config();
    let pool = loop {
        let mut pools = POOLS.lock().unwrap_or_else(|e| e.into_inner());
        // Worker sweeps must not retain the sum of every tested thread count.
        pools.retain(|workers, pool| *workers == config.workers || Arc::strong_count(pool) > 1);
        // Different measured configurations must not create the sum of their
        // worker allowances. Jobs with the same configuration share one pool.
        if pools
            .iter()
            .any(|(workers, pool)| *workers != config.workers && Arc::strong_count(pool) > 1)
        {
            drop(pools);
            active(cancel)?;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        break if let Some(pool) = pools.get(&config.workers) {
            pool.clone()
        } else {
            let pool = Arc::new(
                rayon::ThreadPoolBuilder::new()
                    .num_threads(config.workers)
                    .thread_name(|index| format!("lidar-{index}"))
                    .build()
                    .map_err(|error| {
                        memory::too_large(format!("could not start LiDAR workers: {error}"))
                    })?,
            );
            pools.insert(config.workers, pool.clone());
            pool
        };
    };
    let policy = download_tracker::current_download_policy();
    let task = download_tracker::current_task_cancellation();
    let context = download_tracker::current_request_context();
    let allowance = memory::available();
    let trace = compiler::capture_trace();
    let reserved = RESERVED.with(Cell::get);
    let batch = BATCH.with(Cell::get);
    let health = HEALTH.with(|v| v.borrow().clone());
    #[cfg(test)]
    let test_context = (
        super::TEST_WORKING_LIMIT.with(Cell::get),
        super::TEST_CHUNK_POINTS.with(Cell::get),
        super::native::AFTER_VALIDATION.with(|hook| hook.borrow_mut().take()),
    );
    #[cfg(test)]
    let test_water = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    #[cfg(test)]
    let worker_water = test_water.clone();
    let run = || {
        with_batch(batch.0, batch.1, || {
            with_config(config, || {
                memory::with_available(allowance, || {
                    download_tracker::with_download_policy(policy, || {
                        let old_health = HEALTH.with(|v| v.replace(health));
                        struct RestoreHealth(Option<Arc<health::BuildRuntimeHealth>>);
                        impl Drop for RestoreHealth {
                            fn drop(&mut self) {
                                HEALTH.with(|v| v.replace(self.0.take()));
                            }
                        }
                        let _health = RestoreHealth(old_health);
                        #[cfg(test)]
                        let _test_context = {
                            struct Restore(Option<u64>, usize);
                            impl Drop for Restore {
                                fn drop(&mut self) {
                                    super::TEST_WORKING_LIMIT.with(|v| v.set(self.0));
                                    super::TEST_CHUNK_POINTS.with(|v| v.set(self.1));
                                    super::native::AFTER_VALIDATION.with(|hook| {
                                        hook.borrow_mut().take();
                                    });
                                }
                            }
                            let old_limit =
                                super::TEST_WORKING_LIMIT.with(|v| v.replace(test_context.0));
                            let old_chunk =
                                super::TEST_CHUNK_POINTS.with(|v| v.replace(test_context.1));
                            super::native::AFTER_VALIDATION
                                .with(|hook| *hook.borrow_mut() = test_context.2);
                            super::DECODED_POINT_HIGH_WATER.with(|v| v.set(0));
                            Restore(old_limit, old_chunk)
                        };
                        let old = RESERVED.with(|v| v.replace(reserved));
                        struct Restore(bool);
                        impl Drop for Restore {
                            fn drop(&mut self) {
                                RESERVED.with(|v| v.set(self.0));
                            }
                        }
                        let _restore = Restore(old);
                        let execute = || {
                            if let Some(trace) = trace {
                                trace.run(work)
                            } else {
                                work()
                            }
                        };
                        let _context = context.map(download_tracker::set_download_context);
                        let result = if let Some(task) = task {
                            download_tracker::with_task_cancellation(task, execute)
                        } else {
                            execute()
                        };
                        #[cfg(test)]
                        worker_water.store(
                            super::DECODED_POINT_HIGH_WATER.with(Cell::get),
                            Ordering::Relaxed,
                        );
                        result
                    })
                })
            })
        })
    };
    let result = pool.install(run);
    #[cfg(test)]
    super::DECODED_POINT_HIGH_WATER
        .with(|v| v.set(v.get().max(test_water.load(Ordering::Relaxed))));
    result
}

/// Finishes `pair` on the GPU using the benchmark binding if present, else the shared compiler
/// (created lazily, rebuilt when the device identity changes). Waits for the compiler lock by
/// polling so cancellation stays responsive.
fn finish_gpu(pair: &mut SurfacePair, cancel: &AtomicBool) -> SurfaceResult<()> {
    // Finishing occurs on the build caller, after native CPU installation.
    // Mixed benchmarks run one job per lane, without the production cohort's
    // child threads, so this binding cannot be lost during a nested spawn.
    if let Some(gpu) = BENCHMARK_GPU.with(|v| v.borrow().clone()) {
        let mut cached = loop {
            active(cancel)?;
            match gpu.cached.try_lock() {
                Ok(cached) => break cached,
                Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(10))
                }
            }
        };
        return finish_cached_gpu(&mut cached, pair, cancel);
    }
    let gpu = GPU
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .clone()
        .ok_or_else(|| compiler::gpu::SurfaceGpuFailure::Unavailable.surface_error())?;
    // Acquire outside Rayon. Waiting inside a pool worker can steal a
    // second build and deadlock the first build's parallel donor replay.
    let mut compiler = loop {
        active(cancel)?;
        match GPU_COMPILER.try_lock() {
            Ok(compiler) => break compiler,
            Err(std::sync::TryLockError::Poisoned(error)) => break error.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10))
            }
        }
    };
    if compiler
        .as_ref()
        .is_none_or(|cached| cached.identity != gpu.identity())
    {
        GPU_READY.store(false, Ordering::Release);
        *compiler = None;
        *compiler = Some(CachedGpuCompiler {
            identity: gpu.identity().to_owned(),
            compiler: compiler::gpu::GpuSurfaceCompiler::new(gpu.compute_device())
                .map_err(|error| error.surface_error())?,
            reservation: None,
        });
        GPU_READY.store(true, Ordering::Release);
    }
    let Some(cached) = compiler.as_mut() else {
        return Err(compiler::gpu::SurfaceGpuFailure::Unavailable.surface_error());
    };
    finish_cached_gpu(cached, pair, cancel)
}

/// Runs one GPU finish, keeping the device-byte reservation in step with the buffers the
/// compiler retains. Any error drops the buffers and the reservation so the next job starts
/// clean.
fn finish_cached_gpu(
    cached: &mut CachedGpuCompiler,
    pair: &mut SurfacePair,
    cancel: &AtomicBool,
) -> SurfaceResult<()> {
    let (_, device_bytes) =
        compiler::gpu::GpuSurfaceCompiler::required_bytes(pair).map_err(|e| e.surface_error())?;
    if cached.compiler.retained_device_bytes() != device_bytes {
        cached.compiler.release_buffers();
        cached.reservation = None;
    }
    if cached.reservation.is_none() {
        cached.reservation = Some(BUILD_BUDGET.try_reserve(0, device_bytes)?);
    }
    let result = install(cancel, || {
        cached.compiler.finish(pair, cancel).map_err(|error| {
            if error.is_canceled() {
                super::SurfaceError::canceled()
            } else {
                error.surface_error()
            }
        })
    });
    if result.is_err() {
        cached.compiler.release_buffers();
        cached.reservation = None;
    }
    result
}

/// Finishes one pair on the explicitly requested backend. `Gpu` errors propagate (no CPU
/// retry here; `finish_build` owns fallback); anything else runs the CPU path on the pool.
pub(super) fn finish_pair(
    mut pair: SurfacePair,
    cancel: &AtomicBool,
) -> SurfaceResult<SurfacePair> {
    let requested = current_config().backend;
    LAST_BACKEND.with(|value| value.set(SurfaceBackend::Cpu));
    if requested == SurfaceBackend::Gpu {
        finish_gpu(&mut pair, cancel)?;
        LAST_BACKEND.with(|value| value.set(SurfaceBackend::Gpu));
        return Ok(pair);
    }
    active(cancel)?;
    let pair = install(cancel, || pair.finish_cpu_cancellable(cancel))?;
    active(cancel)?;
    Ok(pair)
}

/// Finishes every pair in `build`. Under `Auto`, calibration evidence picks CPU or GPU for the
/// whole build; a GPU runtime failure suspends the GPU, is recorded, and retries that pair (and
/// the rest) on the CPU. Cancellation is never retried.
pub(super) fn finish_build(
    mut build: SurfaceBuild,
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    let mut config = current_config();
    let auto = config.backend == SurfaceBackend::Auto;
    if auto {
        config.backend = SurfaceBackend::Cpu;
        if !GPU_SUSPENDED.load(Ordering::Relaxed)
            && !HEALTH.with(|v| v.borrow().as_ref().is_some_and(|health| health.suspended()))
        {
            let calibration = CALIBRATION.read().unwrap_or_else(|e| e.into_inner());
            let gpu = GPU.read().unwrap_or_else(|e| e.into_inner());
            if let (Some(calibration), Some(pair)) = (calibration.as_ref(), build.pairs.first()) {
                let square = build.pairs.len() == 1 && pair.dsm.width == pair.dsm.height;
                let density =
                    build.report.accepted_points as f64 / pair.dsm.data.len().max(1) as f64;
                // Fixtures certify sparse <= 1/64 and dense >= 2 returns/cell.
                // Mixed and intervening densities keep the CPU baseline.
                let dense = if !build.report.failed_nodes.is_empty()
                    || build.report.decoded_nodes != build.report.selected_nodes
                {
                    None
                } else if build.report.accepted_points > 0 && density <= 1.0 / 64.0 {
                    Some(false)
                } else if density >= 2.0 {
                    Some(true)
                } else {
                    None
                };
                let cache_root = super::super::cache::root();
                let storage_identity = cache_root
                    .as_deref()
                    .and_then(crate::performance::lidar::storage_identity);
                let work = crate::performance::lidar::LidarWorkDescriptor {
                    machine: calibration.machine.clone(),
                    adapter: gpu.as_ref().map(|g| g.identity().to_owned()),
                    side: if square { pair.dsm.width } else { 0 },
                    spacing_m: pair.dsm.resolution_m,
                    dense,
                    remaining_jobs: BATCH.with(|v| v.get().0),
                    pipeline_slots: BATCH.with(|v| v.get().1),
                    available_workers: execution::original_allowance(),
                    storage_identity,
                    device_ready: gpu_initialized(),
                    session: if cache_root == calibration.cache_root {
                        calibration.session
                    } else {
                        0
                    },
                };
                let decision =
                    crate::performance::lidar::select_lidar_execution(&calibration.probes, &work);
                // Decode has already used this captured allowance. A probe
                // for another whole-path pool size cannot certify this run.
                if decision.workers == config.workers {
                    config.backend = decision.backend;
                    if let Some(upper) = decision.qualified_cpu_upper_seconds {
                        QUALIFIED.with(|v| {
                            *v.borrow_mut() = Some((
                                format!(
                                    "{}:{}:{:?}:{:?}:{:?}:{}:{}",
                                    work.side,
                                    work.spacing_m,
                                    work.dense,
                                    work.adapter,
                                    work.storage_identity,
                                    config.workers,
                                    calibration.session
                                ),
                                // Cohort bucket: calibration probes exist for 1 or 6+ jobs.
                                if work.remaining_jobs >= 6 { 6 } else { 1 },
                                work.pipeline_slots,
                                upper,
                            ))
                        });
                    }
                }
            }
        }
    }
    let mut pairs = Vec::with_capacity(build.pairs.len());
    for mut pair in build.pairs {
        active(cancel)?;
        if auto && config.backend == SurfaceBackend::Gpu {
            // GPU writes are transactional; input is retained for an admitted
            // retry. Cancellation never retries. Runtime failures are visible.
            let attempt = with_config(config, || finish_gpu(&mut pair, cancel));
            match attempt {
                Ok(()) => {
                    LAST_BACKEND.with(|v| v.set(SurfaceBackend::Gpu));
                    pairs.push(pair);
                    continue;
                }
                Err(error) if error.code == super::SurfaceErrorCode::Canceled => return Err(error),
                Err(error) => {
                    GPU_SUSPENDED.store(true, Ordering::Relaxed);
                    FALLBACK.with(|v| v.set(true));
                    crate::engine::itm_dsm::set_last_event(format!(
                        "GPU surface fallback: {error}; retrying on CPU"
                    ));
                    config.backend = SurfaceBackend::Cpu;
                }
            }
        }
        pairs.push(with_config(config, || finish_pair(pair, cancel))?);
    }
    build.pairs = pairs;
    Ok(build)
}

/// Complete jobs share one CPU pool and split the captured byte allowance.
/// The caller admits each peak before dispatch; outputs remain in source order.
pub fn compile_cohort<J: Sync, T: Send, E: Send + From<super::SurfaceError>>(
    jobs: &[J],
    cancel: &AtomicBool,
    compile: &(impl Fn(&J) -> Result<T, E> + Sync),
) -> Result<Vec<T>, E> {
    compile_cohort_reporting(jobs, cancel, compile, &mut || {})
}

/// `compile_cohort` that also calls `on_wait` roughly every 250 ms (and on each completion)
/// while jobs run, so the caller can poll progress or cancellation. The caller must consume
/// this admitted wave before starting another one.
pub(crate) fn compile_cohort_reporting<J: Sync, T: Send, E: Send + From<super::SurfaceError>>(
    jobs: &[J],
    cancel: &AtomicBool,
    compile: &(impl Fn(&J) -> Result<T, E> + Sync),
    on_wait: &mut dyn FnMut(),
) -> Result<Vec<T>, E> {
    if jobs.len() > pipeline_limit() {
        return Err(memory::too_large("LiDAR wave exceeds the captured pipeline allowance").into());
    }
    let mut output = Vec::with_capacity(jobs.len());
    for wave in jobs.chunks(pipeline_limit()) {
        active(cancel)?;
        let config = current_config();
        let allowance = memory::available() / wave.len() as u64;
        let batch = BATCH.with(Cell::get);
        let health = HEALTH.with(|v| v.borrow().clone());
        let policy = download_tracker::current_download_policy();
        let task = download_tracker::current_task_cancellation();
        let context = download_tracker::current_request_context();
        let trace = compiler::capture_trace();
        let results = std::thread::scope(|scope| {
            let (sender, receiver) = std::sync::mpsc::sync_channel(1);
            let workers: Vec<_> = wave
                .iter()
                .map(|job| {
                    let task = task.clone();
                    let context = context.clone();
                    let trace = trace.clone();
                    let health = health.clone();
                    let sender = sender.clone();
                    scope.spawn(move || {
                        let result = with_batch(batch.0, batch.1, || {
                            with_config(config, || {
                                memory::with_available(allowance, || {
                                    download_tracker::with_download_policy(policy, || {
                                        if let Some(health) = health {
                                            HEALTH.with(|v| *v.borrow_mut() = Some(health));
                                        }
                                        let _context =
                                            context.map(download_tracker::set_download_context);
                                        let work = || {
                                            if let Some(trace) = trace {
                                                trace.run(|| compile(job))
                                            } else {
                                                compile(job)
                                            }
                                        };
                                        if let Some(task) = task {
                                            download_tracker::with_task_cancellation(task, work)
                                        } else {
                                            work()
                                        }
                                    })
                                })
                            })
                        });
                        let _ = sender.send(());
                        result
                    })
                })
                .collect();
            drop(sender);
            let mut completed = 0;
            while completed < workers.len() {
                match receiver.recv_timeout(Duration::from_millis(250)) {
                    Ok(()) => completed += 1,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
                on_wait();
            }
            workers
                .into_iter()
                .map(|w| {
                    w.join().unwrap_or_else(|_| {
                        Err(memory::too_large("LiDAR batch worker terminated").into())
                    })
                })
                .collect::<Vec<_>>()
        });
        for result in results {
            output.push(result?);
        }
    }
    Ok(output)
}
/// Process-wide cap on simultaneous LiDAR builds: host bytes and GPU device bytes tracked
/// separately. Reservations are released by dropping the `BuildReservation`.
pub struct BuildBudget {
    host_limit: Box<dyn Fn() -> u64 + Send + Sync>,
    device_limit: u64,
    held: Mutex<(u64, u64)>,
}
pub struct BuildReservation {
    budget: Arc<BuildBudget>,
    host: u64,
    device: u64,
}
impl BuildBudget {
    pub fn new(host_limit: u64, device_limit: u64) -> Arc<Self> {
        Self::with_host_limit(move || host_limit, device_limit)
    }
    fn with_host_limit(
        host_limit: impl Fn() -> u64 + Send + Sync + 'static,
        device_limit: u64,
    ) -> Arc<Self> {
        Arc::new(Self {
            host_limit: Box::new(host_limit),
            device_limit,
            held: Mutex::new((0, 0)),
        })
    }
    /// Blocks (polling every 10 ms, running `check` each time) until the reservation fits.
    /// Fails immediately if it could never fit within the limits.
    fn reserve_waiting(
        self: &Arc<Self>,
        host: u64,
        device: u64,
        check: &dyn Fn() -> SurfaceResult<()>,
    ) -> SurfaceResult<BuildReservation> {
        loop {
            check()?;
            if host > (self.host_limit)() || device > self.device_limit {
                return Err(memory::too_large(
                    "LiDAR working set exceeds the complete memory budget",
                ));
            }
            if let Ok(reservation) = self.try_reserve(host, device) {
                return Ok(reservation);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    /// Reserves `host` and `device` bytes atomically, or errors without waiting if either limit
    /// would be exceeded.
    pub fn try_reserve(
        self: &Arc<Self>,
        host: u64,
        device: u64,
    ) -> SurfaceResult<BuildReservation> {
        let mut held = self.held.lock().unwrap_or_else(|e| e.into_inner());
        let next_host = held
            .0
            .checked_add(host)
            .filter(|&n| n <= (self.host_limit)());
        let next_device = held
            .1
            .checked_add(device)
            .filter(|&n| n <= self.device_limit);
        let (Some(next_host), Some(next_device)) = (next_host, next_device) else {
            return Err(memory::too_large(
                "simultaneous LiDAR working sets exceed admitted memory",
            ));
        };
        *held = (next_host, next_device);
        Ok(BuildReservation {
            budget: self.clone(),
            host,
            device,
        })
    }
    /// Currently reserved `(host, device)` bytes.
    pub fn held(&self) -> (u64, u64) {
        *self.held.lock().unwrap_or_else(|e| e.into_inner())
    }
}
impl Drop for BuildReservation {
    fn drop(&mut self) {
        let mut held = self.budget.held.lock().unwrap_or_else(|e| e.into_inner());
        held.0 = held.0.saturating_sub(self.host);
        held.1 = held.1.saturating_sub(self.device);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wave_admission_respects_cpu_slots_memory_peaks_and_plan_boundaries() {
        assert_eq!(admitted_wave_len([Some(20); 6], 6, 120), 6);
        assert_eq!(admitted_wave_len([Some(20); 6], 3, 120), 3);
        assert_eq!(admitted_wave_len([Some(20); 6], 6, 99), 4);
        assert_eq!(admitted_wave_len([Some(20), Some(20), Some(50)], 6, 100), 2);
        assert_eq!(admitted_wave_len([Some(20), None, Some(20)], 6, 120), 1);
        assert_eq!(admitted_wave_len([Some(200)], 6, 120), 1);
        assert_eq!(admitted_wave_len([Some(20); 6], 6, 0), 1);
    }
    #[test]
    fn native_codec_gate_only_recognizes_the_shared_cpu_pool() {
        assert!(!in_cpu_pool());
        let unrelated = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        unrelated.install(|| assert!(!in_cpu_pool()));
        install(&AtomicBool::new(false), || {
            assert!(in_cpu_pool());
            rayon::join(|| assert!(in_cpu_pool()), || assert!(in_cpu_pool()));
            Ok(())
        })
        .unwrap();
        assert!(!in_cpu_pool());
    }
    #[test]
    fn configured_budget_follows_growth_and_rejects_shrunk_waiters() {
        let limit = Arc::new(std::sync::atomic::AtomicU64::new(512 * 1024 * 1024));
        let configured = limit.clone();
        let budget = BuildBudget::with_host_limit(move || configured.load(Ordering::Relaxed), 0);
        assert!(budget.try_reserve(3 * 1024 * 1024 * 1024, 0).is_err());
        limit.store(4 * 1024 * 1024 * 1024, Ordering::Relaxed);
        let held = budget.try_reserve(3 * 1024 * 1024 * 1024, 0).unwrap();
        assert!(budget.try_reserve(2 * 1024 * 1024 * 1024, 0).is_err());
        let checks = Cell::new(0);
        let result = budget.reserve_waiting(2 * 1024 * 1024 * 1024, 0, &|| {
            checks.set(checks.get() + 1);
            limit.store(1024 * 1024 * 1024, Ordering::Relaxed);
            Ok(())
        });
        assert_eq!(
            checks.get(),
            1,
            "shrinking the limit cannot leave a waiter stuck"
        );
        assert!(result.is_err());
        assert_eq!(budget.held(), (3 * 1024 * 1024 * 1024, 0));
        drop(held);
        assert_eq!(budget.held(), (0, 0));
        assert!(budget.try_reserve(1024 * 1024 * 1024, 0).is_ok());
    }
    #[test]
    fn cpu_scaling_independent_jobs_overlap_above_two_slots() {
        let barrier = std::sync::Barrier::new(4);
        memory::with_available(4096, || {
            with_pipeline_limit(4, || {
                let output = compile_cohort(&[1, 2, 3, 4], &AtomicBool::new(false), &|job| {
                    assert_eq!(memory::available(), 1024);
                    with_build_reservation(&AtomicBool::new(false), || {
                        barrier.wait();
                        Ok::<_, super::super::SurfaceError>(*job)
                    })
                })
                .unwrap();
                assert_eq!(output, [1, 2, 3, 4]);
            });
        });
    }
    #[test]
    fn reservations_bound_combined_allocations_and_release() {
        let budget = BuildBudget::new(100, 30);
        let first = budget.try_reserve(60, 10).unwrap();
        assert!(budget.try_reserve(41, 1).is_err());
        assert!(budget.try_reserve(1, 21).is_err());
        let second = budget.try_reserve(40, 20).unwrap();
        assert_eq!(budget.held(), (100, 30));
        drop(first);
        drop(second);
        assert_eq!(budget.held(), (0, 0));
        assert!(budget.try_reserve(u64::MAX, 0).is_err());
    }
    #[test]
    fn initialized_gpu_remains_ready_while_compiler_is_busy() {
        let _busy = GPU_COMPILER.lock().unwrap_or_else(|e| e.into_inner());
        let previous = GPU_READY.swap(true, Ordering::AcqRel);
        struct Restore(bool);
        impl Drop for Restore {
            fn drop(&mut self) {
                GPU_READY.store(self.0, Ordering::Release);
            }
        }
        let _restore = Restore(previous);
        assert!(
            gpu_initialized(),
            "a busy warm compiler must not become a first-use device"
        );
    }
    #[test]
    fn cancel_blocked_producer_releases_every_reservation() {
        let budget = BuildBudget::new(100, 20);
        let owner = budget.try_reserve(100, 20).unwrap();
        let blocked = std::sync::Barrier::new(2);
        let canceled = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                let checks = std::cell::Cell::new(0);
                budget.reserve_waiting(1, 1, &|| {
                    checks.set(checks.get() + 1);
                    if checks.get() == 2 {
                        blocked.wait();
                    }
                    active(&canceled)
                })
            });
            blocked.wait();
            canceled.store(true, Ordering::Release);
            assert_eq!(
                worker.join().unwrap().err().unwrap().code,
                super::super::SurfaceErrorCode::Canceled
            );
        });
        assert_eq!(
            budget.held(),
            (100, 20),
            "canceling the waiter cannot release its owner's reservation"
        );
        drop(owner);
        assert_eq!(budget.held(), (0, 0));
        assert!(budget.try_reserve(100, 20).is_ok());
    }
    #[test]
    fn cpu_worker_count_is_clipped_and_accounted() {
        with_config(
            CompileConfig {
                backend: SurfaceBackend::Cpu,
                workers: usize::MAX,
            },
            || {
                let workers = current_config().workers;
                assert!(workers == std::thread::available_parallelism().map_or(1, usize::from));
                install(&AtomicBool::new(false), || {
                    assert_eq!(rayon::current_num_threads(), workers);
                    Ok(())
                })
                .unwrap();
            },
        );
    }
    #[test]
    fn independent_jobs_overlap_with_one_future_output() {
        let barrier = std::sync::Barrier::new(2);
        memory::with_available(1024, || {
            let result = compile_cohort(&[1, 2], &AtomicBool::new(false), &|job| {
                assert_eq!(memory::available(), 512);
                with_build_reservation(&AtomicBool::new(false), || {
                    barrier.wait();
                    Ok::<_, super::super::SurfaceError>(*job)
                })
            })
            .unwrap();
            assert_eq!(result, [1, 2]);
        });
        assert!(with_pipeline_limit(2, || compile_cohort(
            &[1, 2, 3],
            &AtomicBool::new(false),
            &|job| Ok::<_, super::super::SurfaceError>(*job)
        )
        .is_err()));
    }
    #[test]
    fn mixed_worker_configurations_wait_until_the_active_pool_releases() {
        if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
            return;
        }
        let held = std::sync::Barrier::new(2);
        let attempting = std::sync::Barrier::new(2);
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (second_tx, second_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let held = &held;
            let first = scope.spawn(move || {
                with_config(
                    CompileConfig {
                        backend: SurfaceBackend::Cpu,
                        workers: 1,
                    },
                    || {
                        install(&AtomicBool::new(false), || {
                            first_tx.send(()).unwrap();
                            held.wait();
                            Ok(())
                        })
                    },
                )
            });
            first_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let attempting = &attempting;
            let second = scope.spawn(move || {
                with_config(
                    CompileConfig {
                        backend: SurfaceBackend::Cpu,
                        workers: 2,
                    },
                    || {
                        attempting.wait();
                        install(&AtomicBool::new(false), || {
                            second_tx.send(()).unwrap();
                            Ok(())
                        })
                    },
                )
            });
            attempting.wait();
            let admitted_before_release =
                second_rx.recv_timeout(Duration::from_millis(100)).is_ok();
            held.wait();
            first.join().unwrap().unwrap();
            second.join().unwrap().unwrap();
            assert!(
                !admitted_before_release,
                "different pool sizes must not sum their CPU allowances"
            );
            assert!(
                second_rx.try_recv().is_ok(),
                "waiting configuration proceeds after release"
            );
        });
    }
    #[test]
    fn canceled_mixed_pool_waiter_never_starts_its_work() {
        if std::thread::available_parallelism().map_or(1, usize::from) < 2 {
            return;
        }
        let held = std::sync::Barrier::new(2);
        let attempting = std::sync::Barrier::new(2);
        let canceled = AtomicBool::new(false);
        let ran = AtomicBool::new(false);
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (result_tx, result_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let held = &held;
            let first = scope.spawn(move || {
                with_config(
                    CompileConfig {
                        backend: SurfaceBackend::Cpu,
                        workers: 1,
                    },
                    || {
                        install(&AtomicBool::new(false), || {
                            first_tx.send(()).unwrap();
                            held.wait();
                            Ok(())
                        })
                    },
                )
            });
            first_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let attempting = &attempting;
            let canceled = &canceled;
            let ran = &ran;
            let second = scope.spawn(move || {
                let result = with_config(
                    CompileConfig {
                        backend: SurfaceBackend::Cpu,
                        workers: 2,
                    },
                    || {
                        attempting.wait();
                        install(canceled, || {
                            ran.store(true, Ordering::Relaxed);
                            Ok(())
                        })
                    },
                );
                result_tx.send(result).unwrap();
            });
            attempting.wait();
            canceled.store(true, Ordering::Release);
            let result_before_release = result_rx.recv_timeout(Duration::from_secs(2));
            held.wait();
            first.join().unwrap().unwrap();
            second.join().unwrap();
            assert_eq!(
                result_before_release.unwrap().unwrap_err().code,
                super::super::SurfaceErrorCode::Canceled
            );
            assert!(!ran.load(Ordering::Relaxed));
        });
    }
    #[test]
    fn cancellation_does_not_retry_or_start_jobs() {
        let called = AtomicBool::new(false);
        let result = compile_cohort(&[1, 2], &AtomicBool::new(true), &|_| {
            called.store(true, Ordering::Relaxed);
            Ok::<_, super::super::SurfaceError>(())
        });
        assert_eq!(
            result.unwrap_err().code,
            super::super::SurfaceErrorCode::Canceled
        );
        assert!(!called.load(Ordering::Relaxed));
    }
}
