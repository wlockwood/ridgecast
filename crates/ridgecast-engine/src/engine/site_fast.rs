//! Versioned f32 radial approximation and dynamic candidate allocation.

use crate::engine::gpu::ProfileParams;
use rayon::prelude::*;
use std::ops::Range;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

/// True while the job's cancel flag still equals the `version` it started with; a newer
/// scan bumps the flag, which cancels this one. `None` means uncancellable.
fn current(cancel: Option<(&AtomicU64, u64)>) -> bool {
    cancel.is_none_or(|(flag, version)| flag.load(Ordering::Relaxed) == version)
}

/// Grade decisions near a shader rounding boundary use canonical CPU f32 loss.
/// Ordinary samples retain GPU loss and do not invoke the lazy CPU evaluator.
pub(crate) fn stabilize_grade_loss(
    loss: f32,
    snr: f64,
    thresholds: [f64; 3],
    canonical: impl FnOnce() -> Option<f32>,
) -> Option<f32> {
    if thresholds
        .iter()
        .any(|threshold| (snr - threshold).abs() <= 0.02)
    {
        canonical()
    } else {
        Some(loss)
    }
}

// Via log2 to mirror the shader, which has no native log10.
fn log10(x: f32) -> f32 {
    x.log2() * std::f32::consts::LOG10_2
}

/// Single knife-edge diffraction loss in dB for Fresnel-Kirchhoff parameter `nu`
/// (the ITU-R P.526 approximation; zero below -0.78).
fn knife_edge(nu: f32) -> f32 {
    if nu <= -0.78 {
        return 0.0;
    }
    let t = nu - 0.1;
    6.9 + 20.0 * log10((t * t + 1.0).sqrt() + t)
}

/// Finds the profile sample strictly between indices `a` and `b` with the largest diffraction
/// parameter over the chord from `elev_a` to `elev_b` (absolute elevations of the endpoints,
/// antenna heights included). Returns `(nu, index)`; `(-1000, a)` when nothing lies between.
/// Earth bulge uses an effective radius of about 8,493 km (4/3 Earth), matching the shader.
fn max_nu(
    profile: &[f32],
    a: usize,
    b: usize,
    elev_a: f32,
    elev_b: f32,
    step: f32,
    lambda: f32,
) -> (f32, usize) {
    let mut max = (-1000.0, a);
    let total = (b - a) as f32 * step;
    for (i, elevation) in profile.iter().enumerate().take(b).skip(a + 1) {
        let d1 = (i - a) as f32 * step;
        let d2 = (b - i) as f32 * step;
        let bulge = d1 * d2 / (2.0 * 8_493_000.0);
        let chord = elev_a + (elev_b - elev_a) * (d1 / total);
        let h = elevation + bulge - chord;
        let nu = h * ((2.0 * total) / (lambda * d1 * d2)).sqrt();
        if nu > max.0 {
            max = (nu, i);
        }
    }
    max
}

