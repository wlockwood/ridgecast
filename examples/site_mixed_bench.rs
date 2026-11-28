//! Offline Fast v1 compute-stage benchmark. Includes packing, dynamic scheduling,
//! f32 CPU approximation and GPU submit/readback. Excludes terrain/clutter loading,
//! origin sampling, candidate scoring, publication, adapter initialization and UI.
//! Run `cargo run --release --example site_mixed_bench -- 32 5`.

pub use ridgecast::engine;
#[allow(dead_code)]
#[path = "../src/engine/site_fast.rs"]
mod site_fast;

use engine::gpu::{GpuEngine, ProfileParams};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

fn main() {
    let args: Vec<_> = std::env::args().collect();
    let sites = args
        .get(1)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(32)
        .max(1);
    let trials = args
        .get(2)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(5)
        .max(1);
    // Samples per ray. Each packed ray is [step_m, point_count, elevations (cap), clutter (cap)],
    // the f32 layout `calculate_radial` and the GPU shader both read.
    let cap = 64;
    let params = ProfileParams {
        freq_mhz: 915.0,
        tx_height_m: 10.0,
        rx_height_m: 2.0,
        step_m: 0.0,
        points_per_profile: cap as u32,
        num_profiles: 0,
        _padding: [0; 2],
    };
    let mut flat = Vec::with_capacity(sites * 360 * (2 * cap + 2));
    for site in 0..sites {
        for ray in 0..360 {
            // 125 m sample spacing, every slot populated.
            flat.extend([125.0, cap as f32]);
            flat.extend((0..cap).map(|point| {
                120.0
                    + (point as f32 * 0.27 + ray as f32 * 0.04).sin() * 60.0
                    + if point == (site % 40) + 10 { 80.0 } else { 0.0 }
            }));
            flat.extend((0..cap).map(|point| if point % 7 == 0 { 15.0 } else { 0.0 }));
        }
    }
    let per_site = 360 * (2 * cap + 2);
    let per_site_output = 360 * (cap - 1);
    // Whole-input CPU result; every GPU and fallback batch is compared against its slice.
    let cpu_reference = site_fast::calculate_radial(params, &flat, None).unwrap();
    let adapters: Vec<_> = GpuEngine::hardware_adapters()
        .into_iter()
        .filter_map(|(name, gpu)| match gpu {
            Some(gpu) => Some((name, gpu)),
            None => {
                eprintln!("Initialization unavailable: {name}");
                None
            }
        })
        .collect();
    println!(
        "Synthetic Fast v1 compute stage only; sites={sites}, rays/site=360, points/ray=64, trials={trials}, frozen_input_bytes={}",
        flat.len() * 4
    );
    for (index, (name, gpu)) in adapters.iter().enumerate() {
        println!("GPU {index}: {name}");
        let shader = gpu
            .try_calculate_propagation_radial(params, &flat[..per_site])
            .unwrap();
        let delta = shader
            .iter()
            .zip(&cpu_reference[..per_site_output])
            .map(|(a, b)| (a - b).abs())
            .fold(0.0_f32, f32::max);
        assert!(delta < 0.01, "GPU {index} loss mismatch {delta}");
        println!("GPU {index} qualification max_abs_db={delta:.6}");
    }
    let max_workers = std::thread::available_parallelism().map_or(1, usize::from);
    let mut budgets = vec![1, 4, 8, 16, 32, max_workers];
    budgets.sort_unstable();
    budgets.dedup();
    println!(
        "workers,devices,median_ms,min_ms,max_ms,last_trial_cpu_sites,last_trial_gpu_sites,last_trial_fallback_sites,max_abs_db"
    );
    for workers in budgets {
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(workers)
            .build()
            .unwrap();
        let mut selections = vec![(true, Vec::new())];
        selections.extend(
            (0..adapters.len()).flat_map(|index| [(false, vec![index]), (true, vec![index])]),
        );
        if adapters.len() > 1 {
            selections.extend([false, true].map(|cpu| (cpu, (0..adapters.len()).collect())));
        }
        for (with_cpu, selection) in selections {
            // Generation token for `run_batches`; it is never superseded, so nothing is discarded.
            let cancel = AtomicU64::new(1);
            // Sites claimed per batch by each lane: lane 0 is the CPU (1 site) when enabled,
            // then one 8-site lane per selected device.
            let sizes: Vec<_> = with_cpu
                .then_some(1)
                .into_iter()
                .chain(std::iter::repeat_n(8, selection.len()))
                .collect();
            let mut timings = Vec::new();
            let mut last_cpu = 0;
            let mut last_gpu = 0;
            let mut last_fallback = 0;
            let mut max_delta = 0.0_f32;
            // First trial warms buffers and scheduler; timings include five further trials by default.
            for trial in 0..=trials {
                let cpu_count = AtomicUsize::new(0);
                let gpu_count = AtomicUsize::new(0);
                let fallback_count = AtomicUsize::new(0);
                let start = Instant::now();
                let complete = site_fast::run_batches(
                    sites,
                    &sizes,
                    &cancel,
                    1,
                    |lane, range| {
                        let packed = flat[range.start * per_site..range.end * per_site].to_vec();
                        let cpu = || {
                            pool.install(|| {
                                site_fast::calculate_radial(params, &packed, None).unwrap()
                            })
                        };
                        let losses = if with_cpu && lane == 0 {
                            cpu_count.fetch_add(range.len(), Ordering::Relaxed);
                            cpu()
                        } else {
                            site_fast::retry_fast_batch(
                                || {
                                    let result = site_fast::try_backend(|| {
                                        adapters[selection[lane - usize::from(with_cpu)]]
                                            .1
                                            .try_calculate_propagation_radial(params, &packed)
                                    });
                                    if result.is_some() {
                                        gpu_count.fetch_add(range.len(), Ordering::Relaxed);
                                    }
                                    result
                                },
                                || {
                                    fallback_count.fetch_add(range.len(), Ordering::Relaxed);
                                    cpu()
                                },
                            )
                        };
                        Some((range, losses))
                    },
                    |(range, losses)| {
                        let expected = &cpu_reference
                            [range.start * per_site_output..range.end * per_site_output];
                        assert_eq!(losses.len(), expected.len());
                        max_delta = max_delta.max(
                            losses
                                .iter()
                                .zip(expected)
                                .map(|(a, b)| (a - b).abs())
                                .fold(0.0_f32, f32::max),
                        );
                    },
                );
                assert!(complete);
                // 0.01 dB: the f32 CPU and shader models agree to rounding, not bit-exactly.
                assert!(max_delta < 0.01);
                if trial > 0 {
                    let elapsed = start.elapsed().as_secs_f64() * 1000.0;
                    timings.push(elapsed);
                    println!(
                        "TRIAL workers={workers} cpu_lane={with_cpu} gpu_indices={selection:?} trial={trial} elapsed_ms={elapsed:.3} cpu_sites={} gpu_sites={} fallback_sites={}",
                        cpu_count.load(Ordering::Relaxed),
                        gpu_count.load(Ordering::Relaxed),
                        fallback_count.load(Ordering::Relaxed)
                    );
                }
                last_cpu = cpu_count.load(Ordering::Relaxed);
                last_gpu = gpu_count.load(Ordering::Relaxed);
                last_fallback = fallback_count.load(Ordering::Relaxed);
                assert_eq!(last_cpu + last_gpu + last_fallback, sites);
            }
            timings.sort_by(f64::total_cmp);
            let devices = if selection.is_empty() {
                "CPU".into()
            } else {
                format!("{}{:?}", if with_cpu { "CPU+" } else { "GPUs" }, selection)
            };
            println!(
                "{workers},\"{devices}\",{:.3},{:.3},{:.3},{last_cpu},{last_gpu},{last_fallback},{max_delta:.6}",
                timings[timings.len() / 2],
                timings[0],
                timings[timings.len() - 1]
            );
        }
    }
}
