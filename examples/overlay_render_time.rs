//! Wall-clock time for the map terrain overlay to fill a 1920x1080-ish viewport, per zoom,
//! over a real network's area using the real on-disk terrain cache (offline).
//!
//!     cargo run --release --example overlay_render_time -- <network-file> [zooms]

use ridgecast::headless::{Engine, EngineOptions, NetworkAccess, SessionStore};
use ridgecast::map::srtm::SrtmTiles;
use std::collections::HashSet;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use walkers::{TileId, Tiles};

fn tile_xy(lat: f64, lon: f64, zoom: u8) -> (u32, u32) {
    let n = f64::from(1u32 << zoom);
    let x = (lon + 180.0) / 360.0 * n;
    let y = (1.0 - lat.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * n;
    (x as u32, y as u32)
}

#[cfg(windows)]
fn working_set_mib() -> (f64, f64) {
    #[repr(C)]
    struct Counters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set: usize,
        working_set: usize,
        rest: [usize; 6],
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
        rest: [0; 6],
    };
    // SAFETY: `counters` is a correctly sized, writable PROCESS_MEMORY_COUNTERS.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) } == 0 {
        return (0.0, 0.0);
    }
    (
        counters.working_set as f64 / 1048576.0,
        counters.peak_working_set as f64 / 1048576.0,
    )
}

#[cfg(not(windows))]
fn working_set_mib() -> (f64, f64) {
    (0.0, 0.0)
}

fn main() {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .expect("usage: overlay_render_time <network> [zooms]"),
    );
    let zooms: Vec<u8> = args
        .next()
        .map(|list| {
            list.split(',')
                .filter_map(|z| z.trim().parse().ok())
                .collect()
        })
        .unwrap_or_else(|| vec![6, 7, 8, 9, 10, 11]);
    let engine = Engine::new(EngineOptions {
        cache_dir: None,
        access: NetworkAccess::Offline,
        use_gpu: false,
        workspace: Some(PathBuf::from(".")),
    })
    .expect("engine");
    let sessions = SessionStore::new();
    let id = sessions.open(&path).expect("open");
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
        .unwrap();
    let (lat, lon) = ((s + n) / 2.0, (w + e) / 2.0);
    eprintln!("centre {lat:.3},{lon:.3}; bbox {s:.2}..{n:.2}, {w:.2}..{e:.2}");
    for zoom in zooms {
        let (cx, cy) = tile_xy(lat, lon, zoom);
        let visible: HashSet<TileId> = (0..8u32)
            .flat_map(|dx| (0..5u32).map(move |dy| (dx, dy)))
            .map(|(dx, dy)| TileId {
                x: cx + dx - 4,
                y: cy + dy - 2,
                zoom,
            })
            .collect();
        for pass in ["cold", "warm"] {
            let mut tiles = SrtmTiles::new(engine.terrain().clone(), egui::Context::default());
            let started = Instant::now();
            let mut full = None;
            let mut last_change = Instant::now();
            let mut last_ready = 0;
            loop {
                tiles.set_visible_tiles(visible.clone());
                let ready = visible.iter().filter(|t| tiles.at(**t).is_some()).count();
                if ready != last_ready {
                    last_ready = ready;
                    last_change = Instant::now();
                }
                if ready == visible.len() && full.is_none() {
                    full = Some(started.elapsed());
                }
                if started.elapsed() > Duration::from_secs(120)
                    || (full.is_some() && last_change.elapsed() > Duration::from_secs(2))
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(16));
            }
            let (now, peak) = working_set_mib();
            println!(
                "z{zoom} {pass}: all {} tiles ready in {:?}; working set {now:.0} MiB (peak {peak:.0})",
                visible.len(),
                full
            );
        }
    }
}