/// CPU implementation of `radial_main` in propagation.wgsl. Inputs, arithmetic,
/// endpoint clutter subtraction and output ordering match the shader's f32 ABI.
/// This model never enters the captured full propagation evaluator.
///
/// `flat` is a sequence of rays, each `[step_m, n, profile[cap], clutter[cap]]` (so a stride
/// of `2 * cap + 2`), where `n` is the valid sample count. Each ray yields `cap - 1` losses in
/// dB for distances `step * 1..cap`; samples at or beyond `n` are padded with 0. Returns `None`
/// for malformed input or when cancelled, never a partial result. Runs rays on rayon.
pub fn calculate_radial(
    params: ProfileParams,
    flat: &[f32],
    cancel: Option<(&AtomicU64, u64)>,
) -> Option<Vec<f32>> {
    let cap = params.points_per_profile as usize;
    let stride = cap.checked_mul(2)?.checked_add(2)?;
    if cap < 2
        || !flat.len().is_multiple_of(stride)
        || ![params.freq_mhz, params.tx_height_m, params.rx_height_m]
            .iter()
            .all(|v| v.is_finite() && *v > 0.0)
        || !current(cancel)
    {
        return None;
    }
    let rays: Option<Vec<Vec<f32>>> = flat
        .par_chunks(stride)
        .map(|ray| {
            let step = ray[0];
            let n = ray[1] as usize;
            if !step.is_finite()
                || step <= 0.0
                || n < 2
                || n > cap
                || ray[1] != n as f32
                || !ray.iter().all(|v| v.is_finite())
            {
                return None;
            }
            let profile = &ray[2..2 + cap];
            let clutter = &ray[2 + cap..];
            let tx = profile[0] - clutter[0] + params.tx_height_m;
            let lambda = 299_792_458.0 / (params.freq_mhz * 1_000_000.0);
            let mut losses = Vec::with_capacity(cap - 1);
            for last in 1..cap {
                if !current(cancel) {
                    return None;
                }
                if last >= n {
                    losses.push(0.0);
                    continue;
                }
                let rx = profile[last] - clutter[last] + params.rx_height_m;
                let (nu, p) = max_nu(profile, 0, last, tx, rx, step, lambda);
                let mut diffraction = 0.0;
                if nu > -0.78 {
                    diffraction = knife_edge(nu);
                    if nu > 0.0 {
                        let left = max_nu(profile, 0, p, tx, profile[p], step, lambda);
                        let right = max_nu(profile, p, last, profile[p], rx, step, lambda);
                        diffraction = diffraction + knife_edge(left.0) + knife_edge(right.0);
                    }
                }
                let mean = profile[..=last].iter().copied().sum::<f32>() / (last + 1) as f32;
                // Effective heights over the mean terrain for the two-ray plane-earth floor,
                // never below the antenna height (or 1 m).
                let h1 = (tx - mean).max(params.tx_height_m.max(1.0));
                let h2 = (rx - mean).max(params.rx_height_m.max(1.0));
                let distance = last as f32 * step;
                let fspl = 20.0 * log10(distance / 1000.0) + 20.0 * log10(params.freq_mhz) + 32.44;
                let plane = 40.0 * log10(distance) - 20.0 * log10(h1) - 20.0 * log10(h2);
                losses.push(fspl + (plane - fspl).max(0.0).max(diffraction));
            }
            Some(losses)
        })
        .collect();
    current(cancel)
        .then_some(rays?)
        .map(|rays| rays.into_iter().flatten().collect())
}

/// Retry a failed approximate device batch with the identical approximate CPU
/// model. The batch's already sampled inputs are retained by the caller.
pub fn retry_fast_batch<T>(device: impl FnOnce() -> Option<T>, cpu: impl FnOnce() -> T) -> T {
    device().unwrap_or_else(cpu)
}

/// Runs `operation`, converting a panic into `None`. Only for backends owned by the caller,
/// because unwinding may leave their internal state inconsistent.
/// Isolates a privately owned compute backend's validation/initialization panic.
/// The caller discards that backend and retains the selected approximate model.
pub fn try_backend<T>(operation: impl FnOnce() -> Option<T>) -> Option<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation))
        .ok()
        .flatten()
}

