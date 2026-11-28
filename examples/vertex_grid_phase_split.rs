//! Measures how Vertex Grid coverage time splits between preparing profiles
//! (terrain + land cover) and solving propagation, using the real caches and
//! settings. Mirrors the per-hex work in `coverage_run.rs`'s Vertex Grid loop.
//!
//! Run with:
//!     cargo run --release --example vertex_grid_phase_split -- [lat lon range_m res_m]

use rayon::prelude::*;
use ridgecast::engine::itm_dsm::CanopyDensity;
use ridgecast::engine::propagation::TerminalContext;
use ridgecast::engine::terrain::ElevationSource;
use ridgecast::headless::engine::{Engine, EngineOptions, NetworkAccess};
use std::time::{Duration, Instant};

// Fixed radio assumptions (40 ft transmitter mast, handheld-height receiver); the benchmark
// measures timing, not a particular network's settings.
const TX_HEIGHT_M: f64 = 12.192;
const RX_HEIGHT_M: f64 = 2.0;
const FREQ_MHZ: f64 = 910.525;
/// Timed repetitions of each warm phase; the median is reported.
const REPEATS: usize = 3;

/// One hex-grid cell centre and its straight-line distance from the site.
struct Hex {
    lat: f64,
    lon: f64,
    dist_m: f64,
}

/// A hex's profile after the terrain and land-cover phases, ready for the solve phase.
struct Prepared {
    /// Index into the `hexes` list.
    hex: usize,
    profile: Vec<f64>,
    /// Land-cover class per sample (0 means unclassified).
    classes: Vec<u8>,
    clutter: Vec<f64>,
}

/// Linear interpolation in (lat, lon) from `a` to `b` at fraction `f`; fine over a few km.
fn profile_point(a: (f64, f64), b: (f64, f64), f: f64) -> (f64, f64) {
    (a.0 + (b.0 - a.0) * f, a.1 + (b.1 - a.1) * f)
}

/// Hex-grid cell centres within `range_m` of `center` (excluding the centre cell), as a flat
/// pointy-top grid of cell size `res_m`. Metres convert to degrees with a fixed 111,320 m per
/// degree of latitude and a cosine-scaled longitude.
fn disc_hexes(center: (f64, f64), range_m: f64, res_m: f64) -> Vec<Hex> {
    let lat_to_m = 111_320.0;
    let lon_to_m = 111_320.0 * center.0.to_radians().cos();
    let rings = (range_m / (res_m * 3f64.sqrt())).ceil() as i32 + 1;
    let mut hexes = Vec::new();
    for q in -rings..=rings {
        for r in -rings..=rings {
            let x = res_m * (3f64.sqrt() * q as f64 + 3f64.sqrt() / 2.0 * r as f64);
            let y = res_m * 1.5 * r as f64;
            let dist_m = x.hypot(y);
            if dist_m <= range_m && dist_m >= 1.0 {
                hexes.push(Hex {
                    lat: center.0 + y / lat_to_m,
                    lon: center.1 + x / lon_to_m,
                    dist_m,
                });
            }
        }
    }
    hexes
}

/// Median of `times`; panics on an empty list.
fn median(mut times: Vec<Duration>) -> Duration {
    times.sort();
    times[times.len() / 2]
}

