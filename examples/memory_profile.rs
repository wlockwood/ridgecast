//! Stage-by-stage memory profile of one network, using the headless engine.
//!
//! Run one process per network so stages do not contaminate each other:
//!
//!     cargo run --release --example memory_profile -- <network-file> [coverage-node-counts]
//!
//! `coverage-node-counts` is a comma list such as `1,2,4,6`; each entry is a separate coverage
//! run over that many evenly spaced enabled nodes. It prints one JSON object per stage on stdout.
//!
//! Heap figures come from a counting global allocator and so cover Rust allocations only. GPU
//! memory, driver memory and the egui/UI layer are not included; `working_set` is the whole
//! process as Windows sees it, which is what Task Manager shows.

use ridgecast::headless::coverage::run_coverage;
use ridgecast::headless::{
    CoverageRequest, CoverageTransmitter, Engine, EngineOptions, JobStore, NetworkAccess,
    SessionStore,
};
use std::alloc::{GlobalAlloc, Layout, System};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Counting;

static CURRENT: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn grow(bytes: usize) {
    let now = CURRENT.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(now, Ordering::Relaxed);
}

// SAFETY: every method forwards to `System` unchanged and only adjusts counters around it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let pointer = unsafe { System.alloc(layout) };
        if !pointer.is_null() {
            grow(layout.size());
        }
        pointer
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forward the caller-supplied valid layout unchanged.
        let pointer = unsafe { System.alloc_zeroed(layout) };
        if !pointer.is_null() {
            grow(layout.size());
        }
        pointer
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: allocations come from System with the identical layout.
        unsafe { System.dealloc(pointer, layout) };
        CURRENT.fetch_sub(layout.size(), Ordering::Relaxed);
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: forward the original System allocation and caller-validated size.
        let moved = unsafe { System.realloc(pointer, layout, new_size) };
        if !moved.is_null() {
            if new_size >= layout.size() {
                grow(new_size - layout.size());
            } else {
                CURRENT.fetch_sub(layout.size() - new_size, Ordering::Relaxed);
            }
        }
        moved
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

#[cfg(windows)]
fn working_set() -> (usize, usize) {
    #[repr(C)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set: usize,
        working_set: usize,
        quota_peak_paged_pool: usize,
        quota_paged_pool: usize,
        quota_peak_non_paged_pool: usize,
        quota_non_paged_pool: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> isize;
        fn K32GetProcessMemoryInfo(process: isize, counters: *mut Counters, size: u32) -> i32;
    }
    let mut counters = Counters {
        cb: std::mem::size_of::<Counters>() as u32,
        page_fault_count: 0,
        peak_working_set: 0,
        working_set: 0,
        quota_peak_paged_pool: 0,
        quota_paged_pool: 0,
        quota_peak_non_paged_pool: 0,
        quota_non_paged_pool: 0,
        pagefile: 0,
        peak_pagefile: 0,
    };
    // SAFETY: `counters` is a correctly sized, writable PROCESS_MEMORY_COUNTERS.
    let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) };
    if ok == 0 {
        return (0, 0);
    }
    (counters.working_set, counters.peak_working_set)
}

#[cfg(not(windows))]
fn working_set() -> (usize, usize) {
    (0, 0)
}

const MIB: f64 = 1024.0 * 1024.0;

/// Lets stage lines report the terrain manager's own decoded-tile total.
static ENGINE: std::sync::OnceLock<Arc<Engine>> = std::sync::OnceLock::new();

/// Prints the state after a stage, then starts the next stage's peak from the current heap.
fn stage(name: &str, extra: serde_json::Value) {
    let heap = CURRENT.load(Ordering::Relaxed);
    let peak = PEAK.load(Ordering::Relaxed);
    let (set, peak_set) = working_set();
    println!(
        "{}",
        serde_json::json!({
            "stage": name,
            "heap_mib": heap as f64 / MIB,
            "heap_peak_mib": peak as f64 / MIB,
            "working_set_mib": set as f64 / MIB,
            "peak_working_set_mib": peak_set as f64 / MIB,
            "terrain_tile_cache_mib": ENGINE
                .get()
                .map(|engine| engine.terrain().tile_cache_bytes() as f64 / MIB),
            "detail": extra,
        })
    );
    PEAK.store(heap, Ordering::Relaxed);
}

