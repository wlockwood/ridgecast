//! Production LiDAR compiler qualification; no desktop window or downloads.
use ridgecast::engine::gpu::GpuEngine;
use ridgecast::performance::{BenchmarkMode, MachineIdentity, lidar};
use std::path::PathBuf;
use std::sync::{Arc, atomic::AtomicBool};
use std::time::{Duration, Instant};

/// Validated command-line options for the qualification run.
struct Options {
    cache: PathBuf,
    adapter: String,
    workers: usize,
    mode: BenchmarkMode,
    gpu: bool,
    budget: Duration,
}
/// Next argument as the value of `flag`, or an error naming the flag.
fn value(arguments: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    arguments
        .next()
        .ok_or_else(|| format!("Missing value for {flag}"))
}
/// Parses the command line. `Ok(None)` means help was printed and nothing should run.
fn options() -> Result<Option<Options>, String> {
    let mut arguments = std::env::args().skip(1);
    let mut cache = None;
    let mut adapter = String::new();
    let mut workers = std::thread::available_parallelism()
        .map_or(1, usize::from)
        .min(64);
    let mut mode = BenchmarkMode::Quick;
    let mut gpu = false;
    let mut cpu_only = false;
    let mut budget = None;
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--help" | "-h" => {
                println!(
                    "cargo run --release --example lidar_surface_bench -- --cache-directory PATH [--gpu --adapter SUBSTRING | --cpu-only] [--workers 1..64] [--extended] [--budget-seconds 1..120]\nWrites only bounded scratch files on the selected filesystem. JSON goes to stdout; progress goes to stderr. Partial classes are explicitly unavailable."
                );
                return Ok(None);
            }
            "--cache-directory" => cache = Some(PathBuf::from(value(&mut arguments, &argument)?)),
            "--adapter" => adapter = value(&mut arguments, &argument)?,
            "--workers" => {
                workers = value(&mut arguments, &argument)?
                    .parse()
                    .map_err(|_| "Invalid worker count.".to_string())?
            }
            "--gpu" => gpu = true,
            "--cpu-only" => cpu_only = true,
            "--extended" => mode = BenchmarkMode::Extended,
            "--budget-seconds" => {
                budget = Some(
                    value(&mut arguments, &argument)?
                        .parse::<u64>()
                        .map_err(|_| "Invalid budget.".to_string())?,
                )
            }
            _ => return Err(format!("Unknown argument: {argument}")),
        }
    }
    if !(1..=64).contains(&workers) {
        return Err("Workers must be between 1 and 64.".into());
    }
    if cpu_only && gpu {
        return Err("Choose --cpu-only or --gpu.".into());
    }
    if !adapter.is_empty() && !gpu {
        return Err("--adapter requires --gpu.".into());
    }
    let budget = Duration::from_secs(budget.unwrap_or(mode.budget().as_secs()));
    if budget.is_zero() || budget > mode.budget() {
        return Err(
            "Budget must be positive and no greater than the selected mode's 30/120 seconds."
                .into(),
        );
    }
    Ok(Some(Options {
        cache: cache.ok_or_else(|| {
            "Pass --cache-directory with the active cache filesystem path.".to_string()
        })?,
        adapter,
        workers,
        mode,
        gpu,
        budget,
    }))
}
/// Runs the production LiDAR compiler benchmark and prints a JSON report to stdout.
fn run() -> Result<(), String> {
    let Some(options) = options()? else {
        return Ok(());
    };
    eprintln!("Capturing machine identity and initializing the selected adapter...");
    let initialization = Instant::now();
    let machine = MachineIdentity::current();
    let workers = options.workers.min(machine.workers).clamp(1, 64);
    let gpu = if options.gpu {
        Some(Arc::new(
            if options.adapter.is_empty() {
                GpuEngine::new()
            } else {
                GpuEngine::new_for_adapter(&options.adapter)
            }
            .ok_or_else(|| {
                "Selected hardware GPU is unavailable; no GPU success is claimed.".to_string()
            })?,
        ))
    } else {
        None
    };
    let initialization_seconds = initialization.elapsed().as_secs_f64();
    eprintln!(
        "Initialization completed in {initialization_seconds:.3}s; preparing local fixture setup."
    );
    std::fs::create_dir_all(&options.cache).map_err(|e| e.to_string())?;
    let storage = lidar::storage_identity(&options.cache);
    let started = Instant::now();
    let records = lidar::run_lidar_benchmark(
        lidar::LidarBenchmarkRequest {
            mode: options.mode,
            budget: options.budget,
            machine: machine.clone(),
            gpu: gpu.clone(),
            cache_path: options.cache.clone(),
            storage_identity: storage.clone(),
            measure_cpu: true,
            measure_gpu: options.gpu,
            available_workers: workers,
        },
        &AtomicBool::new(false),
        &|| false,
        &mut |message, fraction| eprintln!("{:3.0}% {message}", fraction * 100.0),
    )?;
    // Report every expected (side, density, workers, jobs) cell that lacks five complete warm
    // trials, rather than silently omitting it; with `--gpu`, five GPU-paired trials too.
    let mut unavailable = Vec::new();
    for side in [256, 1024, 2048] {
        for dense in [false, true] {
            for worker in lidar::worker_counts(options.mode, workers) {
                for jobs in [1, 6] {
                    let sample = records.iter().find(|record| {
                        record.key.warm
                            && record.key.side == side
                            && record.key.dense == dense
                            && record.key.workers == worker
                            && record.key.cohort_jobs == jobs
                    });
                    let paired = sample.map_or(0, |record| {
                        record
                            .trials
                            .iter()
                            .filter(|trial| trial.gpu_wall_seconds.is_some())
                            .count()
                    });
                    if sample.is_none_or(|record| record.trials.len() < 5)
                        || options.gpu && paired < 5
                    {
                        unavailable.push(serde_json::json!({"side":side,"dense":dense,"workers":worker,"cohort_jobs":jobs,"paired_trials":paired,"reason":"No five complete samples within the budget, or GPU unavailable"}));
                    }
                }
            }
        }
    }
    let report = serde_json::json!({"initialization_seconds":initialization_seconds,"publication_layout":"obstruction, decimated ground, density, support, manifest, atomic publication, reload and isolated index", "compiler_version":lidar::COMPILER_VERSION,"fixture_version":lidar::FIXTURE_VERSION,"machine":machine,"adapter":gpu.as_ref().map(|gpu|gpu.identity()),"requested_workers":options.workers,"captured_workers":workers,"storage_identity":storage,"budget_seconds":options.budget.as_secs_f64(),"elapsed_seconds":started.elapsed().as_secs_f64(),"records":records,"unavailable":unavailable,"limits":"Generated compressed fixtures; full production surface/support artifacts and readers; warm or unknown OS cache. No physical cold-disk or saturation claim. CLI timings do not write application calibration."});
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