fn main() {
    let args: Vec<f64> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    let center = (
        *args.first().unwrap_or(&46.08626),
        *args.get(1).unwrap_or(&-123.45212),
    );
    let range_m = *args.get(2).unwrap_or(&10_000.0);
    let res_m = *args.get(3).unwrap_or(&100.0);

    let engine = Engine::new(EngineOptions {
        cache_dir: None,
        access: NetworkAccess::Offline,
        use_gpu: false,
        workspace: None,
    })
    .expect("engine");
    let terrain = engine.terrain().clone();
    let land_cover = engine.land_cover().clone();
    let lcc = engine.land_cover_config();
    let settings = engine.propagation();
    let hexes = disc_hexes(center, range_m, res_m);
    println!(
        "site {center:?}, range {range_m} m, res {res_m} m, {} hexes, {} threads, model {:?}, land cover {}",
        hexes.len(),
        rayon::current_num_threads(),
        settings.model,
        lcc.enabled
    );

    let terrain_pass = || -> Vec<Option<(usize, Vec<f64>)>> {
        hexes
            .par_iter()
            .enumerate()
            .map(|(i, h)| {
                let n = ((h.dist_m / 30.0).ceil() as usize).clamp(10, 200);
                let mut profile = Vec::with_capacity(n);
                for k in 0..n {
                    let f = k as f64 / (n - 1) as f64;
                    let (lat, lon) = profile_point(center, (h.lat, h.lon), f);
                    let s = terrain.get_elevation_sample_cached_worker(lat, lon);
                    if s.source == ElevationSource::Fallback {
                        return None;
                    }
                    profile.push(s.elevation_m);
                }
                Some((i, profile))
            })
            .collect()
    };

    // Cold passes: worker lookups never wait for a tile to decode, so repeat
    // until the decoded set stops growing (the missing count stops changing).
    let mut missing = usize::MAX;
    for pass in 0..20 {
        let t = Instant::now();
        let now_missing = terrain_pass().iter().filter(|p| p.is_none()).count();
        println!(
            "cold terrain pass {pass}: {:.2?} ({now_missing} of {} hexes missing terrain)",
            t.elapsed(),
            hexes.len()
        );
        if now_missing == missing {
            break;
        }
        missing = now_missing;
        std::thread::sleep(Duration::from_secs(3));
    }
    if missing * 2 > hexes.len() {
        println!("too little cached terrain here; pick a site whose terrain is cached");
        return;
    }

    let mut terrain_times = Vec::new();
    let mut profiles = Vec::new();
    for _ in 0..REPEATS {
        let t = Instant::now();
        profiles = terrain_pass();
        terrain_times.push(t.elapsed());
    }
    let profiles: Vec<(usize, Vec<f64>)> = profiles.into_iter().flatten().collect();

    let land_cover_pass = || -> Vec<Prepared> {
        profiles
            .par_iter()
            .map(|(i, profile)| {
                let h = &hexes[*i];
                let mut classes = vec![0; profile.len()];
                let mut clutter = vec![0.0; profile.len()];
                if lcc.enabled {
                    classes = land_cover.generate_class_profile(
                        center.0,
                        center.1,
                        h.lat,
                        h.lon,
                        profile.len(),
                        None,
                        0,
                    );
                    clutter = classes.iter().map(|&c| lcc.clutter_height(c)).collect();
                }
                let clutter = ridgecast::engine::itm_dsm::compose_clutter_profile_with_policy(
                    &clutter,
                    &classes,
                    center,
                    (h.lat, h.lon),
                    &[],
                    settings.itm_dsm.ground_policy,
                );
                Prepared {
                    hex: *i,
                    profile: profile.clone(),
                    classes,
                    clutter,
                }
            })
            .collect()
    };
    let _ = land_cover_pass(); // warm land cover tiles
    let mut land_cover_times = Vec::new();
    let mut prepared = Vec::new();
    for _ in 0..REPEATS {
        let t = Instant::now();
        prepared = land_cover_pass();
        land_cover_times.push(t.elapsed());
    }

    let solve_pass = || -> f64 {
        prepared
            .par_iter()
            .map(|p| {
                let h = &hexes[p.hex];
                let step_m = h.dist_m / (p.profile.len() - 1) as f64;
                let tx_clut = p.clutter[0];
                let rx_clut = *p.clutter.last().unwrap();
                let mut loss =
                    ridgecast::engine::propagation::calculate_path_loss_with_terminal_clutter_and_settings(
                        &settings,
                        FREQ_MHZ,
                        TX_HEIGHT_M,
                        RX_HEIGHT_M,
                        step_m,
                        &p.profile,
                        TerminalContext {
                            receiver_at_start: false,
                            endpoints: Some([center, (h.lat, h.lon)]),
                            clutter_profile: Some(&p.clutter),
                            tx_height_agl_m: TX_HEIGHT_M,
                            rx_height_agl_m: RX_HEIGHT_M,
                            tx_clutter_m: tx_clut,
                            rx_clutter_m: rx_clut,
                        },
                    )
                    .path_loss_db;
                if lcc.enabled && settings.uses_legacy_clutter_penalty() {
                    loss += ridgecast::engine::itm_dsm::clutter_excess_db_with_settings(
                        &settings,
                        loss,
                        &p.profile,
                        &p.clutter,
                        &p.classes,
                        CanopyDensity::UNMEASURED,
                        TX_HEIGHT_M,
                        RX_HEIGHT_M,
                        step_m,
                        FREQ_MHZ,
                        &lcc,
                    );
                }
                loss
            })
            .sum()
    };
    let _ = solve_pass();
    let mut solve_times = Vec::new();
    let mut checksum = 0.0;
    for _ in 0..REPEATS {
        let t = Instant::now();
        checksum = solve_pass();
        solve_times.push(t.elapsed());
    }

    let classified = prepared
        .iter()
        .map(|p| p.classes.iter().filter(|&&c| c != 0).count())
        .sum::<usize>();
    let samples = prepared.iter().map(|p| p.profile.len()).sum::<usize>();
    println!("land cover: {classified} of {samples} samples classified");

    // Single-threaded per-unit costs, to separate contention from work. Uses at most 500
    // profiles, so the per-solve figure is a sample, not a full-run average.
    let subset = &prepared[..prepared.len().min(500)];
    let t = Instant::now();
    let mut n_samples = 0;
    for p in subset {
        let h = &hexes[p.hex];
        let n = p.profile.len();
        for k in 0..n {
            let (lat, lon) = profile_point(center, (h.lat, h.lon), k as f64 / (n - 1) as f64);
            std::hint::black_box(terrain.get_elevation_sample_cached_worker(lat, lon));
            n_samples += 1;
        }
    }
    let per_sample = t.elapsed() / n_samples as u32;
    let t = Instant::now();
    for p in subset {
        let h = &hexes[p.hex];
        std::hint::black_box(
            ridgecast::engine::propagation::calculate_path_loss_with_settings(
                &settings,
                FREQ_MHZ,
                TX_HEIGHT_M,
                RX_HEIGHT_M,
                h.dist_m / (p.profile.len() - 1) as f64,
                &p.profile,
            ),
        );
    }
    let per_solve = t.elapsed() / subset.len() as u32;
    println!(
        "single-thread: {per_sample:.2?} per terrain sample, {per_solve:.2?} per ITM solve ({:.0} samples/profile avg)",
        samples as f64 / prepared.len() as f64
    );

    let terrain_t = median(terrain_times);
    let land_t = median(land_cover_times);
    let solve_t = median(solve_times);
    let total = terrain_t + land_t + solve_t;
    let pct = |d: Duration| 100.0 * d.as_secs_f64() / total.as_secs_f64();
    println!(
        "warm medians over {REPEATS} runs ({} hexes solved):",
        prepared.len()
    );
    println!(
        "  terrain sampling   {terrain_t:>10.2?}  {:5.1}%",
        pct(terrain_t)
    );
    println!("  land cover/clutter {land_t:>10.2?}  {:5.1}%", pct(land_t));
    println!(
        "  propagation solve  {solve_t:>10.2?}  {:5.1}%",
        pct(solve_t)
    );
    println!(
        "  total              {total:>10.2?}   (mean loss {:.1} dB)",
        checksum / prepared.len() as f64
    );
}
