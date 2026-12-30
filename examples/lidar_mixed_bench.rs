//! Scratch-only CPU + individual GPU + all physical GPU cohort experiment.
use ridgecast::{
    engine::gpu::GpuEngine,
    performance::{
        MachineIdentity,
        lidar::{
            self,
            mixed::{MixedRequest, benchmark_mixed},
        },
    },
};
use std::{
    path::PathBuf,
    sync::{Arc, atomic::AtomicBool},
    time::{Duration, Instant},
};

/// Next argument as the value of `flag`, or an error naming the flag.
fn value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    args.next()
        .ok_or_else(|| format!("Missing value for {flag}"))
}
/// Parses flags, discovers hardware GPUs, runs the mixed CPU/GPU cohort benchmark and prints
/// a JSON report to stdout (progress goes to stderr). Never writes application calibration.
fn run() -> Result<(), String> {
    let mut cache = None;
    let mut workers = vec![1, 8, 32];
    let mut side = 1024;
    let mut dense = false;
    let mut jobs = 6;
    let mut trials = 5;
    let mut budget = 600_u64;
    let mut cpu_only = false;
    let mut selectors = Vec::new();
    let mut args = std::env::args().skip(1);
    while let Some(flag) = args.next() {
        match flag.as_str() {
            "--help" | "-h" => {
                println!(
                    "cargo run --release --example lidar_mixed_bench -- --cache-directory PATH [--workers 1,8,32] [--side 256|1024|2048] [--dense] [--jobs 6..128] [--trials 5..15] [--budget-seconds 600] [--adapter SUBSTRING (repeatable) | --cpu-only]\nDefaults to all physical hardware GPUs on one backend. Matches CPU concurrency and checks all production cache planes. JSON stdout; progress stderr. Results never alter application calibration."
                );
                return Ok(());
            }
            "--cache-directory" => cache = Some(PathBuf::from(value(&mut args, &flag)?)),
            "--workers" => {
                workers = value(&mut args, &flag)?
                    .split(',')
                    .map(|n| n.parse().map_err(|_| "Invalid worker count.".to_string()))
                    .collect::<Result<_, _>>()?
            }
            "--side" => {
                side = value(&mut args, &flag)?
                    .parse()
                    .map_err(|_| "Invalid side.".to_string())?
            }
            "--jobs" => {
                jobs = value(&mut args, &flag)?
                    .parse()
                    .map_err(|_| "Invalid jobs.".to_string())?
            }
            "--trials" => {
                trials = value(&mut args, &flag)?
                    .parse()
                    .map_err(|_| "Invalid trials.".to_string())?
            }
            "--budget-seconds" => {
                budget = value(&mut args, &flag)?
                    .parse()
                    .map_err(|_| "Invalid budget.".to_string())?
            }
            "--dense" => dense = true,
            "--cpu-only" => cpu_only = true,
            "--adapter" => selectors.push(value(&mut args, &flag)?.to_lowercase()),
            _ => return Err(format!("Unknown argument: {flag}")),
        }
    }
    if cpu_only && !selectors.is_empty() {
        return Err("Choose --cpu-only or adapter selectors.".into());
    }
    let cache_path =
        cache.ok_or("Pass --cache-directory with the active cache filesystem path.")?;
    eprintln!(
        "Initializing physical hardware adapters without changing the application's selected GPU..."
    );
    let started = Instant::now();
    let discovered = if cpu_only {
        Vec::new()
    } else {
        GpuEngine::hardware_adapters()
    };
    let adapter_initialization_seconds = started.elapsed().as_secs_f64();
    for selector in &selectors {
        if !discovered
            .iter()
            .any(|(identity, _)| identity.to_lowercase().contains(selector))
        {
            return Err(format!("No physical hardware adapter matched {selector}."));
        }
    }
    let mut unavailable = Vec::new();
    let mut adapters = Vec::new();
    for (identity, gpu) in discovered {
        if !selectors.is_empty()
            && !selectors
                .iter()
                .any(|selector| identity.to_lowercase().contains(selector))
        {
            continue;
        }
        match gpu {
            Some(gpu) => {
                eprintln!("Selected {}", gpu.identity());
                adapters.push(Arc::new(gpu));
            }
            None => unavailable.push(identity),
        }
    }
    if !cpu_only && adapters.is_empty() {
        return Err(
            "No usable hardware GPU; use --cpu-only for an explicit CPU diagnostic.".into(),
        );
    }
    // Captured after adapter discovery; `requested_workers` is kept because `benchmark_mixed`
    // takes ownership of the list.
    let machine = MachineIdentity::current();
    let requested_workers = workers.clone();
    let report = benchmark_mixed(
        MixedRequest {
            cache_path: cache_path.clone(),
            adapters,
            workers,
            side,
            dense,
            jobs,
            trials,
            budget: Duration::from_secs(budget),
        },
        &AtomicBool::new(false),
        &mut |message| eprintln!("{message}"),
    )?;
    let output = serde_json::json!({
        "machine": machine, "compiler_version": lidar::COMPILER_VERSION, "fixture_version": lidar::FIXTURE_VERSION,
        "build": ridgecast_engine::version::GIT_HASH, "requested_workers": requested_workers,
        "storage_identity": lidar::storage_identity(&cache_path), "adapter_initialization_seconds": adapter_initialization_seconds,
        "unavailable_adapters": unavailable, "report": report,
        "limits": "Scratch-only diagnostic. All selected hardware GPUs exposed by one backend; cross-backend physical-card matching is not implemented. Same shared CPU pool and bounded memory for CPU and GPU lanes. Full publish/reload parity. Rotated observation order. First observations are not cold-cache measurements. Stages overlap; do not sum them. Windows process CPU and I/O counters include file/device traffic; they are not GPU utilization or physical disk I/O. Missing counters on other operating systems are null. No production calibration changes."
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&output).map_err(|e| e.to_string())?
    );
    Ok(())
}
fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
