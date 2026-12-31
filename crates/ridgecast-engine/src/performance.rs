//! Application-owned warm-terrain calibration. UI calls only queue or poll work.
//!
//! Coverage units are the normal engine's profile-work units; Site Finder units
//! are complete 360-ray, 64-point candidates. They are never interchangeable.
use crate::coverage_eta::{CoverageCalibrationScope, CoverageEta, CoverageTimingKey};
pub mod lidar;
use crate::engine::gpu::GpuEngine;
use crate::engine::propagation::{PropagationModel, PropagationSettings};
use crate::jobs::{CoverageAlgorithm, Wake};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
    mpsc,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const FIXTURE_VERSION: u32 = 2;
const FILE_VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_MEASUREMENTS: usize = 128;
const BENCHMARK_TARGET: Duration = Duration::from_secs(55);
const LIDAR_STAGE_LIMIT: Duration = Duration::from_secs(20);
const MIN_PROBE_TIME: Duration = Duration::from_millis(100);
static NEXT_SNAPSHOT_REVISION: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Backend {
    Cpu,
    Gpu,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkFamily {
    CoverageVertexGrid,
    CoverageRadialSweep,
    SiteCandidates,
}

impl WorkFamily {
    pub fn label(self) -> &'static str {
        match self {
            Self::CoverageVertexGrid => "Coverage · Vertex Grid",
            Self::CoverageRadialSweep => "Coverage · Radial Sweep",
            Self::SiteCandidates => "Site Finder · 360 rays × 64 points",
        }
    }
    pub fn unit_label(self) -> &'static str {
        if self == Self::SiteCandidates {
            "candidates/s"
        } else {
            "coverage units/s"
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BenchmarkMode {
    #[default]
    Quick,
    Extended,
}

impl BenchmarkMode {
    pub fn budget(self) -> Duration {
        Duration::from_secs(match self {
            Self::Quick => 30,
            Self::Extended => 120,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineIdentity {
    pub machine: String,
    pub cpu: String,
    pub workers: usize,
    pub build: String,
}

impl MachineIdentity {
    /// Probe hardware and fingerprint the executable only on a background
    /// worker or command-line benchmark thread, never from a UI callback.
    pub fn current() -> Self {
        static IDENTITY: std::sync::OnceLock<MachineIdentity> = std::sync::OnceLock::new();
        IDENTITY.get_or_init(Self::probe).clone()
    }

    fn probe() -> Self {
        let cpu = std::env::var("PROCESSOR_IDENTIFIER").unwrap_or_else(|_| {
            std::fs::read_to_string("/proc/cpuinfo")
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find(|line| line.starts_with("model name"))
                        .map(str::to_owned)
                })
                .unwrap_or_else(|| std::env::consts::ARCH.into())
        });
        Self {
            machine: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .unwrap_or_else(|_| "unknown-host".into()),
            cpu,
            workers: std::thread::available_parallelism().map_or(1, usize::from),
            build: format!(
                "{}:{}:{}:{}:{}:{}",
                crate::version::PKG_VERSION,
                crate::version::GIT_HASH,
                std::env::consts::OS,
                std::env::consts::ARCH,
                if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                },
                binary_fingerprint()
            ),
        }
    }
}

/// SHA-256 of the running executable, so rates persisted by a different build never match.
/// Reads the whole binary; call only from a worker.
fn binary_fingerprint() -> String {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let hash_binary = || -> std::io::Result<String> {
        let mut file = std::fs::File::open(std::env::current_exe()?)?;
        let mut hash = Sha256::new();
        let mut buffer = [0u8; 64 * 1024];
        loop {
            let bytes = file.read(&mut buffer)?;
            if bytes == 0 {
                break;
            }
            hash.update(&buffer[..bytes]);
        }
        Ok(format!("{:x}", hash.finalize()))
    };
    // An unidentified binary cannot reuse another process's persisted rates.
    hash_binary().unwrap_or_else(|_| {
        format!(
            "unidentified-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        )
    })
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CalibrationKey {
    pub machine: MachineIdentity,
    pub backend: Backend,
    pub backend_identity: String,
    pub family: WorkFamily,
    pub fixture_version: u32,
    pub propagation: PropagationSettings,
}

impl CalibrationKey {
    fn same_scope(&self, other: &Self) -> bool {
        self.machine == other.machine
            && self.backend == other.backend
            && self.backend_identity == other.backend_identity
            && self.family == other.family
            && self.fixture_version == other.fixture_version
            && self
                .propagation
                .matches_bare_earth_calibration(&other.propagation)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Calibration {
    pub key: CalibrationKey,
    pub units: f64,
    pub elapsed_seconds: f64,
    pub batches: u64,
    pub measured_at_unix: u64,
    #[serde(default)]
    pub min_batch_rate: f64,
    #[serde(default)]
    pub max_batch_rate: f64,
    #[serde(default)]
    pub probes: Vec<ProbeMeasurement>,
    #[serde(default)]
    pub envelope: MeasurementEnvelope,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProbeGeometry {
    pub range_m: f64,
    pub resolution_m: Option<f64>,
}

/// The three fixed (range, grid resolution) probes every calibration must contain, in order.
/// Site Finder work has no grid, so its resolution is `None`.
fn probe_geometries(family: WorkFamily) -> [ProbeGeometry; 3] {
    [(3000.0, 50.0), (5000.0, 100.0), (10_000.0, 200.0)].map(|(range_m, resolution_m)| {
        ProbeGeometry {
            range_m,
            resolution_m: (family != WorkFamily::SiteCandidates).then_some(resolution_m),
        }
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProbeMeasurement {
    pub geometry: ProbeGeometry,
    pub units: f64,
    pub elapsed_seconds: f64,
    pub batches: u64,
    pub min_batch_rate: f64,
    pub max_batch_rate: f64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct MeasurementEnvelope {
    pub min_range_m: f64,
    pub max_range_m: f64,
    pub min_resolution_m: Option<f64>,
    pub max_resolution_m: Option<f64>,
}

impl MeasurementEnvelope {
    fn from_probes(probes: &[ProbeMeasurement]) -> Self {
        Self {
            min_range_m: probes
                .iter()
                .map(|p| p.geometry.range_m)
                .fold(f64::INFINITY, f64::min),
            max_range_m: probes
                .iter()
                .map(|p| p.geometry.range_m)
                .fold(0.0, f64::max),
            min_resolution_m: probes
                .iter()
                .filter_map(|p| p.geometry.resolution_m)
                .reduce(f64::min),
            max_resolution_m: probes
                .iter()
                .filter_map(|p| p.geometry.resolution_m)
                .reduce(f64::max),
        }
    }

    pub fn label(&self) -> String {
        let range = format!(
            "{:.0}–{:.0} km",
            self.min_range_m / 1000.0,
            self.max_range_m / 1000.0
        );
        match (self.min_resolution_m, self.max_resolution_m) {
            (Some(low), Some(high)) => format!("{range}; {low:.0}–{high:.0} m grids"),
            _ => format!("{range}; 360 rays × 64 profile points"),
        }
    }
}

/// Sanity-checks a persisted or fresh timing. Rejects runs under 0.1 s (too noisy to trust),
/// non-finite or absurd (> 1e12 units/s) rates, and an overall rate outside its batch-rate range
/// (beyond a 1e-9 relative tolerance for float round-tripping).
fn valid_timing(units: f64, seconds: f64, batches: u64, low: f64, high: f64) -> bool {
    let rate = units / seconds;
    units.is_finite()
        && units > 0.0
        && seconds.is_finite()
        && seconds >= MIN_PROBE_TIME.as_secs_f64()
        && batches > 0
        && rate.is_finite()
        && rate > 0.0
        && rate <= 1e12
        && low.is_finite()
        && low > 0.0
        && high.is_finite()
        && high >= low
        && high <= 1e12
        && rate >= low * (1.0 - 1e-9)
        && rate <= high * (1.0 + 1e-9)
}

impl Calibration {
    /// Mean measured compute time of a batch at the middle (5 km) probe.
    pub fn representative_seconds(&self) -> Option<f64> {
        self.units_per_second()?;
        let probe = self.probes.get(1)?;
        Some(probe.elapsed_seconds / probe.batches as f64)
    }

    /// Overall rate in work units per second, or `None` when the record is not trustworthy.
    /// Validation is strict because the file is user-editable: the fixture version, probe
    /// geometries, envelope, and every total must be consistent with the per-probe timings.
    pub fn units_per_second(&self) -> Option<f64> {
        let rate = self.units / self.elapsed_seconds;
        let expected = probe_geometries(self.key.family);
        let close = |left: f64, right: f64| (left - right).abs() <= right.abs().max(1.0) * 1e-9;
        (self.key.fixture_version == FIXTURE_VERSION
            && self.probes.len() == expected.len()
            && self.probes.iter().zip(expected).all(|(probe, geometry)| {
                probe.geometry == geometry
                    && valid_timing(
                        probe.units,
                        probe.elapsed_seconds,
                        probe.batches,
                        probe.min_batch_rate,
                        probe.max_batch_rate,
                    )
            })
            && self.envelope == MeasurementEnvelope::from_probes(&self.probes)
            && valid_timing(
                self.units,
                self.elapsed_seconds,
                self.batches,
                self.min_batch_rate,
                self.max_batch_rate,
            )
            && close(self.units, self.probes.iter().map(|p| p.units).sum())
            && close(
                self.elapsed_seconds,
                self.probes.iter().map(|p| p.elapsed_seconds).sum(),
            )
            && self
                .probes
                .iter()
                .try_fold(0u64, |sum, p| sum.checked_add(p.batches))
                == Some(self.batches)
            && self.min_batch_rate
                == self
                    .probes
                    .iter()
                    .map(|p| p.min_batch_rate)
                    .fold(f64::INFINITY, f64::min)
            && self.max_batch_rate
                == self
                    .probes
                    .iter()
                    .map(|p| p.max_batch_rate)
                    .fold(0.0, f64::max))
        .then_some(rate)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct CalibrationSnapshot {
    pub measurements: Vec<Calibration>,
    #[serde(default)]
    pub lidar_measurements: Vec<lidar::LidarProbe>,
}

impl CalibrationSnapshot {
    fn compatible_with(&self, machine: &MachineIdentity, session: u64) -> Self {
        let mut measurements: Vec<_> = self
            .measurements
            .iter()
            .filter(|sample| &sample.key.machine == machine && sample.units_per_second().is_some())
            .cloned()
            .collect();
        measurements.sort_by_key(|sample| std::cmp::Reverse(sample.measured_at_unix));
        Self {
            measurements,
            lidar_measurements: self
                .lidar_measurements
                .iter()
                .filter(|sample| {
                    sample.compatible_machine(machine)
                        && (sample.key.storage_identity.is_some() || sample.key.session == session)
                })
                .cloned()
                .collect(),
        }
    }

    fn len(&self) -> usize {
        self.measurements.len() + self.lidar_measurements.len()
    }

    /// Merges LiDAR probes by key, dropping invalid ones and keeping the newest `MAX_PROBES`.
    /// With `replace` false (loading from disk) an existing in-memory probe wins.
    fn merge_lidar(&mut self, incoming: Vec<lidar::LidarProbe>, replace: bool) {
        for probe in incoming.into_iter().filter(lidar::LidarProbe::valid) {
            if let Some(existing) = self
                .lidar_measurements
                .iter_mut()
                .find(|sample| sample.key == probe.key)
            {
                if replace {
                    *existing = probe;
                }
            } else {
                self.lidar_measurements.push(probe);
            }
        }
        self.lidar_measurements
            .sort_by_key(|sample| std::cmp::Reverse(sample.measured_at_unix));
        self.lidar_measurements.truncate(lidar::MAX_PROBES);
    }
    /// Merges calibrations by key, dropping invalid ones and capping at `MAX_MEASUREMENTS`.
    /// With `replace` false (loading from disk) an existing in-memory measurement wins.
    fn merge(&mut self, incoming: Vec<Calibration>, replace: bool) {
        for measurement in incoming
            .into_iter()
            .filter(|sample| sample.units_per_second().is_some())
        {
            if let Some(existing) = self
                .measurements
                .iter_mut()
                .find(|sample| sample.key.same_scope(&measurement.key))
            {
                // Message generations determine freshness. Wall clocks can
                // move backwards between successful runs.
                if replace {
                    *existing = measurement;
                }
            } else {
                self.measurements.push(measurement);
            }
        }
        if self.measurements.len() > MAX_MEASUREMENTS {
            self.measurements
                .sort_by_key(|sample| std::cmp::Reverse(sample.measured_at_unix));
            self.measurements.truncate(MAX_MEASUREMENTS);
        }
    }

    /// Estimates Site Finder run time from a matching calibration. `None` when the request is
    /// degenerate or nothing matches the backend, propagation settings, and GPU identity.
    /// Features outside the benchmarked set double the estimate and clear `calibrated`.
    pub fn estimate_site(&self, request: SiteEstimateRequest<'_>) -> Option<Estimate> {
        if request.candidates == 0 || !request.range_m.is_finite() || request.range_m <= 0.0 {
            return None;
        }
        let calibration = self.measurements.iter().rev().find(|sample| {
            sample.key.family == WorkFamily::SiteCandidates
                && sample.key.backend == request.backend
                && sample
                    .key
                    .propagation
                    .matches_bare_earth_calibration(request.propagation)
                && (request.backend == Backend::Cpu
                    || request.gpu_identity == Some(sample.key.backend_identity.as_str()))
                && sample.units_per_second().is_some()
        });
        let sample = calibration?;
        let rate = sample.units_per_second()?;
        let factor = if request.compatible_features {
            1.0
        } else {
            2.0
        };
        let seconds = factor * request.candidates as f64 / rate;
        let low_rate = calibration.map_or(rate, |sample| {
            if sample.min_batch_rate > 0.0 {
                sample.min_batch_rate
            } else {
                rate
            }
        });
        let high_rate = calibration.map_or(rate, |sample| {
            if sample.max_batch_rate > 0.0 {
                sample.max_batch_rate
            } else {
                rate
            }
        });
        Some(Estimate {
            seconds,
            calibrated: (sample.envelope.min_range_m..=sample.envelope.max_range_m)
                .contains(&request.range_m)
                && request.compatible_features,
            lower_seconds: (factor * request.candidates as f64 / high_rate).min(seconds),
            upper_seconds: (factor * request.candidates as f64 / low_rate).max(seconds),
        })
    }

    /// Installs valid CPU coverage rates into the ETA model. GPU and Site Finder samples are
    /// skipped because the coverage ETA only models CPU profile work.
    pub fn calibrate_coverage(&self, eta: &mut CoverageEta) {
        eta.clear_calibration();
        for sample in &self.measurements {
            let algorithm = match sample.key.family {
                WorkFamily::CoverageVertexGrid => CoverageAlgorithm::VertexGrid,
                WorkFamily::CoverageRadialSweep => CoverageAlgorithm::RadialSweep,
                WorkFamily::SiteCandidates => continue,
            };
            if sample.key.backend != Backend::Cpu {
                continue;
            }
            if let Some(rate) = sample.units_per_second() {
                eta.install_calibration(
                    CoverageTimingKey {
                        algorithm,
                        model: sample.key.propagation.model.coverage_model(),
                        clutter: false,
                        measured_surface: false,
                    },
                    rate,
                    CoverageCalibrationScope {
                        angular_resolution_deg: (algorithm == CoverageAlgorithm::RadialSweep)
                            .then_some(10.0),
                        propagation: sample.key.propagation.clone(),
                        min_range_m: sample.envelope.min_range_m,
                        max_range_m: sample.envelope.max_range_m,
                        min_resolution_m: sample.envelope.min_resolution_m.unwrap_or_default(),
                        max_resolution_m: sample.envelope.max_resolution_m.unwrap_or_default(),
                    },
                );
            }
        }
    }
}

#[derive(Clone, Copy)]
pub struct SiteEstimateRequest<'a> {
    pub backend: Backend,
    pub candidates: u64,
    pub range_m: f64,
    pub propagation: &'a PropagationSettings,
    /// Center sampling, warm bare-earth terrain, no clutter/population/noise or
    /// directional/elevation antenna work.
    pub compatible_features: bool,
    pub gpu_identity: Option<&'a str>,
}

#[derive(Clone, Copy, Debug)]
pub struct Estimate {
    pub seconds: f64,
    pub calibrated: bool,
    pub lower_seconds: f64,
    pub upper_seconds: f64,
}

pub struct BenchmarkRequest {
    pub propagation: PropagationSettings,
    pub gpu: Option<Arc<GpuEngine>>,
}

#[derive(Clone, Default)]
struct BenchmarkCompletion {
    propagation: Vec<Calibration>,
    lidar: Vec<lidar::LidarProbe>,
    notes: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct BenchmarkStatus {
    pub message: String,
    pub progress: f32,
    pub loading: bool,
}

struct SnapshotTask {
    lidar: Vec<lidar::LidarProbe>,
    revision: u64,
    completion: Option<BenchmarkCompletion>,
}

enum StorageTask {
    Publish(SnapshotTask),
    Flush(mpsc::Sender<()>),
}

struct LoadedCalibration {
    compatible: CalibrationSnapshot,
    saved_measurements: usize,
}

enum Event {
    LidarDisplay {
        revision: u64,
        rows: Vec<lidar::DisplayRow>,
        score: Option<f64>,
    },
    Loaded(Result<LoadedCalibration, String>),
    Progress {
        generation: u64,
        message: String,
        fraction: f32,
    },
    Completed {
        generation: u64,
        result: Result<BenchmarkCompletion, String>,
    },
    Persisted {
        revision: u64,
        result: Result<(), String>,
    },
}

pub struct PerformanceService {
    snapshot: CalibrationSnapshot,
    status: BenchmarkStatus,
    generation: Arc<AtomicU64>,
    active: Option<u64>,
    receiver: mpsc::Receiver<Event>,
    sender: mpsc::Sender<Event>,
    storage: Option<mpsc::Sender<StorageTask>>,
    pending_save: Option<(u64, u64)>,
    lidar_rows: Arc<Vec<lidar::DisplayRow>>,
    lidar_score: Option<f64>,
    benchmark_notes: Vec<String>,
    wake: Wake,
    snapshot_revision: u64,
}

impl Default for PerformanceService {
    fn default() -> Self {
        Self::new(Wake::noop())
    }
}

impl PerformanceService {
    pub fn new(wake: Wake) -> Self {
        Self::with_storage_path(wake, calibration_path)
    }

    fn with_storage_path(wake: Wake, path: impl FnOnce() -> PathBuf + Send + 'static) -> Self {
        let (sender, receiver) = mpsc::channel();
        let (storage, tasks) = mpsc::channel();
        let storage_sender = sender.clone();
        let storage_wake = wake.clone();
        std::thread::spawn(move || {
            let path = path();
            let loaded = load_snapshot(&path).map(|disk| LoadedCalibration {
                compatible: disk.compatible_with(&MachineIdentity::current(), lidar::session_id()),
                saved_measurements: disk.len(),
            });
            install_lidar_runtime(loaded.as_ref().map_or_else(
                |_| Vec::new(),
                |loaded| loaded.compatible.lidar_measurements.clone(),
            ));
            let _ = storage_sender.send(Event::Loaded(loaded));
            storage_wake.notify();
            while let Ok(task) = tasks.recv() {
                match task {
                    StorageTask::Publish(task) => {
                        let rows = lidar::display_rows(&task.lidar);
                        let score = crate::engine::lidar::cache::root().and_then(|cache| {
                            let volume = lidar::storage_identity(&cache);
                            let probes = task
                                .completion
                                .as_ref()
                                .map_or(task.lidar.as_slice(), |completion| {
                                    completion.lidar.as_slice()
                                });
                            lidar::desktop_score(probes, volume.as_deref())
                        });
                        install_lidar_runtime(task.lidar);
                        let _ = storage_sender.send(Event::LidarDisplay {
                            revision: task.revision,
                            rows,
                            score,
                        });
                        if let Some(completion) = task.completion {
                            let _ = storage_sender.send(Event::Persisted {
                                revision: task.revision,
                                result: store_completion(&path, completion),
                            });
                        }
                        storage_wake.notify();
                    }
                    StorageTask::Flush(done) => {
                        let _ = done.send(());
                    }
                }
            }
        });
        Self {
            snapshot: Default::default(),
            status: BenchmarkStatus {
                message: "Loading saved calibration…".into(),
                progress: 0.0,
                loading: true,
            },
            generation: Arc::new(AtomicU64::new(0)),
            active: None,
            receiver,
            sender,
            storage: Some(storage),
            pending_save: None,
            wake,
            snapshot_revision: 0,
            lidar_rows: Arc::new(Vec::new()),
            lidar_score: None,
            benchmark_notes: Vec::new(),
        }
    }

    /// Spawns the standard benchmark worker. Progress and results arrive through `poll`.
    pub fn start(&mut self, request: BenchmarkRequest) -> Result<(), String> {
        if self.is_running() {
            return Err("A benchmark is already running or canceling.".into());
        }
        let generation = self
            .generation
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.active = Some(generation);
        self.status.message = "Preparing local synthetic terrain…".into();
        self.status.progress = 0.0;
        let flag = self.generation.clone();
        let sender = self.sender.clone();
        let wake = self.wake.clone();
        std::thread::spawn(move || {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                benchmark_all(
                    request,
                    crate::engine::lidar::cache::root(),
                    &flag,
                    generation,
                    &sender,
                    &wake,
                )
            }))
            .unwrap_or_else(|_| {
                Err("Benchmark worker failed; previous calibration retained.".into())
            });
            let _ = sender.send(Event::Completed { generation, result });
            wake.notify();
        });
        Ok(())
    }

    /// Returns true when measurements changed, so callers can refresh ETA caches.
    pub fn poll(&mut self) -> bool {
        let mut changed = false;
        let mut completion = None;
        while let Ok(event) = self.receiver.try_recv() {
            match event {
                Event::LidarDisplay {
                    revision,
                    rows,
                    score,
                } => {
                    if revision == self.snapshot_revision {
                        self.lidar_rows = Arc::new(rows);
                        self.lidar_score = score;
                        self.wake.notify();
                    }
                }
                Event::Loaded(result) => {
                    self.status.loading = false;
                    match result {
                        Ok(loaded) => {
                            let compatible_count = loaded.compatible.len();
                            changed |= compatible_count > 0;
                            self.snapshot.merge(loaded.compatible.measurements, false);
                            self.snapshot
                                .merge_lidar(loaded.compatible.lidar_measurements, false);
                            if self.generation.load(Ordering::Relaxed) == 0 {
                                self.status.message = match (
                                    compatible_count,
                                    loaded.saved_measurements,
                                ) {
                                    (0, 0) => "Ready. No calibration has been saved yet.".into(),
                                    (0, total) => format!(
                                        "Saved measurements ({total}) are outside this build, hardware, fixture or session scope. Run a benchmark to calibrate this setup."
                                    ),
                                    (count, total) if count < total => format!(
                                        "Loaded {count} of {total} saved measurements for this setup."
                                    ),
                                    _ => "Ready. Saved calibration loaded.".into(),
                                };
                            }
                        }
                        Err(error) => {
                            if self.generation.load(Ordering::Relaxed) == 0 {
                                self.status.message = error;
                            }
                        }
                    }
                }
                Event::Progress {
                    generation,
                    message,
                    fraction,
                } => {
                    if self.active == Some(generation)
                        && self.generation.load(Ordering::Relaxed) == generation
                    {
                        self.status.message = message;
                        self.status.progress = fraction.clamp(0.0, 1.0);
                    }
                }
                Event::Completed { generation, result } => {
                    if self.active != Some(generation) {
                        continue;
                    }
                    self.active = None;
                    if self.generation.load(Ordering::Relaxed) != generation {
                        self.status.message =
                            "Canceled. Previous successful calibration retained.".into();
                        continue;
                    }
                    match result {
                        Ok(mut samples) => {
                            self.benchmark_notes = std::mem::take(&mut samples.notes);
                            completion = Some((generation, samples.clone()));
                            self.snapshot.merge(samples.propagation, true);
                            self.snapshot.merge_lidar(samples.lidar, true);
                            self.status.progress = 1.0;
                            self.status.message = "Benchmark complete. Saving measurements…".into();
                            changed = true;
                        }
                        Err(error) => {
                            self.status.message =
                                format!("{error} Previous successful calibration retained.")
                        }
                    }
                }
                Event::Persisted { revision, result } => {
                    if let Some((pending_revision, generation)) = self.pending_save
                        && revision == pending_revision
                    {
                        self.pending_save = None;
                        if self.generation.load(Ordering::Relaxed) == generation {
                            self.status.message = match result {
                                Ok(()) => "Benchmark complete. Measurements saved to disk.".into(),
                                Err(error) => format!(
                                    "Calibration is available for this session; save failed: {error}"
                                ),
                            };
                        }
                    }
                }
            }
        }
        if changed {
            self.snapshot_revision = NEXT_SNAPSHOT_REVISION.fetch_add(1, Ordering::Relaxed);
            self.lidar_rows = Arc::new(Vec::new());
            self.lidar_score = None;
            if let Some((generation, _)) = &completion {
                self.pending_save = Some((self.snapshot_revision, *generation));
            }
            if let Some(storage) = &self.storage {
                let task = StorageTask::Publish(SnapshotTask {
                    lidar: self.snapshot.lidar_measurements.clone(),
                    revision: self.snapshot_revision,
                    completion: completion.map(|(_, samples)| samples),
                });
                if storage.send(task).is_err() && self.pending_save.take().is_some() {
                    self.status.message =
                        "Calibration is available for this session; the storage worker stopped."
                            .into();
                }
            }
        }
        changed
    }

    /// Gives the shutdown worker a barrier behind the accepted benchmark writes.
    pub fn flush_pending_save(&self) -> Option<mpsc::Receiver<()>> {
        self.pending_save?;
        let (done, ready) = mpsc::channel();
        self.storage.as_ref()?.send(StorageTask::Flush(done)).ok()?;
        Some(ready)
    }

    /// Requests cancellation of the running benchmark by advancing the generation; the worker
    /// notices at its next batch boundary and its late results are then discarded by `poll`.
    pub fn cancel(&mut self) {
        if self.active.is_some() {
            self.generation.fetch_add(1, Ordering::Relaxed);
            self.status.message = "Canceling after the current batch…".into();
        }
    }
    pub fn is_running(&self) -> bool {
        self.active.is_some()
    }
    pub fn status(&self) -> &BenchmarkStatus {
        &self.status
    }
    pub fn snapshot(&self) -> &CalibrationSnapshot {
        &self.snapshot
    }
    pub fn lidar_rows(&self) -> Arc<Vec<lidar::DisplayRow>> {
        self.lidar_rows.clone()
    }
    pub fn lidar_score(&self) -> Option<f64> {
        self.lidar_score
    }
    pub fn benchmark_notes(&self) -> &[String] {
        &self.benchmark_notes
    }
    pub fn snapshot_revision(&self) -> u64 {
        self.snapshot_revision
    }
    pub fn estimate_site(&self, request: SiteEstimateRequest<'_>) -> Option<Estimate> {
        self.snapshot.estimate_site(request)
    }
    pub fn calibrate_coverage(&self, eta: &mut CoverageEta) {
        self.snapshot.calibrate_coverage(eta);
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn for_ui_tests() -> Self {
        let (_, receiver) = mpsc::channel();
        let mut service = Self::without_storage(receiver);
        service.status.message = "Ready. Saved calibration loaded.".into();
        service
    }

    /// Model a running benchmark and let a desktop test deliver its completion
    /// at a precise point without measuring hardware or touching calibration files.
    #[cfg(any(test, feature = "test-support"))]
    pub fn pending_benchmark_for_ui_tests() -> (Self, impl FnOnce()) {
        let (tx, rx) = mpsc::channel();
        let mut service = Self::without_storage(rx);
        let generation = 1;
        service.generation.store(generation, Ordering::Relaxed);
        service.active = Some(generation);
        (service, move || {
            tx.send(Event::Completed {
                generation,
                result: Ok(BenchmarkCompletion::default()),
            })
            .unwrap();
        })
    }

    #[cfg(any(test, feature = "test-support"))]
    fn without_storage(receiver: mpsc::Receiver<Event>) -> Self {
        Self {
            snapshot: Default::default(),
            status: BenchmarkStatus {
                message: String::new(),
                progress: 0.0,
                loading: false,
            },
            generation: Arc::new(AtomicU64::new(0)),
            active: None,
            receiver,
            sender: mpsc::channel().0,
            storage: None,
            pending_save: None,
            wake: Wake::noop(),
            snapshot_revision: 0,
            lidar_rows: Arc::new(Vec::new()),
            lidar_score: None,
            benchmark_notes: Vec::new(),
        }
    }
}

impl Drop for PerformanceService {
    fn drop(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Serialize, Deserialize)]
struct StoredCalibration {
    version: u32,
    snapshot: CalibrationSnapshot,
}

fn calibration_path() -> PathBuf {
    directories::ProjectDirs::from("com", "ridgecast", "ridgecast")
        .map(|dirs| dirs.config_dir().join("performance-calibration.json"))
        .unwrap_or_else(|| PathBuf::from("performance-calibration.json"))
}

/// Reads the bounded on-disk archive. A missing file is an empty snapshot.
fn load_snapshot(path: &Path) -> Result<CalibrationSnapshot, String> {
    use std::io::Read;
    let file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(error) => return Err(format!("Saved calibration could not be read: {error}")),
    };
    let mut bytes = Vec::new();
    file.take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| error.to_string())?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err("Saved calibration exceeds its size limit.".into());
    }
    let stored: StoredCalibration = serde_json::from_slice(&bytes)
        .map_err(|error| format!("Saved calibration is invalid: {error}"))?;
    if stored.version != FILE_VERSION
        || stored.snapshot.measurements.len() > MAX_MEASUREMENTS
        || stored.snapshot.lidar_measurements.len() > lidar::MAX_PROBES
    {
        return Err("Saved calibration has an unsupported version or too many samples.".into());
    }
    Ok(stored.snapshot)
}

/// Merges only this run's results into the archive. The lock also covers the read so another
/// RidgeCast process can save its own workloads without either process losing the other's work.
fn store_completion(path: &Path, completion: BenchmarkCompletion) -> Result<(), String> {
    let lock_archive = || -> std::io::Result<std::fs::File> {
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            std::fs::create_dir_all(parent)?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock()?;
        Ok(lock)
    };
    let _lock = lock_archive().map_err(|error| error.to_string())?;
    let mut previous = load_snapshot(path)?;
    previous
        .measurements
        .sort_by_key(|sample| sample.measured_at_unix);
    let mut disk = CalibrationSnapshot::default();
    disk.merge(previous.measurements, true);
    disk.merge_lidar(previous.lidar_measurements, true);
    disk.merge(completion.propagation, true);
    disk.merge_lidar(completion.lidar, true);
    save_snapshot(path, &disk)
}

/// Writes the snapshot atomically, evicting the oldest measurement (of either kind) until the
/// JSON fits `MAX_FILE_BYTES`, the same limit `load_snapshot` enforces on read.
fn save_snapshot(path: &Path, snapshot: &CalibrationSnapshot) -> Result<(), String> {
    let mut bounded = CalibrationSnapshot::default();
    bounded.merge(snapshot.measurements.clone(), true);
    bounded.merge_lidar(snapshot.lidar_measurements.clone(), true);
    let bytes = loop {
        let stored = StoredCalibration {
            version: FILE_VERSION,
            snapshot: bounded.clone(),
        };
        let bytes = serde_json::to_vec_pretty(&stored).map_err(|error| error.to_string())?;
        if bytes.len() as u64 <= MAX_FILE_BYTES {
            break bytes;
        }
        let old_propagation = bounded
            .measurements
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.measured_at_unix)
            .map(|(index, s)| (index, s.measured_at_unix));
        let old_lidar = bounded
            .lidar_measurements
            .iter()
            .enumerate()
            .min_by_key(|(_, s)| s.measured_at_unix)
            .map(|(index, s)| (index, s.measured_at_unix));
        match (old_propagation, old_lidar) {
            (Some((index, time)), Some((_, lidar_time))) if time <= lidar_time => {
                bounded.measurements.remove(index);
            }
            (_, Some((index, _))) => {
                bounded.lidar_measurements.remove(index);
            }
            (Some((index, _)), None) => {
                bounded.measurements.remove(index);
            }
            (None, None) => return Err("Calibration envelope exceeds its storage limit.".into()),
        }
    };
    crate::shared_config::write_settings_atomically(path, &bytes).map_err(|error| error.to_string())
}

/// Publishes the LiDAR probes to the engine's runtime so surface preparation can pick a
/// calibrated CPU/GPU split.
fn install_lidar_runtime(probes: Vec<lidar::LidarProbe>) {
    let identity = crate::engine::lidar::cache::root()
        .as_deref()
        .and_then(lidar::storage_identity);
    crate::engine::lidar::surface::runtime::set_calibration(
        probes,
        MachineIdentity::current(),
        identity,
        lidar::session_id(),
    );
}

/// A private pool carries captured settings into the compatibility Site Finder
/// evaluator's Rayon rays without changing application propagation defaults.
fn fixture_pool(settings: &PropagationSettings) -> Result<rayon::ThreadPool, String> {
    let settings = settings.clone();
    rayon::ThreadPoolBuilder::new()
        .spawn_handler(move |thread| {
            let settings = settings.clone();
            std::thread::Builder::new()
                .name(format!("calibration-ray-{}", thread.index()))
                .spawn(move || {
                    let _snapshot = crate::engine::propagation::enter_settings_snapshot(settings);
                    thread.run();
                })?;
            Ok(())
        })
        .build()
        .map_err(|error| error.to_string())
}

struct BenchmarkRun<'a> {
    flag: &'a Arc<AtomicU64>,
    generation: u64,
    sender: &'a mpsc::Sender<Event>,
    wake: &'a Wake,
    started: Instant,
}

impl BenchmarkRun<'_> {
    fn checkpoint(&self) -> Result<(), String> {
        if self.flag.load(Ordering::Relaxed) != self.generation {
            return Err("Benchmark canceled.".into());
        }
        Ok(())
    }

    fn report(&self, message: String) {
        let fraction = self.started.elapsed().as_secs_f32() / BENCHMARK_TARGET.as_secs_f32();
        let _ = self.sender.send(Event::Progress {
            generation: self.generation,
            message,
            fraction: fraction.min(0.99),
        });
        self.wake.notify();
    }
}

/// Runs the standard fixture with a shared wall-clock target. LiDAR has an early admission
/// deadline so propagation can use the remainder. A watcher relays cancellation to native work.
fn benchmark_all(
    request: BenchmarkRequest,
    lidar_cache: Option<PathBuf>,
    flag: &Arc<AtomicU64>,
    generation: u64,
    sender: &mpsc::Sender<Event>,
    wake: &Wake,
) -> Result<BenchmarkCompletion, String> {
    let run = BenchmarkRun {
        flag,
        generation,
        sender,
        wake,
        started: Instant::now(),
    };
    run.checkpoint()?;
    let native_cancel = std::sync::atomic::AtomicBool::new(false);
    let stop = std::sync::atomic::AtomicBool::new(false);
    let task_active = Arc::new(AtomicU64::new(1));
    struct Stop<'a>(&'a std::sync::atomic::AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                if flag.load(Ordering::Relaxed) != generation {
                    native_cancel.store(true, Ordering::Relaxed);
                    task_active.store(0, Ordering::Relaxed);
                    break;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        });
        let _stop = Stop(&stop);
        let mut completion = BenchmarkCompletion::default();
        if let Some(cache_path) = lidar_cache {
            run.report("Preparing the LiDAR tile…".into());
            let machine = MachineIdentity::current();
            let result = crate::engine::download_tracker::with_task_cancellation(
                task_active.clone(),
                || {
                    lidar::run_desktop_benchmark(
                        cache_path,
                        machine,
                        request.gpu.clone(),
                        run.started + LIDAR_STAGE_LIMIT,
                        &native_cancel,
                        &|| run.checkpoint().is_err(),
                        &mut |_, _| run.report("Measuring LiDAR tile preparation…".into()),
                    )
                },
            );
            run.checkpoint()?;
            match result {
                Ok(probes) => {
                    if !probes.iter().any(lidar::is_desktop_warm_probe) {
                        completion.notes.push(
                            "LiDAR tile timing needs five warm trials. The stage ran out of time."
                                .into(),
                        );
                    }
                    completion.lidar = probes;
                }
                Err(error) => completion
                    .notes
                    .push(format!("LiDAR tile timing unavailable. {error}")),
            }
        } else {
            completion.notes.push(
                "LiDAR tile timing unavailable. Set a LiDAR cache location to measure it.".into(),
            );
        }
        let (propagation, gpu_note) = benchmark_propagation(&request, &run)?;
        completion.propagation = propagation;
        completion.notes.extend(gpu_note);
        run.checkpoint()?;
        Ok(completion)
    })
}

/// Measures each applicable workload at three fixed geometries. Each probe gets a
/// share of the remaining wall time after warmup, with a minimum of one valid sample.
fn benchmark_propagation(
    request: &BenchmarkRequest,
    run: &BenchmarkRun<'_>,
) -> Result<(Vec<Calibration>, Option<String>), String> {
    run.checkpoint()?;
    let machine = MachineIdentity::current();
    let mut propagation = request.propagation.clone().normalized();
    // This fixture calibrates bare-earth profile work, never LiDAR preparation.
    propagation.itm_dsm.land_cover_blobs = false;
    propagation.itm_dsm.link_corridors = false;
    propagation.itm_dsm.local_surfaces.clear();
    let fixture = Fixture::new()?;
    run.checkpoint()?;
    let pool = fixture_pool(&propagation)?;
    let mut tasks = Vec::new();
    // If optional GPU work fails, later CPU probes can use its remaining time.
    if request.gpu.is_some() && propagation.supports_gpu() {
        tasks.push((WorkFamily::SiteCandidates, Backend::Gpu));
    }
    tasks.extend([
        (WorkFamily::CoverageVertexGrid, Backend::Cpu),
        (WorkFamily::CoverageRadialSweep, Backend::Cpu),
    ]);
    // The public compatibility site evaluator cannot supply the terminal and
    // climatic inputs required by the full P.1812 implementation.
    if propagation.model != PropagationModel::ItuRP1812Complete {
        tasks.push((WorkFamily::SiteCandidates, Backend::Cpu));
    }
    let total_probes = tasks.len() * 3;
    let deadline = run.started + BENCHMARK_TARGET;
    let mut results = Vec::new();
    let mut gpu_note = None;
    for (index, &(family, backend)) in tasks.iter().enumerate() {
        let label = match (family, backend) {
            (WorkFamily::CoverageVertexGrid | WorkFamily::CoverageRadialSweep, _) => {
                "Measuring Coverage…"
            }
            (WorkFamily::SiteCandidates, Backend::Cpu) => "Measuring Site Finder on the CPU…",
            (WorkFamily::SiteCandidates, Backend::Gpu) => "Measuring Site Finder on the GPU…",
        };
        let measure =
            |(probe_index, geometry): (usize, ProbeGeometry)| -> Result<ProbeMeasurement, String> {
                let batch = || {
                    run.checkpoint()?;
                    match family {
                        WorkFamily::CoverageVertexGrid | WorkFamily::CoverageRadialSweep => {
                            let algorithm = if family == WorkFamily::CoverageVertexGrid {
                                CoverageAlgorithm::VertexGrid
                            } else {
                                CoverageAlgorithm::RadialSweep
                            };
                            pool.install(|| {
                                fixture.coverage_batch(
                                    algorithm,
                                    geometry,
                                    &propagation,
                                    run.flag.clone(),
                                    run.generation,
                                )
                            })
                        }
                        WorkFamily::SiteCandidates => {
                            let start = Instant::now();
                            let gpu = if backend == Backend::Gpu {
                                request.gpu.as_deref()
                            } else {
                                None
                            };
                            pool.install(|| fixture.site_batch(gpu, geometry.range_m))?;
                            Ok((1.0, start.elapsed()))
                        }
                    }
                };
                run.report(label.into());
                // GPU pipeline, allocation, local terrain and CPU instruction warmup
                // are deliberately separate from the timed samples below.
                batch()?;
                run.checkpoint()?;
                let started = Instant::now();
                let per_probe = deadline.saturating_duration_since(started)
                    / (total_probes - (index * 3 + probe_index)) as u32;
                let mut last_progress = started;
                let (mut units, mut elapsed, mut batches) = (0.0, Duration::ZERO, 0u64);
                let (mut min_rate, mut max_rate) = (f64::INFINITY, 0.0f64);
                while started.elapsed() < per_probe || elapsed < MIN_PROBE_TIME {
                    let (batch_units, batch_elapsed) = batch()?;
                    run.checkpoint()?;
                    if !batch_units.is_finite()
                        || batch_units <= 0.0
                        || batch_elapsed == Duration::ZERO
                    {
                        return Err(format!(
                            "{} produced an invalid timing sample.",
                            family.label()
                        ));
                    }
                    units += batch_units;
                    elapsed += batch_elapsed;
                    batches += 1;
                    let batch_rate = batch_units / batch_elapsed.as_secs_f64();
                    min_rate = min_rate.min(batch_rate);
                    max_rate = max_rate.max(batch_rate);
                    if last_progress.elapsed() >= Duration::from_millis(250) {
                        run.report(label.into());
                        last_progress = Instant::now();
                    }
                }
                Ok(ProbeMeasurement {
                    geometry,
                    units,
                    elapsed_seconds: elapsed.as_secs_f64(),
                    batches,
                    min_batch_rate: min_rate,
                    max_batch_rate: max_rate,
                })
            };
        let probes = probe_geometries(family)
            .into_iter()
            .enumerate()
            .map(measure)
            .collect::<Result<Vec<_>, _>>();
        run.checkpoint()?;
        let probes = match probes {
            Ok(probes) => probes,
            Err(error) if backend == Backend::Gpu => {
                gpu_note = Some(format!("Site Finder GPU timing unavailable. {error}"));
                continue;
            }
            Err(error) => return Err(error),
        };
        let sample = Calibration {
            key: CalibrationKey {
                machine: machine.clone(),
                backend,
                backend_identity: request
                    .gpu
                    .as_deref()
                    .filter(|_| backend == Backend::Gpu)
                    .map_or_else(|| "cpu".into(), |gpu| gpu.identity().to_string()),
                family,
                fixture_version: FIXTURE_VERSION,
                propagation: propagation.clone(),
            },
            units: probes.iter().map(|p| p.units).sum(),
            elapsed_seconds: probes.iter().map(|p| p.elapsed_seconds).sum(),
            batches: probes.iter().map(|p| p.batches).sum(),
            measured_at_unix: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            min_batch_rate: probes
                .iter()
                .map(|p| p.min_batch_rate)
                .fold(f64::INFINITY, f64::min),
            max_batch_rate: probes.iter().map(|p| p.max_batch_rate).fold(0.0, f64::max),
            envelope: MeasurementEnvelope::from_probes(&probes),
            probes,
        };
        if sample.units_per_second().is_some() {
            results.push(sample);
        } else if backend == Backend::Gpu {
            gpu_note = Some("Site Finder GPU timing did not produce a valid sample.".into());
        } else {
            return Err("Benchmark duration was too short for a reliable sample.".into());
        }
    }
    Ok((results, gpu_note))
}

/// Synthetic 256x256 sinusoidal DEM over a 1-degree box, served from an in-memory local source
/// so benchmarks never touch the network or the user's terrain cache.
struct Fixture {
    directory: tempfile::TempDir,
    terrain: Arc<crate::engine::terrain::TerrainManager>,
    land_cover: Arc<crate::engine::landcover::LandCoverManager>,
    cache: Arc<std::sync::Mutex<crate::engine::coverage_cache::CoverageCache>>,
}

impl Fixture {
    fn new() -> Result<Self, String> {
        use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole};
        use crate::engine::terrain::{
            RasterBounds, TerrainManager, TerrainManagerConfig, TerrainTile,
        };
        let directory = tempfile::tempdir().map_err(|error| error.to_string())?;
        let bounds = RasterBounds {
            west: -79.0,
            south: 43.0,
            east: -78.0,
            north: 44.0,
        };
        let source = LocalRasterSource {
            sha256: "synthetic-calibration-dem-v1".into(),
            name: "Calibration terrain".into(),
            original_path: directory.path().join("in-memory.dem"),
            cached_path: directory.path().join("in-memory.dem"),
            role: RasterRole::BareEarthDem,
            bounds,
            width: 256,
            height: 256,
            vertical_units: "m".into(),
            vertical_datum: "synthetic".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(directory.path().join("terrain")),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                local_dem_sources: vec![source.clone()],
                ..Default::default()
            },
        ));
        let data = (0..256 * 256)
            .map(|index| {
                let x = (index % 256) as f64 / 256.0;
                let y = (index / 256) as f64 / 256.0;
                (200.0 + 80.0 * (x * 24.0).sin() * (y * 19.0).cos()) as f32
            })
            .collect();
        terrain.local_source_store().insert(LocalRaster {
            source,
            tile: Arc::new(TerrainTile {
                bounds,
                width: 256,
                height: 256,
                storage: crate::engine::terrain::TerrainStorage::Dense(data),
            }),
        })?;
        let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            directory.path().join("land-cover"),
        )));
        let cache = Arc::new(std::sync::Mutex::new(
            crate::engine::coverage_cache::CoverageCache::new(directory.path()),
        ));
        Ok(Self {
            directory,
            terrain,
            land_cover,
            cache,
        })
    }

    /// One full Site Finder candidate (360 rays x 63 segments of 64 profile points). Errors
    /// rather than falling back to CPU if the result is incomplete, so a GPU failure can
    /// never be recorded as GPU speed.
    fn site_batch(&self, gpu: Option<&GpuEngine>, range_m: f64) -> Result<(), String> {
        let sample = if let Some(gpu) = gpu {
            crate::engine::site_finder::evaluate_site_score_gpu(
                43.5,
                -78.5,
                range_m,
                146.0,
                &self.terrain,
                gpu,
                10.0,
                2.0,
                33.0,
                5.0,
                2.0,
                20.0,
                10.0,
                0.0,
                None,
            )
        } else {
            crate::engine::site_finder::evaluate_site_score(
                43.5,
                -78.5,
                range_m,
                146.0,
                &self.terrain,
                10.0,
                2.0,
                33.0,
                5.0,
                2.0,
                20.0,
                10.0,
                0.0,
                None,
            )
        };
        let count = sample.count_good + sample.count_fair + sample.count_marg + sample.count_none;
        if !sample.score.is_finite()
            || count != 360 * 63
            || sample.count_good + sample.count_fair + sample.count_marg == 0
        {
            return Err("Site benchmark did not produce a complete result; GPU failures are not replaced by CPU work.".into());
        }
        Ok(())
    }

    /// Runs one real coverage computation through the normal engine and returns its
    /// (profile-work units, elapsed) timing. Thresholds are set absurdly low so no cell is
    /// culled and the work is independent of the fixture's signal levels.
    fn coverage_batch(
        &self,
        algorithm: CoverageAlgorithm,
        geometry: ProbeGeometry,
        propagation: &PropagationSettings,
        flag: Arc<AtomicU64>,
        generation: u64,
    ) -> Result<(f64, Duration), String> {
        use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy};
        use crate::graph::models::NodeProfile;
        use crate::jobs::{CoverageMergeMode, CoverageMode};
        let (sender, receiver) = mpsc::sync_channel::<crate::jobs::CoverageUpdate>(4);
        let collector = std::thread::spawn(move || {
            let mut timing = None;
            let (mut complete, mut cells, mut invalid) = (false, 0, false);
            while let Ok(update) = receiver.recv() {
                complete |= update.is_finished;
                cells += update.hexes.len();
                invalid |= update
                    .hexes
                    .iter()
                    .any(|cell| cell.unavailable_offline || !cell.snr_db.is_finite());
                if update.timing.is_some() {
                    timing = update.timing;
                }
            }
            (timing, complete, cells, invalid)
        });
        let node = NodeProfile {
            id: 1,
            lat: 43.5,
            lon: -78.5,
            coverage_resolution_m: geometry.resolution_m.unwrap_or(100.0),
            ..Default::default()
        }
        .resolve(None);
        let run = CoverageRun {
            shared_surface_context: Default::default(),
            nodes: vec![node],
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Recompute,
            test_node: NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm,
            frequency_mhz: 146.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: geometry.resolution_m.unwrap_or(100.0),
            range_m: geometry.range_m,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: crate::engine::landcover::LandCoverConfig {
                enabled: false,
                ..Default::default()
            },
            propagation: propagation.clone(),
            ambient_noise: Default::default(),
            terrain: self.terrain.clone(),
            land_cover: self.land_cover.clone(),
            cache: self.cache.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: flag,
            version: generation,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };
        run.run(sender, Wake::noop());
        let (timing, complete, cells, invalid) = collector
            .join()
            .map_err(|_| "Coverage benchmark collector failed.".to_string())?;
        // Keep temporary caches alive through every normal-engine batch.
        let _ = &self.directory;
        if !complete || cells == 0 || invalid {
            return Err("Coverage benchmark did not produce complete finite coverage.".into());
        }
        timing
            .map(|sample| (sample.units, sample.elapsed))
            .ok_or_else(|| "Coverage benchmark produced no fresh CPU timing.".into())
    }
}

