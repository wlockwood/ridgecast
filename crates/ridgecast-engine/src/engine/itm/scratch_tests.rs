//! Checks that the thread-local profile scratch buffer in `cpp/itm_core.cpp` changed only how
//! memory is managed. Results must match, bit for bit, a copy of the bridge from before the
//! scratch buffer existed (`tests/fixtures/itm_scratch_reference.cpp`, linked by `build.rs`).

use super::ffi;
use rayon::prelude::*;

// Test-only native hooks from `cpp/itm_core.cpp` and the reference fixture. The allocation
// counter only counts when the C++ is built with `RIDGECAST_ITM_DEBUG_INSTRUMENT` (debug
// builds), so tests that read it are gated on `debug_assertions`.
// SAFETY: signatures match the linked test hooks. Counter and probe calls
// use only thread-local storage and have no pointer or lifetime preconditions.
unsafe extern "C" {
    /// Runs the pre-scratch reference bridge. `args` is `[freq_mhz, tx_h, rx_h, step_m,
    /// dielectric, conductivity, refractivity, climate, polarization, confidence, reliability]`;
    /// `out` receives `[path_loss_db, confidence]`.
    fn ridgecast_itm_reference(profile: *const f64, count: usize, args: *const f64, out: *mut f64);
    /// Evaluates the scratch-era and reference `d1thx` terrain statistic on one legacy-layout
    /// profile; `out` receives `[current, reference]`.
    fn ridgecast_itm_statistics(pfl: *mut f64, x1: f64, x2: f64, out: *mut f64);
    /// Scratch allocations on the calling thread since the last reset (0 unless instrumented).
    #[cfg(debug_assertions)]
    safe fn ridgecast_itm_scratch_allocations() -> u64;
    #[cfg(debug_assertions)]
    safe fn ridgecast_itm_scratch_reset();
    /// Bytes the calling thread's scratch buffer keeps between calls (capped at 2 MiB).
    safe fn ridgecast_itm_retained_scratch_bytes() -> usize;
    /// Holds the scratch buffer, makes a nested rejected bridge call, and checks the outer
    /// contents survived; true on success.
    safe fn ridgecast_itm_scratch_reentrant_probe() -> bool;
}
/// Deterministic pseudo-terrain of `n` samples with a seed-dependent spike in the middle.
fn profile(n: usize, seed: usize) -> Vec<f64> {
    (0..n)
        .map(|i| {
            100.0
                + ((i * 37 + seed * 11) % 127) as f64
                + if i == n / 2 { seed as f64 * 21.0 } else { 0.0 }
        })
        .collect()
}
/// Runs one seed-derived parameter set through the bridge and the reference and asserts the
/// outputs (and the `d1thx` statistic over several windows) are bit-identical. Seeds sweep
/// frequency, climate, polarization and statistics across their valid ranges.
fn compare(profile: &[f64], seed: usize) {
    let args = [
        [20.0, 150.0, 900.0, 5800.0, 20000.0][seed % 5],
        2.0 + (seed % 23) as f64,
        1.0 + (seed % 17) as f64,
        10.0 + (seed % 7) as f64 * 93.0,
        4.0 + (seed % 4) as f64 * 19.0,
        0.001 + (seed % 4) as f64 * 0.01,
        250.0 + (seed % 151) as f64,
        1.0 + (seed % 7) as f64,
        (seed % 2) as f64,
        0.01 + (seed % 99) as f64 * 0.01,
        0.01 + ((seed * 13) % 99) as f64 * 0.01,
    ];
    let settings = ffi::ItmInputs {
        dielectric_constant: args[4],
        conductivity_s_per_m: args[5],
        surface_refractivity_n: args[6],
        climate: args[7] as i32,
        polarization: args[8] as i32,
        confidence: args[9],
        reliability: args[10],
    };
    let mut old = [0.0; 2];
    // The native test function borrows these bounded arrays only for this call.
    unsafe {
        ridgecast_itm_reference(
            profile.as_ptr(),
            profile.len(),
            args.as_ptr(),
            old.as_mut_ptr(),
        );
    }
    let actual =
        ffi::calculate_path_loss_configured(args[0], args[1], args[2], args[3], profile, &settings);
    assert_eq!(
        actual.path_loss_db.to_bits(),
        old[0].to_bits(),
        "loss seed={seed}, n={}",
        profile.len()
    );
    assert_eq!(
        actual.confidence.to_bits(),
        old[1].to_bits(),
        "confidence seed={seed}"
    );
    if profile.len() >= 2 && profile.iter().all(|v| v.is_finite()) {
        let mut pfl = Vec::with_capacity(profile.len() + 2);
        pfl.extend([(profile.len() - 1) as f64, args[3]]);
        pfl.extend_from_slice(profile);
        let end = (profile.len() - 1) as f64 * args[3];
        for (x1, x2) in [
            (0.0, end),
            (end / 4.0, end * 0.75),
            (0.0, args[3]),
            (args[3], end - args[3]),
        ] {
            let mut values = [0.0; 2];
            // Native statistic reads the exact legacy profile layout and writes two outputs.
            unsafe {
                ridgecast_itm_statistics(pfl.as_mut_ptr(), x1, x2, values.as_mut_ptr());
            }
            assert_eq!(
                values[0].to_bits(),
                values[1].to_bits(),
                "statistic seed={seed},n={},window=({x1},{x2})",
                profile.len()
            );
        }
    }
}
#[test]
fn scratch_exact_reference_varied_profiles_lengths_settings_and_errors() {
    for seed in 0..96 {
        for n in [2, 3, 7, 31, 101, 247, 513, 4096] {
            compare(&profile(n, seed), seed);
        }
        compare(&[f64::NAN; 7], seed);
        compare(&[], seed);
        compare(&[100.0], seed);
    }
}
#[test]
fn scratch_exact_reference_parallel_and_reused_prefixes() {
    (0..96).into_par_iter().for_each(|seed| {
        for n in [1024, 2, 511, 7, 1024, 4096, 3] {
            compare(&profile(n, seed), seed);
        }
    });
}
#[test]
#[cfg(debug_assertions)]
fn scratch_common_profiles_allocate_nothing_after_warmup() {
    let p = profile(1024, 1);
    // First call sizes this thread's buffer; only later calls must be allocation-free.
    ffi::calculate_path_loss(900.0, 30.0, 2.0, 100.0, &p);
    // Count actual native bridge/statistic allocation sites on this test thread.
    ridgecast_itm_scratch_reset();
    for _ in 0..100 {
        let result = ffi::calculate_path_loss(900.0, 30.0, 2.0, 100.0, &p);
        assert!(result.path_loss_db.is_finite());
    }
    let allocations = ridgecast_itm_scratch_allocations();
    assert_eq!(allocations, 0, "native allocations after warmup");
}