/// One bounded CPU lane plus independent device lanes dynamically claim unique
/// candidate ranges. The owner alone publishes completed batches. Results from
/// a superseded generation are discarded, including in-flight device readbacks.
///
/// `batch_sizes` has one entry per lane; `evaluate(lane, range)` runs on that lane's thread and
/// returns `None` (or panics) on failure. Returns true only if every batch evaluated and
/// published and the scan was not superseded; a failed batch does not stop the others.
pub fn run_batches<T: Send>(
    count: usize,
    batch_sizes: &[usize],
    cancel: &AtomicU64,
    version: u64,
    evaluate: impl Fn(usize, Range<usize>) -> Option<T> + Sync,
    mut publish: impl FnMut(T),
) -> bool {
    let next = AtomicUsize::new(0);
    let mut complete = true;
    std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::sync_channel(batch_sizes.len().max(1));
        for (lane, &size) in batch_sizes.iter().enumerate() {
            let sender = sender.clone();
            let evaluate = &evaluate;
            let next = &next;
            scope.spawn(move || {
                while current(Some((cancel, version))) {
                    let start = next.fetch_add(size.max(1), Ordering::Relaxed);
                    if start >= count {
                        break;
                    }
                    let result =
                        try_backend(|| evaluate(lane, start..count.min(start + size.max(1))));
                    if !current(Some((cancel, version))) {
                        break;
                    }
                    if sender.send(result).is_err() {
                        break;
                    }
                }
            });
        }
        drop(sender);
        for batch in receiver {
            if !current(Some((cancel, version))) {
                complete = false;
                continue;
            }
            if let Some(batch) = batch {
                publish(batch);
            } else {
                complete = false;
            }
        }
    });
    complete && current(Some((cancel, version)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::gpu::ProfileParams;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

    fn params(cap: usize) -> ProfileParams {
        ProfileParams {
            freq_mhz: 915.0,
            tx_height_m: 10.0,
            rx_height_m: 2.0,
            step_m: 0.0,
            points_per_profile: cap as u32,
            num_profiles: 0,
            _padding: [0; 2],
        }
    }

    #[test]
    fn radial_open_ground_has_two_ray_floor_and_clutter_endpoint_subtraction() {
        let p = params(4);
        let flat = [1000.0, 4.0, 20.0, 0.0, 0.0, 20.0, 20.0, 0.0, 0.0, 20.0];
        let losses = calculate_radial(p, &flat, None).unwrap();
        let expected = 40.0 * 3000.0_f32.log10() - 20.0 * 10.0_f32.log10() - 20.0 * 2.0_f32.log10();
        assert!((losses[2] - expected).abs() < 0.001);
    }

    #[test]
    fn panicking_backend_preserves_approximate_cpu_retry() {
        let calls = AtomicUsize::new(0);
        let result = retry_fast_batch(
            || try_backend(|| panic!("Injected private device failure")),
            || {
                calls.fetch_add(1, Ordering::Relaxed);
                calculate_radial(params(2), &[10.0, 2.0, 0.0, 0.0, 0.0, 0.0], None).unwrap()
            },
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(result.len(), 1);
        assert!(result[0].is_finite());
    }

    #[test]
    fn slow_early_batch_does_not_block_other_completed_publication() {
        let cancel = AtomicU64::new(1);
        let release = std::sync::atomic::AtomicBool::new(false);
        let mut published = Vec::new();
        assert!(run_batches(
            10,
            &[1, 1],
            &cancel,
            1,
            |_, range| {
                if range.start == 0 {
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !release.load(Ordering::Relaxed) {
                        assert!(
                            std::time::Instant::now() < deadline,
                            "Completed later candidate was blocked behind the first range"
                        );
                        std::thread::yield_now();
                    }
                }
                Some(range.start)
            },
            |index| {
                if index != 0 {
                    release.store(true, Ordering::Relaxed);
                }
                published.push(index);
            }
        ));
        assert_ne!(published[0], 0);
        published.sort_unstable();
        assert_eq!(published, (0..10).collect::<Vec<_>>());
    }

    #[test]
    fn panicking_lane_preserves_other_completed_candidates_and_reports_failure() {
        let cancel = AtomicU64::new(1);
        let mut published = Vec::new();
        assert!(!run_batches(
            10,
            &[1, 1],
            &cancel,
            1,
            |_, range| {
                if range.start == 0 {
                    panic!("Injected lane evaluation failure");
                }
                Some(range.start)
            },
            |index| published.push(index)
        ));
        published.sort_unstable();
        assert_eq!(published, (1..10).collect::<Vec<_>>());
    }

    #[test]
    fn cancelled_radial_does_not_publish_partial_losses() {
        let cancel = AtomicU64::new(2);
        assert!(
            calculate_radial(
                params(2),
                &[10.0, 2.0, 0.0, 0.0, 0.0, 0.0],
                Some((&cancel, 1))
            )
            .is_none()
        );
    }

    #[test]
    fn failed_device_retries_same_batch_once_and_every_candidate_publishes_once() {
        let cancel = AtomicU64::new(1);
        let calls = AtomicUsize::new(0);
        let fallback_calls = AtomicUsize::new(0);
        let mut published = Vec::new();
        run_batches(
            103,
            &[1, 8, 13],
            &cancel,
            1,
            |lane, range| {
                let evaluated = retry_fast_batch(
                    || {
                        calls.fetch_add(1, Ordering::Relaxed);
                        None::<Vec<usize>>
                    },
                    || {
                        fallback_calls.fetch_add(1, Ordering::Relaxed);
                        range.clone().collect()
                    },
                );
                assert!(lane < 3);
                Some(evaluated)
            },
            |batch| published.extend(batch),
        );
        published.sort_unstable();
        assert_eq!(published, (0..103).collect::<Vec<_>>());
        assert_eq!(
            calls.load(Ordering::Relaxed),
            fallback_calls.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn cancellation_stops_queue_publication_and_claims() {
        let cancel = AtomicU64::new(1);
        let calls = AtomicUsize::new(0);
        let mut published = Vec::new();
        run_batches(
            103,
            &[3],
            &cancel,
            1,
            |_, range| {
                calls.fetch_add(1, Ordering::Relaxed);
                cancel.store(2, Ordering::Relaxed);
                Some(range.collect::<Vec<_>>())
            },
            |batch| published.extend(batch),
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert!(published.is_empty());
    }

    #[test]
    fn physical_gpu_radial_matches_f32_cpu_over_varied_profiles() {
        let _hardware = crate::engine::gpu::hardware_test_guard();
        let adapters = crate::engine::gpu::GpuEngine::hardware_adapters();
        if adapters.is_empty() {
            eprintln!("No physical GPU available; shader parity unqualified");
            return;
        }
        let cap = 64;
        let mut flat = Vec::new();
        for shape in 0..6 {
            flat.extend([125.0, cap as f32]);
            flat.extend((0..cap).map(|i| match shape {
                0 => 100.0,
                1 => 100.0 + i as f32 * 3.0,
                2 => {
                    if i == 21 || i == 43 {
                        400.0
                    } else {
                        100.0
                    }
                }
                3 => 120.0 + (i as f32 * 0.4).sin() * 80.0,
                4 => {
                    if i > 30 {
                        100.0
                    } else {
                        0.0
                    }
                }
                _ => 120.0,
            }));
            flat.extend((0..cap).map(|i| if shape == 5 && i % 3 == 0 { 20.0 } else { 0.0 }));
        }
        let cpu = calculate_radial(params(cap), &flat, None).unwrap();
        let mut qualified = 0;
        for (identity, gpu) in adapters {
            let Some(gpu) = gpu else {
                eprintln!("Unavailable or ambiguous adapter unqualified: {identity}");
                continue;
            };
            qualified += 1;
            let shader = gpu
                .try_calculate_propagation_radial(params(cap), &flat)
                .unwrap();
            assert_eq!(shader.len(), cpu.len());
            for (index, (a, b)) in cpu.iter().zip(shader).enumerate() {
                assert!(
                    (a - b).abs() < 0.01,
                    "{identity} sample {index}: CPU {a}, shader {b}"
                );
            }
        }
        assert!(
            qualified > 0,
            "No initialized physical GPU; shader parity unqualified"
        );
    }
}