/// Exercise the real test fixture once in CI. Opt in to repeated samples with
/// RIDGECAST_BENCH=1 and a single test thread. Timing has no pass threshold.
#[cfg(any(test, feature = "test-support"))]
pub fn planning_probe<T>(label: &str, iterations: usize, mut operation: impl FnMut() -> T) -> T {
    let value = operation();
    if std::env::var_os("RIDGECAST_BENCH").is_some_and(|v| v == "1") {
        let mut times = [0.; 9];
        for time in &mut times {
            let start = std::time::Instant::now();
            for _ in 0..iterations {
                std::hint::black_box(operation());
            }
            *time = start.elapsed().as_secs_f64() * 1e6 / iterations as f64;
        }
        times.sort_unstable_by(f64::total_cmp);
        eprintln!(
            "planning probe {label} median {:.3} us, range {:.3}..{:.3} us",
            times[4], times[0], times[8]
        );
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lidar_sample() -> lidar::LidarProbe {
        lidar::LidarProbe {
            key: lidar::LidarProbeKey {
                machine: MachineIdentity::current(),
                compiler_version: lidar::COMPILER_VERSION,
                fixture_version: lidar::FIXTURE_VERSION,
                adapter: Some("test-compute".into()),
                workers: MachineIdentity::current().workers.min(64),
                side: 1024,
                spacing_m: 0.9144,
                dense: true,
                cohort_jobs: 6,
                pipeline_slots: 2,
                storage_identity: Some("test-volume".into()),
                warm: true,
                session: 0,
            },
            trials: (0..5)
                .map(|_| lidar::LidarTrial {
                    cpu_wall_seconds: 10.0,
                    gpu_wall_seconds: Some(5.0),
                    stages: Vec::new(),
                    gpu_stages: Vec::new(),
                    gpu_unavailable_reason: None,
                    correctness_verified: true,
                })
                .collect(),
            measured_at_unix: 1,
            storage: None,
            fixture_checksum: "0".repeat(64),
        }
    }

    #[test]
    fn old_calibration_keeps_propagation_and_defaults_lidar() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let stored = serde_json::json!({"version":FILE_VERSION,"snapshot":{"measurements":[measurement(WorkFamily::SiteCandidates)]}});
        std::fs::write(&path, serde_json::to_vec(&stored).unwrap()).unwrap();
        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.measurements.len(), 1);
        assert!(loaded.lidar_measurements.is_empty());
    }

    #[test]
    fn lidar_persistence_keeps_full_path_samples_separate_from_propagation() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let snapshot = CalibrationSnapshot {
            measurements: vec![measurement(WorkFamily::SiteCandidates)],
            lidar_measurements: vec![lidar_sample()],
        };
        save_snapshot(&path, &snapshot).unwrap();
        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.measurements.len(), 1);
        assert_eq!(loaded.lidar_measurements.len(), 1);
        assert_eq!(
            loaded.lidar_measurements[0].trials[0].gpu_wall_seconds,
            Some(5.0)
        );
    }

    #[test]
    fn saved_calibration_status_confirms_the_write() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        sender
            .send(Event::Completed {
                generation: 1,
                result: Ok(BenchmarkCompletion {
                    propagation: vec![measurement(WorkFamily::SiteCandidates)],
                    ..Default::default()
                }),
            })
            .unwrap();
        service.poll();
        assert!(service.status.message.contains("Saving"));
        sender
            .send(Event::Persisted {
                revision: service.snapshot_revision(),
                result: Ok(()),
            })
            .unwrap();
        service.poll();
        assert!(service.status.message.contains("saved to disk"));
    }

    #[test]
    fn lidar_success_updates_service_without_replacing_propagation() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service
            .snapshot
            .measurements
            .push(measurement(WorkFamily::SiteCandidates));
        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        sender
            .send(Event::Completed {
                generation: 1,
                result: Ok(BenchmarkCompletion {
                    lidar: vec![lidar_sample()],
                    ..Default::default()
                }),
            })
            .unwrap();
        assert!(service.poll());
        assert_eq!(service.snapshot.measurements.len(), 1);
        assert_eq!(service.snapshot.lidar_measurements.len(), 1);
    }

    #[test]
    fn lidar_cancel_preserves_previous_snapshot() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service.snapshot.lidar_measurements.push(lidar_sample());
        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        service.cancel();
        let mut incoming = lidar_sample();
        incoming.trials[0].cpu_wall_seconds = 100.0;
        sender
            .send(Event::Completed {
                generation: 1,
                result: Ok(BenchmarkCompletion {
                    lidar: vec![incoming],
                    ..Default::default()
                }),
            })
            .unwrap();
        assert!(!service.poll());
        assert_eq!(
            service.snapshot.lidar_measurements[0].trials[0].cpu_wall_seconds,
            10.0
        );
    }

    #[test]
    fn lidar_snapshot_trims_old_valid_records_before_atomic_save() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let mut snapshot = CalibrationSnapshot::default();
        for index in 0..lidar::MAX_PROBES {
            let mut sample = lidar_sample();
            sample.measured_at_unix = index as u64;
            sample.key.adapter = Some(format!("{index}-{}", "a".repeat(3900)));
            sample.trials = vec![sample.trials[0].clone(); lidar::MAX_TRIALS];
            for trial in &mut sample.trials {
                trial.stages = vec![
                    crate::engine::lidar::surface::compiler::StageTiming {
                        stage: Some(crate::engine::lidar::surface::compiler::BuildStage::Read),
                        elapsed_seconds: 1.0,
                        bytes: 1,
                        items: 1
                    };
                    32
                ];
                trial.gpu_stages = trial.stages.clone();
            }
            assert!(sample.valid());
            snapshot.lidar_measurements.push(sample);
        }
        save_snapshot(&path, &snapshot).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() <= MAX_FILE_BYTES);
        let loaded = load_snapshot(&path).unwrap();
        assert!(!loaded.lidar_measurements.is_empty());
        assert!(loaded.lidar_measurements.len() < lidar::MAX_PROBES);
        assert_eq!(
            loaded
                .lidar_measurements
                .iter()
                .map(|probe| probe.measured_at_unix)
                .max(),
            Some(63)
        );
    }

    #[test]
    fn lidar_failed_completion_preserves_every_previous_work_family() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service
            .snapshot
            .measurements
            .push(measurement(WorkFamily::SiteCandidates));
        service.snapshot.lidar_measurements.push(lidar_sample());
        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        sender
            .send(Event::Completed {
                generation: 1,
                result: Err("fixture validation failed".into()),
            })
            .unwrap();
        assert!(!service.poll());
        assert_eq!(service.snapshot.measurements.len(), 1);
        assert_eq!(service.snapshot.lidar_measurements.len(), 1);
    }
    #[test]
    fn persisted_unknown_volume_lidar_does_not_cross_sessions() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let mut sample = lidar_sample();
        sample.key.storage_identity = None;
        sample.key.session = lidar::session_id().wrapping_add(1);
        let snapshot = CalibrationSnapshot {
            measurements: vec![measurement(WorkFamily::SiteCandidates)],
            lidar_measurements: vec![sample],
        };
        save_snapshot(&path, &snapshot).unwrap();
        let archive = load_snapshot(&path).unwrap();
        assert_eq!(archive.lidar_measurements.len(), 1);
        let loaded = archive.compatible_with(&MachineIdentity::current(), lidar::session_id());
        assert!(loaded.lidar_measurements.is_empty());
        assert_eq!(loaded.measurements.len(), 1);
    }

    fn measurement(family: WorkFamily) -> Calibration {
        let probes: Vec<_> = probe_geometries(family)
            .into_iter()
            .map(|geometry| ProbeMeasurement {
                geometry,
                units: 100.0 / 3.0,
                elapsed_seconds: 2.0 / 3.0,
                batches: 1,
                min_batch_rate: 40.0,
                max_batch_rate: 60.0,
            })
            .collect();
        Calibration {
            key: CalibrationKey {
                machine: MachineIdentity::current(),
                backend: Backend::Cpu,
                backend_identity: "cpu".into(),
                family,
                fixture_version: FIXTURE_VERSION,
                propagation: PropagationSettings::default(),
            },
            units: 100.0,
            elapsed_seconds: 2.0,
            batches: 3,
            measured_at_unix: 1,
            min_batch_rate: 40.0,
            max_batch_rate: 60.0,
            envelope: MeasurementEnvelope::from_probes(&probes),
            probes,
        }
    }

    fn scale_units(sample: &mut Calibration, factor: f64) {
        sample.units *= factor;
        sample.min_batch_rate *= factor;
        sample.max_batch_rate *= factor;
        for probe in &mut sample.probes {
            probe.units *= factor;
            probe.min_batch_rate *= factor;
            probe.max_batch_rate *= factor;
        }
    }

    #[test]
    fn persistence_roundtrip_retains_work_family_units() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let snapshot = CalibrationSnapshot {
            measurements: vec![
                measurement(WorkFamily::CoverageVertexGrid),
                measurement(WorkFamily::SiteCandidates),
            ],
            lidar_measurements: Vec::new(),
        };
        save_snapshot(&path, &snapshot).unwrap();
        let loaded = load_snapshot(&path).unwrap();
        assert_eq!(loaded.measurements.len(), 2);
        assert_eq!(loaded.measurements[0].units_per_second(), Some(50.0));
        assert_eq!(
            loaded.measurements[0].key.family,
            WorkFamily::CoverageVertexGrid
        );
        assert_eq!(
            loaded.measurements[1].key.family,
            WorkFamily::SiteCandidates
        );
    }

    #[test]
    fn invalid_samples_cannot_become_calibration() {
        for (units, seconds, batches) in [
            (0.0, 2.0, 1),
            (f64::NAN, 2.0, 1),
            (f64::INFINITY, 2.0, 1),
            (100.0, 0.0, 1),
            (100.0, f64::NAN, 1),
            (100.0, 2.0, 0),
        ] {
            let mut sample = measurement(WorkFamily::SiteCandidates);
            sample.units = units;
            sample.elapsed_seconds = seconds;
            sample.batches = batches;
            assert_eq!(sample.units_per_second(), None);
        }
    }

    #[test]
    fn stored_envelopes_must_match_all_three_actual_probes() {
        let original = measurement(WorkFamily::CoverageVertexGrid);
        assert_eq!(original.envelope.min_range_m, 3000.0);
        assert_eq!(original.envelope.max_range_m, 10_000.0);
        assert_eq!(original.envelope.min_resolution_m, Some(50.0));
        assert_eq!(original.envelope.max_resolution_m, Some(200.0));
        let mut wider = original.clone();
        wider.envelope.max_range_m = 30_000.0;
        assert!(wider.units_per_second().is_none());
        let mut missing = original.clone();
        missing.probes.pop();
        assert!(missing.units_per_second().is_none());
        let mut duplicate = original.clone();
        duplicate.probes[2].geometry = duplicate.probes[0].geometry;
        assert!(duplicate.units_per_second().is_none());
        let mut wrong_totals = original.clone();
        wrong_totals.units *= 2.0;
        assert!(wrong_totals.units_per_second().is_none());
        let mut invalid_probe = original.clone();
        invalid_probe.probes[1].min_batch_rate = f64::NAN;
        assert!(invalid_probe.units_per_second().is_none());
        let mut old = original;
        old.key.fixture_version = 1;
        old.probes.clear();
        assert!(old.units_per_second().is_none());
    }

    #[test]
    fn only_compatible_samples_are_activated_and_previous_builds_survive_new_runs() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        let mut previous = measurement(WorkFamily::SiteCandidates);
        previous.key.machine.build.push_str("-old-build");
        let mut previous_lidar = lidar_sample();
        previous_lidar.key.machine = previous.key.machine.clone();
        let mut wrong_machine = measurement(WorkFamily::CoverageVertexGrid);
        wrong_machine.key.machine.machine.push_str("-other-machine");
        let mut wrong_fixture = measurement(WorkFamily::CoverageRadialSweep);
        wrong_fixture.key.fixture_version += 1;
        save_snapshot(
            &path,
            &CalibrationSnapshot {
                measurements: vec![previous.clone(), wrong_machine, wrong_fixture],
                lidar_measurements: vec![previous_lidar],
            },
        )
        .unwrap();
        let (wake_tx, wake_rx) = mpsc::channel();
        let worker_path = path.clone();
        let mut service = PerformanceService::with_storage_path(
            Wake::new(move || {
                let _ = wake_tx.send(());
            }),
            move || worker_path,
        );
        wake_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(!service.poll());
        assert_eq!(service.snapshot().len(), 0);
        assert!(service.status.message.contains("Saved measurements (3)"));

        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        service
            .sender
            .send(Event::Completed {
                generation: 1,
                result: Ok(BenchmarkCompletion {
                    propagation: vec![measurement(WorkFamily::SiteCandidates)],
                    ..Default::default()
                }),
            })
            .unwrap();
        assert!(service.poll());
        service
            .flush_pending_save()
            .unwrap()
            .recv_timeout(Duration::from_secs(30))
            .unwrap();
        service.poll();
        assert!(service.status.message.contains("saved to disk"));

        let archive = load_snapshot(&path).unwrap();
        let loaded = archive.compatible_with(&MachineIdentity::current(), lidar::session_id());
        assert_eq!(loaded.measurements.len(), 1);
        assert!(loaded.lidar_measurements.is_empty());
        let recovered = archive.compatible_with(&previous.key.machine, lidar::session_id());
        assert_eq!(recovered.measurements.len(), 1);
        assert_eq!(recovered.lidar_measurements.len(), 1);
    }

    #[test]
    fn malformed_and_oversized_saved_calibration_are_bounded() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("calibration.json");
        std::fs::write(&path, b"{invalid").unwrap();
        assert!(load_snapshot(&path).is_err());
        std::fs::write(&path, vec![b' '; MAX_FILE_BYTES as usize + 1]).unwrap();
        assert!(load_snapshot(&path).is_err());
    }

    #[test]
    fn canceled_benchmark_exits_without_publishing_partial_measurements() {
        let (sender, _receiver) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(2));
        let result = benchmark_all(
            BenchmarkRequest {
                propagation: PropagationSettings::default(),
                gpu: None,
            },
            None,
            &generation,
            1,
            &sender,
            &Wake::noop(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn stale_startup_load_cannot_overwrite_newer_success() {
        let mut snapshot = CalibrationSnapshot::default();
        let mut newer = measurement(WorkFamily::SiteCandidates);
        scale_units(&mut newer, 2.0);
        newer.measured_at_unix = 10;
        snapshot.merge(vec![newer], true);
        snapshot.merge(vec![measurement(WorkFamily::SiteCandidates)], false);
        assert_eq!(snapshot.measurements[0].units_per_second(), Some(100.0));
    }

    #[test]
    fn a_fresh_success_replaces_old_calibration_after_a_clock_correction() {
        let mut snapshot = CalibrationSnapshot::default();
        let mut previous = measurement(WorkFamily::SiteCandidates);
        previous.measured_at_unix = 100;
        snapshot.merge(vec![previous], true);
        let mut fresh = measurement(WorkFamily::SiteCandidates);
        fresh.measured_at_unix = 90;
        scale_units(&mut fresh, 2.0);
        snapshot.merge(vec![fresh], true);
        assert_eq!(snapshot.measurements[0].units_per_second(), Some(100.0));
    }

    #[test]
    fn calibration_keys_keep_backend_model_build_and_work_family_separate() {
        let sample = measurement(WorkFamily::CoverageVertexGrid);
        let mut other = sample.key.clone();
        other.family = WorkFamily::SiteCandidates;
        assert_ne!(sample.key, other);
        other = sample.key.clone();
        other.backend = Backend::Gpu;
        assert_ne!(sample.key, other);
        other = sample.key.clone();
        other.propagation.itm.reliability_percent = 90.0;
        assert_ne!(sample.key, other);
        other = sample.key.clone();
        other.machine.build.push_str("-another-build");
        assert_ne!(sample.key, other);
        let json = serde_json::to_string(&sample).unwrap();
        let roundtrip: Calibration = serde_json::from_str(&json).unwrap();
        assert_eq!(sample.key, roundtrip.key);
    }

    #[test]
    fn canceled_completion_preserves_previous_success() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service
            .snapshot
            .merge(vec![measurement(WorkFamily::SiteCandidates)], true);
        service.active = Some(1);
        service.generation.store(1, Ordering::Relaxed);
        service.cancel();
        let mut replacement = measurement(WorkFamily::SiteCandidates);
        scale_units(&mut replacement, 10.0);
        sender
            .send(Event::Completed {
                generation: 1,
                result: Ok(BenchmarkCompletion {
                    propagation: vec![replacement],
                    ..Default::default()
                }),
            })
            .unwrap();
        service.poll();
        assert_eq!(
            service.snapshot.measurements[0].units_per_second(),
            Some(50.0)
        );
        assert!(!service.is_running());
    }

    #[test]
    fn site_estimates_do_not_consume_coverage_rates_or_incompatible_features() {
        let mut snapshot = CalibrationSnapshot::default();
        snapshot.merge(vec![measurement(WorkFamily::CoverageVertexGrid)], true);
        let propagation = PropagationSettings::default();
        let request = SiteEstimateRequest {
            backend: Backend::Cpu,
            candidates: 100,
            range_m: 5000.0,
            propagation: &propagation,
            compatible_features: true,
            gpu_identity: None,
        };
        assert!(snapshot.estimate_site(request).is_none());
        snapshot.merge(vec![measurement(WorkFamily::SiteCandidates)], true);
        let estimate = snapshot.estimate_site(request).unwrap();
        assert!(estimate.calibrated);
        assert_eq!(estimate.seconds, 2.0);
        assert!(estimate.lower_seconds < 2.0 && estimate.upper_seconds > 2.0);
        assert_eq!(
            snapshot
                .estimate_site(SiteEstimateRequest {
                    compatible_features: false,
                    ..request
                })
                .unwrap()
                .seconds,
            4.0
        );
        assert!(
            !snapshot
                .estimate_site(SiteEstimateRequest {
                    compatible_features: false,
                    ..request
                })
                .unwrap()
                .calibrated
        );
    }

    #[test]
    fn lidar_settings_affect_calibration_only_for_workloads_that_use_them() {
        let mut snapshot = CalibrationSnapshot::default();
        snapshot.merge(
            vec![
                measurement(WorkFamily::SiteCandidates),
                measurement(WorkFamily::CoverageVertexGrid),
            ],
            true,
        );
        let mut propagation = PropagationSettings::default();
        propagation.itm_dsm.link_corridors = true;
        propagation.itm_dsm.dsm_resolution_m = 0.9144;
        let estimate_site = |propagation: &PropagationSettings| {
            snapshot.estimate_site(SiteEstimateRequest {
                backend: Backend::Cpu,
                candidates: 100,
                range_m: 5000.0,
                propagation,
                compatible_features: true,
                gpu_identity: None,
            })
        };
        assert!(estimate_site(&propagation).is_some_and(|eta| eta.calibrated));

        let mut eta = CoverageEta::default();
        snapshot.calibrate_coverage(&mut eta);
        let key = CoverageTimingKey {
            algorithm: CoverageAlgorithm::VertexGrid,
            model: propagation.model.coverage_model(),
            clutter: false,
            measured_surface: false,
        };
        let mut work = crate::coverage_eta::CoverageWork::default();
        work.add_node(5000.0, 100.0, 10.0, key.algorithm);
        assert!(
            eta.estimate_calibrated(key, work, &propagation, 5000.0, 100.0)
                .unwrap()
                .1
        );
        // Site Finder does not apply the Coverage surface overlay to its terrain rays.
        propagation.itm_dsm.land_cover_blobs = true;
        assert!(estimate_site(&propagation).is_some_and(|eta| eta.calibrated));
        let surface_key = CoverageTimingKey {
            measured_surface: true,
            ..key
        };
        assert_eq!(
            eta.estimate_calibrated(surface_key, work, &propagation, 5000.0, 100.0),
            eta.estimate(surface_key, work),
        );
        propagation.itm_dsm.land_cover_blobs = false;
        propagation.itm.reliability_percent = 90.0;
        assert!(
            !eta.estimate_calibrated(key, work, &propagation, 5000.0, 100.0)
                .unwrap()
                .1
        );
    }

    #[test]
    fn site_estimates_cannot_claim_calibration_beyond_measured_probe_ranges() {
        let mut snapshot = CalibrationSnapshot::default();
        snapshot.merge(vec![measurement(WorkFamily::SiteCandidates)], true);
        let propagation = PropagationSettings::default();
        let estimate = snapshot.estimate_site(SiteEstimateRequest {
            backend: Backend::Cpu,
            candidates: 100,
            range_m: 15_000.0,
            propagation: &propagation,
            compatible_features: true,
            gpu_identity: None,
        });
        assert!(!estimate.is_some_and(|estimate| estimate.calibrated));
    }

    #[test]
    fn coverage_estimates_cannot_claim_calibration_beyond_measured_probe_ranges() {
        let mut snapshot = CalibrationSnapshot::default();
        snapshot.merge(vec![measurement(WorkFamily::CoverageVertexGrid)], true);
        let mut eta = CoverageEta::default();
        snapshot.calibrate_coverage(&mut eta);
        let propagation = PropagationSettings::default();
        let key = CoverageTimingKey {
            algorithm: CoverageAlgorithm::VertexGrid,
            model: PropagationModel::ItmLongleyRice,
            clutter: false,
            measured_surface: false,
        };
        let work = crate::coverage_eta::CoverageWork {
            nodes: 1,
            cells: 100.0,
            units: 100.0,
        };
        assert!(
            !eta.estimate_calibrated(key, work, &propagation, 15_000.0, 100.0)
                .unwrap()
                .1
        );
    }

    #[test]
    fn planning_bench_coverage_and_propagation() {
        let fixture = Fixture::new().unwrap();
        let propagation = PropagationSettings::default();
        let flag = Arc::new(AtomicU64::new(1));
        let geometry = probe_geometries(WorkFamily::CoverageVertexGrid)[1];
        for (name, algorithm) in [
            ("vertex", CoverageAlgorithm::VertexGrid),
            ("radial", CoverageAlgorithm::RadialSweep),
        ] {
            let (units, _) = planning_probe(name, 1, || {
                fixture
                    .coverage_batch(algorithm, geometry, &propagation, flag.clone(), 1)
                    .unwrap()
            });
            assert!(units > 0.);
        }
    }

    #[test]
    fn real_cpu_fixture_produces_coverage_and_site_results_without_downloads() {
        let fixture = Fixture::new().unwrap();
        assert_eq!(
            fixture
                .terrain
                .get_elevation_sample_cached_worker(43.5, -78.5)
                .source,
            crate::engine::terrain::ElevationSource::LocalDem
        );
        let propagation = PropagationSettings::default();
        let generation = Arc::new(AtomicU64::new(1));
        for algorithm in [
            CoverageAlgorithm::VertexGrid,
            CoverageAlgorithm::RadialSweep,
        ] {
            for geometry in probe_geometries(WorkFamily::CoverageVertexGrid) {
                let (units, elapsed) = fixture
                    .coverage_batch(algorithm, geometry, &propagation, generation.clone(), 1)
                    .unwrap();
                let mut expected = crate::coverage_eta::CoverageWork::default();
                expected.add_node(
                    geometry.range_m,
                    geometry.resolution_m.unwrap(),
                    10.0,
                    algorithm,
                );
                assert!((units - expected.units).abs() <= expected.units * 1e-9);
                assert!(elapsed > Duration::ZERO);
            }
        }
        let pool = fixture_pool(&propagation).unwrap();
        for geometry in probe_geometries(WorkFamily::SiteCandidates) {
            pool.install(|| fixture.site_batch(None, geometry.range_m))
                .unwrap();
        }
    }

    #[test]
    #[ignore = "Requires a working native GPU adapter; verifies real compute, not an ETA claim"]
    fn real_gpu_fixture_produces_a_complete_site_result() {
        let fixture = Fixture::new().unwrap();
        let gpu = GpuEngine::new().expect("No working GPU adapter");
        let pool = fixture_pool(&PropagationSettings::default()).unwrap();
        for geometry in probe_geometries(WorkFamily::SiteCandidates) {
            pool.install(|| fixture.site_batch(Some(&gpu), geometry.range_m))
                .unwrap();
        }
        assert!(!gpu.identity().is_empty());
    }

    #[test]
    #[ignore = "Runs the full desktop benchmark with local scratch data"]
    fn standard_benchmark_measures_representative_workloads() {
        let gpu = GpuEngine::new().map(Arc::new);
        let expect_gpu = gpu.is_some() && PropagationSettings::default().supports_gpu();
        let cache = tempfile::tempdir().unwrap();
        let (sender, _receiver) = mpsc::channel();
        let generation = Arc::new(AtomicU64::new(1));
        let started = Instant::now();
        let completion = benchmark_all(
            BenchmarkRequest {
                propagation: PropagationSettings::default(),
                gpu,
            },
            Some(cache.path().join("lidar")),
            &generation,
            1,
            &sender,
            &Wake::noop(),
        )
        .unwrap();
        let elapsed = started.elapsed();
        eprintln!(
            "Standard benchmark completed in {:.2}s; notes: {:?}",
            elapsed.as_secs_f64(),
            completion.notes
        );
        assert_eq!(
            completion
                .propagation
                .iter()
                .filter(|sample| sample.key.backend == Backend::Cpu)
                .count(),
            3
        );
        if expect_gpu {
            assert!(
                completion
                    .propagation
                    .iter()
                    .any(|sample| sample.key.backend == Backend::Gpu)
                    || completion
                        .notes
                        .iter()
                        .any(|note| note.contains("Site Finder GPU timing unavailable"))
            );
        }
        assert!(elapsed >= BENCHMARK_TARGET);
        for sample in &completion.propagation {
            let seconds = sample.representative_seconds().unwrap();
            assert!(sample.min_batch_rate > 0.0 && sample.max_batch_rate >= sample.min_batch_rate);
            assert!(sample.batches > 0);
            assert_eq!(sample.probes.len(), 3);
            assert_eq!(sample.envelope.min_range_m, 3000.0);
            assert_eq!(sample.envelope.max_range_m, 10_000.0);
            eprintln!(
                "{:?} {:?}: {seconds:.4}s per sample at 5 km; {}",
                sample.key.family,
                sample.key.backend,
                sample.envelope.label()
            );
        }
        let cache = cache.path().join("lidar");
        let score = lidar::desktop_score(
            &completion.lidar,
            lidar::storage_identity(&cache).as_deref(),
        );
        eprintln!("LiDAR tile CPU median: {score:?} seconds");
        assert!(
            score.is_some()
                || completion
                    .notes
                    .iter()
                    .any(|note| note.starts_with("LiDAR tile timing"))
        );
        assert!(std::fs::read_dir(cache).unwrap().next().is_none());
    }
    #[test]
    fn prepared_lidar_rows_accept_only_current_snapshot_revision() {
        let (sender, receiver) = mpsc::channel();
        let mut service = PerformanceService::without_storage(receiver);
        service.snapshot_revision = 12;
        let row = |title: &str| lidar::DisplayRow {
            title: title.into(),
            summary: String::new(),
            reason: String::new(),
            details: String::new(),
        };
        sender
            .send(Event::LidarDisplay {
                revision: 11,
                rows: vec![row("stale")],
                score: Some(1.0),
            })
            .unwrap();
        sender
            .send(Event::LidarDisplay {
                revision: 12,
                rows: vec![row("current")],
                score: Some(2.0),
            })
            .unwrap();
        service.poll();
        assert_eq!(service.lidar_rows()[0].title, "current");
        assert_eq!(service.lidar_score(), Some(2.0));
        sender
            .send(Event::LidarDisplay {
                revision: 11,
                rows: vec![row("late stale")],
                score: None,
            })
            .unwrap();
        service.poll();
        assert_eq!(service.lidar_rows()[0].title, "current");
        assert_eq!(service.lidar_score(), Some(2.0));
    }
}