#[test]
fn scratch_nested_borrows_and_early_rejection_preserve_outer_storage() {
    // This invokes the real native scratch lease and an actual nested rejected bridge call.
    assert!(ridgecast_itm_scratch_reentrant_probe());
    compare(&profile(1024, 5), 5);
    compare(&[f64::NAN; 7], 5);
    compare(&profile(513, 6), 6);
    assert!(ridgecast_itm_retained_scratch_bytes() <= 2 * 1024 * 1024);
}
#[test]
fn scratch_larger_valid_profiles_keep_existing_million_sample_limit() {
    for n in [262142, 262143, 1000000, 1000001] {
        compare(&vec![100.0; n], 17);
    }
    assert!(ridgecast_itm_retained_scratch_bytes() <= 2 * 1024 * 1024);
}
#[test]
#[cfg(debug_assertions)]
fn scratch_growing_then_shrinking_profiles_reuse_bounded_capacity() {
    let p = profile(32768, 9);
    ffi::calculate_path_loss(900.0, 30.0, 2.0, 100.0, &p);
    ridgecast_itm_scratch_reset();
    for n in [2, 1024, 17, 32768, 513, 7, 32768] {
        ffi::calculate_path_loss(900.0, 30.0, 2.0, 100.0, &p[..n]);
    }
    assert_eq!(ridgecast_itm_scratch_allocations(), 0);
    assert!(ridgecast_itm_retained_scratch_bytes() <= 2 * 1024 * 1024);
    ridgecast_itm_scratch_reset();
    let large = vec![100.0; 262143];
    ffi::calculate_path_loss(900.0, 30.0, 2.0, 100.0, &large);
    assert_eq!(
        ridgecast_itm_scratch_allocations(),
        1,
        "large valid profiles use one nonretained allocation"
    );
}