fn heap() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

/// Waits until the heap has stopped changing, so background work does not leak into a stage.
fn settle() -> f64 {
    let started = Instant::now();
    let mut last = heap();
    let mut quiet = 0;
    while quiet < 6 && started.elapsed() < Duration::from_secs(90) {
        std::thread::sleep(Duration::from_millis(500));
        let now = heap();
        quiet = if now == last { quiet + 1 } else { 0 };
        last = now;
    }
    started.elapsed().as_secs_f64()
}

/// Loads the land cover and population preloads one after the other, to split their cost.
fn preload_split() {
    use ridgecast::engine::landcover::LandCoverManager;
    use ridgecast::engine::population::PopulationManager;
    let root = PathBuf::from(
        std::fs::read_to_string(
            directories::ProjectDirs::from("com", "ridgecast", "ridgecast")
                .expect("config dir")
                .config_dir()
                .join("cache_config.txt"),
        )
        .expect("cache_config.txt")
        .trim(),
    );
    stage("preload_split_start", serde_json::json!({}));
    let land_cover = Arc::new(LandCoverManager::new(Some(root.join("landcover"))));
    land_cover.preload_cached_tiles();
    let seconds = settle();
    stage(
        "land_cover_preload",
        serde_json::json!({ "seconds": seconds }),
    );
    let population = Arc::new(PopulationManager::with_sources(
        Some(root.join("population")),
        ridgecast::engine::geodata_sources::default_population_sources(),
    ));
    population.preload_cached_tiles();
    let seconds = settle();
    stage(
        "population_preload",
        serde_json::json!({ "seconds": seconds }),
    );
    drop(land_cover);
    drop(population);
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some("--preloads") {
        preload_split();
        return;
    }
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .expect("usage: memory_profile <network> [counts]"),
    );
    let parse = |list: Option<String>| -> Vec<usize> {
        list.map(|list| {
            list.split(',')
                .filter_map(|n| n.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
    };
    let counts = parse(args.next());
    let solve_counts = parse(args.next());
    let skip_sampling = args.next().as_deref() == Some("skip-sampling");

    stage("process_start", serde_json::json!({}));

    let engine = Arc::new(
        Engine::new(EngineOptions {
            cache_dir: None,
            access: if std::env::var_os("MP_ONLINE").is_some() {
                NetworkAccess::Online
            } else {
                NetworkAccess::Offline
            },
            use_gpu: std::env::var_os("MP_GPU").is_some(),
            workspace: Some(PathBuf::from(".")),
        })
        .expect("engine"),
    );
    let _ = ENGINE.set(engine.clone());
    stage("engine_ready", serde_json::json!({}));
    // The engine starts land cover and population preloads on background threads. They are a
    // fixed start-up cost, not a property of the network, so let them finish first.
    let settle_started = Instant::now();
    let mut last = heap();
    let mut quiet = 0;
    while quiet < 6 && settle_started.elapsed() < Duration::from_secs(60) {
        std::thread::sleep(Duration::from_millis(500));
        let now = heap();
        quiet = if now == last { quiet + 1 } else { 0 };
        last = now;
    }
    stage(
        "engine_settled",
        serde_json::json!({ "settle_seconds": settle_started.elapsed().as_secs_f64() }),
    );

    let sessions = Arc::new(SessionStore::new());
    let before = heap();
    let id = sessions.open(&path).expect("open network");
    let opened = heap() - before;
    let file_bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);

    let (nodes, enabled, links, cache_records, node_bytes_each) = sessions
        .with(&id, |session| {
            let nodes = session.mesh.node_count();
            let enabled = session.mesh.nodes().filter(|n| n.enabled).count();
            let links = session.mesh.links().count();
            let records = session
                .mesh
                .network_link_cache
                .as_ref()
                .map(|cache| cache.len())
                .unwrap_or(0);
            (
                nodes,
                enabled,
                links,
                records,
                std::mem::size_of_val(session.mesh.nodes().next().unwrap()),
            )
        })
        .expect("session");
    stage(
        "network_opened",
        serde_json::json!({
            "file_mib": file_bytes as f64 / MIB,
            "opened_delta_mib": opened as f64 / MIB,
            "nodes": nodes, "enabled": enabled, "graph_links": links,
            "link_cache_records": cache_records,
            "size_of_node_profile": node_bytes_each,
        }),
    );

    // The app keeps a second, fully cloned copy of every node as its dirty-tracking baseline.
    let before = heap();
    let baseline: Vec<_> = sessions
        .with(&id, |session| session.mesh.nodes().cloned().collect())
        .expect("session");
    let baseline_delta = heap() - before;
    stage(
        "document_baseline_copy",
        serde_json::json!({ "delta_mib": baseline_delta as f64 / MIB, "nodes": baseline.len() }),
    );

    // Split the link cache from the rest of the network by dropping it.
    let before = heap();
    let cache = sessions
        .with_mut(&id, |session| session.mesh.network_link_cache.take())
        .expect("session");
    let cache_len = cache.as_ref().map(|c| c.len()).unwrap_or(0);
    drop(cache);
    let cache_bytes = before.saturating_sub(heap());
    stage(
        "link_cache_dropped",
        serde_json::json!({
            "link_cache_mib": cache_bytes as f64 / MIB,
            "records": cache_len,
            "bytes_per_record": cache_bytes.checked_div(cache_len).unwrap_or(0),
        }),
    );

    // Map terrain overlay: it samples the cache-only elevation path over everything in view,
    // which starts background decodes for every on-disk tile it touches.
    if std::env::var_os("MP_OVERLAY").is_some() {
        let (mut s, mut n, mut w, mut e) = (f64::MAX, f64::MIN, f64::MAX, f64::MIN);
        sessions
            .with(&id, |session| {
                for node in session.mesh.nodes().filter(|node| node.enabled) {
                    s = s.min(node.lat);
                    n = n.max(node.lat);
                    w = w.min(node.lon);
                    e = e.max(node.lon);
                }
            })
            .expect("session");
        let step = 0.1;
        for pass in 1..=10 {
            let mut lat = s;
            while lat <= n {
                let mut lon = w;
                while lon <= e {
                    let _ = engine.terrain().get_elevation_cached_only(lat, lon);
                    lon += step;
                }
                lat += step;
            }
            std::thread::sleep(Duration::from_secs(4));
            stage(
                &format!("overlay_pass_{pass}"),
                serde_json::json!({ "bbox": [s, n, w, e] }),
            );
        }
    }

    // Terrain: elevation at every enabled node, which decodes the blocks those points touch.
    let points: Vec<(f64, f64)> = sessions
        .with(&id, |session| {
            session
                .mesh
                .nodes()
                .filter(|n| n.enabled)
                .map(|n| (n.lat, n.lon))
                .collect()
        })
        .expect("session");
    let points = if skip_sampling { Vec::new() } else { points };
    let before = heap();
    let started = Instant::now();
    for (lat, lon) in &points {
        let _ = engine.terrain().get_elevation_sample_blocking(*lat, *lon);
    }
    stage(
        "terrain_sampled_at_nodes",
        serde_json::json!({
            "points": points.len(),
            "delta_mib": (heap() as f64 - before as f64) / MIB,
            "seconds": started.elapsed().as_secs_f64(),
        }),
    );

    let before = heap();
    for (lat, lon) in &points {
        let _ = engine.land_cover().fetch_tile_for_point(*lat, *lon);
    }
    stage(
        "land_cover_sampled_at_nodes",
        serde_json::json!({ "delta_mib": (heap() as f64 - before as f64) / MIB }),
    );

    let enabled_ids: Vec<_> = sessions
        .with(&id, |session| {
            session
                .mesh
                .nodes()
                .filter(|n| n.enabled)
                .map(|n| n.id)
                .collect()
        })
        .expect("session");
    let jobs = JobStore::new();

    for count in counts {
        let count = count.min(enabled_ids.len()).max(1);
        // Evenly spaced across the node list so a run is not several neighbours of one hill.
        let chosen: Vec<_> = (0..count)
            .map(|i| enabled_ids[i * enabled_ids.len() / count])
            .collect();

        let (range_m, resolution_m) = sessions
            .with(&id, |s| {
                (
                    s.mesh.config.coverage_range_m,
                    s.mesh.config.coverage_hex_resolution_m,
                )
            })
            .expect("session");
        let mut request = CoverageRequest::new(ridgecast::headless::link::default_receiver());
        request.range_m = range_m;
        request.resolution_m = resolution_m;
        request.transmitters = chosen
            .iter()
            .map(|id| CoverageTransmitter::Node(*id))
            .collect();
        // Apply the same limits as the run, including each selected radio's override.
        // Coarsen the requested cells while leaving the radio ranges intact.
        let configured_resolution_m = resolution_m;
        let plan = sessions
            .with(&id, |session| {
                loop {
                    let plan = request.plan(session);
                    if plan.is_ok() || !(10.0..5000.0).contains(&request.resolution_m) {
                        break plan;
                    }
                    request.resolution_m = (request.resolution_m * 1.1).min(5000.0);
                }
            })
            .expect("session");
        if let Err(error) = plan {
            stage(
                &format!("coverage_{count}_nodes"),
                serde_json::json!({ "refused": error }),
            );
            continue;
        }

        let used_resolution_m = request.resolution_m;
        let result: Arc<Mutex<Option<Result<usize, String>>>> = Arc::new(Mutex::new(None));
        let held: Arc<Mutex<Vec<ridgecast::jobs::HexCell>>> = Arc::default();
        let before = heap();
        let started = Instant::now();
        let job = {
            let (engine, sessions, id, result, held) = (
                engine.clone(),
                sessions.clone(),
                id.clone(),
                result.clone(),
                held.clone(),
            );
            jobs.spawn("coverage", format!("{count} nodes"), move |context| {
                let outcome = sessions
                    .with(&id, |session| {
                        run_coverage(&engine, session, &request, &context)
                    })
                    .map_err(|e| e.to_string())
                    .and_then(|r| r);
                let summary = match outcome {
                    Ok((_, cells)) => {
                        let n = cells.len();
                        *held.lock().unwrap() = cells;
                        Ok(n)
                    }
                    Err(error) => Err(error),
                };
                *result.lock().unwrap() = Some(summary);
                Ok(serde_json::Value::Null)
            })
        }
        .expect("spawn");
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let finished = jobs
                .report(&job)
                .map(|report| report.state.is_finished())
                .unwrap_or(true);
            if finished {
                break;
            }
        }
        let with_cells = heap();
        let peak = PEAK.load(Ordering::Relaxed);
        let outcome = result.lock().unwrap().take();
        let cells = held.lock().unwrap().len();
        stage(
            &format!("coverage_{count}_nodes_cells_held"),
            serde_json::json!({
                "outcome": match &outcome { Some(Ok(n)) => format!("{n} cells"), Some(Err(e)) => e.clone(), None => "none".into() },
                "seconds": started.elapsed().as_secs_f64(),
                "retained_vs_before_mib": (with_cells as f64 - before as f64) / MIB,
                "run_peak_above_before_mib": (peak as f64 - before as f64) / MIB,
                "cells": cells,
                "range_m": range_m, "configured_resolution_m": configured_resolution_m,
                "used_resolution_m": used_resolution_m,
                "size_of_hex_cell": std::mem::size_of::<ridgecast::jobs::HexCell>(),
            }),
        );
        held.lock().unwrap().clear();
        held.lock().unwrap().shrink_to_fit();
        stage(
            &format!("coverage_{count}_nodes_cells_dropped"),
            serde_json::json!({ "retained_vs_before_mib": (heap() as f64 - before as f64) / MIB }),
        );
    }

    // Link solves over a dense cluster: the centre node plus its nearest enabled neighbours.
    let all: Vec<(ridgecast::graph::models::NodeId, f64, f64, bool)> = sessions
        .with(&id, |session| {
            session
                .mesh
                .nodes()
                .map(|n| (n.id, n.lat, n.lon, n.enabled))
                .collect()
        })
        .expect("session");
    let (centre_lat, centre_lon) = (47.6, -122.3);
    let mut by_distance: Vec<_> = all.iter().filter(|n| n.3).collect();
    by_distance.sort_by(|a, b| {
        let da = (a.1 - centre_lat).powi(2) + (a.2 - centre_lon).powi(2);
        let db = (b.1 - centre_lat).powi(2) + (b.2 - centre_lon).powi(2);
        da.total_cmp(&db)
    });
    let mut state: std::collections::HashMap<_, bool> = all.iter().map(|n| (n.0, n.3)).collect();
    for count in solve_counts {
        let keep: std::collections::HashSet<_> =
            by_distance.iter().take(count).map(|n| n.0).collect();
        for (node_id, _, _, _) in &all {
            let want = keep.contains(node_id);
            if state.get(node_id) == Some(&want) {
                continue;
            }
            state.insert(*node_id, want);
            let _ = sessions.with_mut(&id, |session| {
                ridgecast::headless::network::update_node(
                    session,
                    *node_id,
                    &ridgecast::headless::NodePatch {
                        enabled: Some(want),
                        ..Default::default()
                    },
                )
            });
        }
        let before = heap();
        let terrain_before = engine.terrain().tile_cache_bytes();
        let started = Instant::now();
        let outcome: Arc<Mutex<Option<Result<String, String>>>> = Arc::new(Mutex::new(None));
        let job = {
            let (engine, sessions, id, outcome) = (
                engine.clone(),
                sessions.clone(),
                id.clone(),
                outcome.clone(),
            );
            jobs.spawn("link_solve", format!("{count} nodes"), move |context| {
                let result = ridgecast::headless::links::run_solve(
                    &engine, &sessions, &id, &context,
                )
                .map(|o| {
                    format!(
                        "{} pairs, {} links, {}",
                        o.pairs_evaluated, o.links_found, o.summary
                    )
                });
                *outcome.lock().unwrap() = Some(result);
                Ok(serde_json::Value::Null)
            })
        }
        .expect("spawn");
        let mut peak_set = 0.0f64;
        loop {
            std::thread::sleep(Duration::from_millis(250));
            peak_set = peak_set.max(working_set().0 as f64 / MIB);
            if jobs
                .report(&job)
                .map(|r| r.state.is_finished())
                .unwrap_or(true)
            {
                break;
            }
        }
        let (links, cache_records) = sessions
            .with(&id, |s| {
                (
                    s.mesh.links().count(),
                    s.mesh
                        .network_link_cache
                        .as_ref()
                        .map(|c| c.len())
                        .unwrap_or(0),
                )
            })
            .expect("session");
        stage(
            &format!("link_solve_{count}_nodes"),
            serde_json::json!({
                "outcome": format!("{:?}", outcome.lock().unwrap().take()),
                "seconds": started.elapsed().as_secs_f64(),
                "retained_vs_before_mib": (heap() as f64 - before as f64) / MIB,
                "run_peak_above_before_mib": (PEAK.load(Ordering::Relaxed) as f64 - before as f64) / MIB,
                "terrain_cache_growth_mib": (engine.terrain().tile_cache_bytes() as f64 - terrain_before as f64) / MIB,
                "peak_working_set_sampled_mib": peak_set,
                "graph_links": links, "link_cache_records": cache_records,
                "record_states": sessions.with(&id, |s| {
                    use ridgecast::graph::link_results::PairOutcome;
                    let mut counts = [0usize; 4];
                    for record in s.mesh.network_link_cache.iter().flat_map(|c| c.records()) {
                        counts[match record.outcome {
                            PairOutcome::Passing { .. } => 0,
                            PairOutcome::BelowMargin { .. } => 1,
                            PairOutcome::Pruned { .. } => 2,
                            PairOutcome::Unavailable { .. } => 3,
                        }] += 1;
                    }
                    serde_json::json!({"passing": counts[0], "below_margin": counts[1], "pruned": counts[2], "unavailable": counts[3],
                        "size_of_pair_record": std::mem::size_of::<ridgecast::graph::link_results::PairRecord>(),
                        "size_of_directed_link": std::mem::size_of::<ridgecast::graph::models::DirectedLink>()})
                }).ok(),
            }),
        );
    }
    // Does the memory come back? Idle eviction runs every few seconds on its own thread.
    for waited in [20u64, 40, 60] {
        std::thread::sleep(Duration::from_secs(20));
        stage(
            &format!("idle_{waited}s_after_last_stage"),
            serde_json::json!({}),
        );
    }
    drop(baseline);
}
