//! Site Finder pre-filter recall experiment.
//!
//! Question: can a cheap per-candidate filter discard most Site Finder candidates before the
//! full 360-ray propagation sweep, without losing the sites the full scan would rank highest?
//!
//! For every hex candidate in an area this computes the ground-truth Full quality score
//! (configured propagation model, default ITM; 360 rays x 63 samples, the standalone
//! `evaluate_site_score` rules: no land-cover clutter, elevation-based water weighting with
//! coastline attenuation, legacy radio preset) plus a set of cheap candidate filters. It then
//! measures how many of the true post-suppression top-K survive when only the top X% of
//! candidates by each filter are kept.
//!
//! Terrain comes from the local cache only (downloads are forced offline). The area must be
//! fully covered, including the scan range margin.
//!
//! Run: `cargo run --release --example site_filter_recall -- <area|west,south,east,north>
//!       [range_m=10000] [resolution_m=200] [csv_out]`
//! Areas: seattle, snoqualmie, hood, gorge (Pacific Northwest 3DEP tiles).

use rayon::prelude::*;
use ridgecast::engine::gpu::ProfileParams;
use ridgecast::engine::propagation::calculate_path_loss;
use ridgecast::engine::site_fast::calculate_radial;
use ridgecast::engine::site_finder::{
    apply_cluster_suppression, compute_ray_coastline_distances, evaluate_site_score,
    is_water_sample, scan_points_for_bounds,
};
use ridgecast::engine::terrain::{ElevationSource, TerrainManager, TerrainManagerConfig};
use ridgecast::jobs::SiteFinderResult;
use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

const RAYS: usize = 360;
const PTS: usize = 64;
const FREQ_MHZ: f64 = 915.0;
const TX_H: f64 = 10.0;
const RX_H: f64 = 2.0;
// Legacy Site Finder preset: 30 dBm + 5 dBi - 2 dB at the transmitter, the same antenna at
// the reference receiver, scored against the -100 dBm baseline floor.
const EIRP: f64 = 33.0;
const RX_GAIN: f64 = 5.0;
const RX_LOSS: f64 = 2.0;
const FLOOR: f64 = -100.0;
const TH: [f64; 3] = [20.0, 10.0, 0.0];
const WATER_WEIGHT: f64 = 0.1;
const COAST_FALLOFF_M: f64 = 3000.0;
const EFFECTIVE_EARTH_M: f64 = 8_493_000.0;
const CLUSTER_RADIUS: u32 = 3;
const JEALOUSY: f32 = 0.75;

fn grade(loss_db: f64, weight: f64) -> f64 {
    let snr = EIRP - loss_db + RX_GAIN - RX_LOSS - FLOOR;
    if snr >= TH[0] {
        weight
    } else if snr >= TH[1] {
        0.5 * weight
    } else if snr >= TH[2] {
        0.1 * weight
    } else {
        -0.1
    }
}

fn water_weight(is_water: bool, coast_m: f64) -> f64 {
    if !is_water || coast_m <= 0.0 {
        1.0
    } else if coast_m >= f64::MAX / 2.0 {
        WATER_WEIGHT
    } else {
        WATER_WEIGHT + (1.0 - WATER_WEIGHT) * (-coast_m / COAST_FALLOFF_M).exp()
    }
}

fn fspl_db(distance_m: f64) -> f64 {
    20.0 * (distance_m / 1000.0).log10() + 20.0 * FREQ_MHZ.log10() + 32.44
}

/// Everything measured for one candidate. Per-ray vectors let any ray subset be scored later.
struct Candidate {
    lat: f64,
    lon: f64,
    elevation: f64,
    /// Ground truth contribution of each ray (full model).
    full: Vec<f32>,
    fast: Vec<f32>,
    /// Geometric line-of-sight graded by free-space loss; obstructed samples score -0.1.
    los_fspl: Vec<f32>,
    los_count: Vec<u16>,
    /// Highest terrain elevation angle seen along the ray, degrees (4/3 Earth).
    horizon_deg: Vec<f32>,
    /// Elevation minus area-weighted mean terrain within 1 km, 3 km, full range.
    tpi: [f64; 3],
}

#[derive(Default)]
struct Costs {
    profile_ns: AtomicU64,
    full_ns: AtomicU64,
    fast_ns: AtomicU64,
    geometry_ns: AtomicU64,
}

fn add(counter: &AtomicU64, since: Instant) {
    counter.fetch_add(since.elapsed().as_nanos() as u64, Ordering::Relaxed);
}

fn evaluate(tm: &TerrainManager, lat: f64, lon: f64, range_m: f64, costs: &Costs) -> Candidate {
    let lat_to_m = 111_320.0;
    let lon_to_m = 111_320.0 * lat.to_radians().cos().max(0.1);
    let step = range_m / (PTS - 1) as f64;
    let tpi_radii = [1000.0, 3000.0, range_m];
    let mut tpi_sum = [0.0; 3];
    let mut tpi_weight = [0.0; 3];
    let mut full = Vec::with_capacity(RAYS);
    let mut los_fspl = Vec::with_capacity(RAYS);
    let mut los_count = Vec::with_capacity(RAYS);
    let mut horizon_deg = Vec::with_capacity(RAYS);
    let mut weights = Vec::with_capacity(RAYS * PTS);
    let stride = 2 * PTS + 2;
    let mut flat = Vec::with_capacity(RAYS * stride);
    let mut elevation = 0.0;

    for ray in 0..RAYS {
        let rad = (ray as f64).to_radians();
        let hlat = lat + range_m * rad.sin() / lat_to_m;
        let hlon = lon + range_m * rad.cos() / lon_to_m;
        let started = Instant::now();
        let profile = tm.generate_profile(lat, lon, hlat, hlon, PTS, None, 0);
        add(&costs.profile_ns, started);
        assert_eq!(profile.len(), PTS);
        elevation = profile[0];

        let mut coast = [0.0; PTS];
        let has_water = compute_ray_coastline_distances(&profile, &[], step, &mut coast);
        let ray_weights: Vec<f64> = (0..PTS)
            .map(|i| {
                let water = has_water && (coast[i] > 0.0 || is_water_sample(None, profile[i]));
                water_weight(water, coast[i])
            })
            .collect();

        let started = Instant::now();
        let mut score = 0.0;
        for i in 1..PTS {
            let loss = calculate_path_loss(FREQ_MHZ, TX_H, RX_H, step, &profile[..=i]).path_loss_db;
            score += grade(loss, ray_weights[i]);
        }
        full.push(score as f32);
        add(&costs.full_ns, started);

        let started = Instant::now();
        let tx = profile[0] + TX_H;
        let mut max_angle = f64::NEG_INFINITY;
        let mut visible = 0u16;
        let mut los_score = 0.0;
        for i in 1..PTS {
            let d = i as f64 * step;
            let bulge = d * d / (2.0 * EFFECTIVE_EARTH_M);
            let rx_angle = (profile[i] + RX_H - bulge - tx) / d;
            if rx_angle >= max_angle {
                visible += 1;
                los_score += grade(fspl_db(d), ray_weights[i]);
            } else {
                los_score -= 0.1;
            }
            max_angle = max_angle.max((profile[i] - bulge - tx) / d);
            for k in 0..3 {
                if d <= tpi_radii[k] + 1e-6 {
                    // Area weight of an annulus sample grows with its distance.
                    tpi_sum[k] += profile[i] * i as f64;
                    tpi_weight[k] += i as f64;
                }
            }
        }
        los_fspl.push(los_score as f32);
        los_count.push(visible);
        horizon_deg.push(max_angle.atan().to_degrees() as f32);
        add(&costs.geometry_ns, started);

        weights.extend(ray_weights);
        flat.push(step as f32);
        flat.push(PTS as f32);
        flat.extend(profile.iter().map(|&v| v as f32));
        flat.resize(flat.len() + PTS, 0.0);
    }

    let started = Instant::now();
    let params = ProfileParams {
        freq_mhz: FREQ_MHZ as f32,
        tx_height_m: TX_H as f32,
        rx_height_m: RX_H as f32,
        step_m: 0.0,
        points_per_profile: PTS as u32,
        num_profiles: 0,
        _padding: [0; 2],
    };
    let losses = calculate_radial(params, &flat, None).expect("fast model input");
    let fast = (0..RAYS)
        .map(|ray| {
            (1..PTS)
                .map(|i| {
                    grade(
                        losses[ray * (PTS - 1) + i - 1] as f64,
                        weights[ray * PTS + i],
                    )
                })
                .sum::<f64>() as f32
        })
        .collect();
    add(&costs.fast_ns, started);

    let tpi = std::array::from_fn(|k| {
        if tpi_weight[k] > 0.0 {
            elevation - tpi_sum[k] / tpi_weight[k]
        } else {
            0.0
        }
    });
    Candidate {
        lat,
        lon,
        elevation,
        full,
        fast,
        los_fspl,
        los_count,
        horizon_deg,
        tpi,
    }
}

fn every<T: Copy + Into<f64>>(values: &[T], k: usize) -> f64 {
    values.iter().step_by(k).map(|&v| v.into()).sum()
}

/// Indices of the `k` best entries by `score` (descending, ties by index).
fn top_k(score: &[f64], k: usize) -> Vec<usize> {
    let mut order: Vec<usize> = (0..score.len()).collect();
    order.sort_by(|&a, &b| score[b].total_cmp(&score[a]).then(a.cmp(&b)));
    order.truncate(k);
    order
}

/// Rank (0 = best) of every candidate under `score`.
fn ranks(score: &[f64]) -> Vec<usize> {
    let order = top_k(score, score.len());
    let mut rank = vec![0; score.len()];
    for (r, i) in order.into_iter().enumerate() {
        rank[i] = r;
    }
    rank
}

fn spearman(a: &[f64], b: &[f64]) -> f64 {
    let (ra, rb) = (ranks(a), ranks(b));
    let n = a.len() as f64;
    let d2: f64 = ra
        .iter()
        .zip(&rb)
        .map(|(&x, &y)| (x as f64 - y as f64).powi(2))
        .sum();
    1.0 - 6.0 * d2 / (n * (n * n - 1.0))
}

/// Post-suppression scores using the production clustering on `truth` restricted to `keep`.
fn suppressed(cands: &[Candidate], truth: &[f64], keep: &[usize], res_m: f64) -> Vec<f64> {
    let mut results: Vec<SiteFinderResult> = keep
        .iter()
        .map(|&i| SiteFinderResult {
            explanation: Arc::default(),
            lat: cands[i].lat,
            lon: cands[i].lon,
            score: truth[i] as f32,
            base_score: truth[i] as f32,
            count_good: 0,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 0,
            resolution_m: res_m,
        })
        .collect();
    apply_cluster_suppression(&mut results, CLUSTER_RADIUS, JEALOUSY);
    results.iter().map(|r| r.score as f64).collect()
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let area = args.get(1).map(String::as_str).unwrap_or("seattle");
    let bounds = match area {
        "seattle" => (-122.40, 47.45, -122.10, 47.65),
        "snoqualmie" => (-121.90, 47.35, -121.55, 47.60),
        "hood" => (-121.85, 45.25, -121.45, 45.50),
        "gorge" => (-121.80, 45.55, -121.40, 45.75),
        custom => {
            let v: Vec<f64> = custom
                .split(',')
                .map(|s| s.trim().parse().expect("west,south,east,north"))
                .collect();
            assert_eq!(v.len(), 4, "west,south,east,north");
            (v[0], v[1], v[2], v[3])
        }
    };
    let range_m: f64 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(10_000.0);
    let res_m: f64 = args.get(3).and_then(|v| v.parse().ok()).unwrap_or(200.0);
    let csv_out = args.get(4).cloned();

    let tm = Arc::new(TerrainManager::with_config(
        None,
        TerrainManagerConfig {
            downloads_offline: true,
            ..TerrainManagerConfig::default()
        },
    ));

    // Coverage check over the bounds plus the range margin: refuse to score fallback terrain.
    let (west, south, east, north) = bounds;
    let mid_lat = (south + north) / 2.0;
    let dlat = range_m / 111_320.0;
    let dlon = range_m / (111_320.0 * mid_lat.to_radians().cos());
    let mut missing = 0;
    let mut sources = std::collections::BTreeMap::new();
    for iy in 0..=24 {
        for ix in 0..=24 {
            let lat = south - dlat + (north - south + 2.0 * dlat) * iy as f64 / 24.0;
            let lon = west - dlon + (east - west + 2.0 * dlon) * ix as f64 / 24.0;
            let sample = tm.get_elevation_sample_blocking(lat, lon);
            *sources.entry(sample.source.label()).or_insert(0) += 1;
            if sample.source == ElevationSource::Fallback || !sample.elevation_m.is_finite() {
                missing += 1;
            }
        }
    }
    println!("area={area} bounds={bounds:?} range_m={range_m} resolution_m={res_m}");
    println!("terrain coverage probe (625 points incl. margin): {sources:?}");
    assert_eq!(missing, 0, "area is not fully covered by cached terrain");

    let points = scan_points_for_bounds(bounds, res_m);
    let n = points.len();
    println!("candidates={n}");

    let costs = Costs::default();
    let done = AtomicUsize::new(0);
    let wall = Instant::now();
    let cands: Vec<Candidate> = points
        .par_iter()
        .map(|&(lat, lon)| {
            let c = evaluate(&tm, lat, lon, range_m, &costs);
            let finished = done.fetch_add(1, Ordering::Relaxed) + 1;
            if finished.is_multiple_of(500) {
                eprintln!(
                    "  {finished}/{n} candidates, {:.0} s",
                    wall.elapsed().as_secs_f64()
                );
            }
            c
        })
        .collect();
    let wall_s = wall.elapsed().as_secs_f64();

    // Sanity: the reimplemented full score must match the production standalone scorer.
    for c in cands.iter().step_by((n / 4).max(1)).take(4) {
        let production = evaluate_site_score(
            c.lat, c.lon, range_m, FREQ_MHZ, &tm, TX_H, RX_H, EIRP, RX_GAIN, RX_LOSS, TH[0], TH[1],
            TH[2], None,
        )
        .score as f64;
        let ours: f64 = c.full.iter().map(|&v| v as f64).sum();
        assert!(
            (production - ours).abs() < 0.05 + 1e-4 * production.abs(),
            "reimplementation mismatch at {},{}: production {production} ours {ours}",
            c.lat,
            c.lon
        );
    }
    println!("sanity: full score matches production evaluate_site_score on 4 candidates");

    let per = |ns: &AtomicU64| ns.load(Ordering::Relaxed) as f64 / 1e6 / n as f64;
    let (profile_ms, full_ms, fast_ms, geom_ms) = (
        per(&costs.profile_ns),
        per(&costs.full_ns),
        per(&costs.fast_ns),
        per(&costs.geometry_ns),
    );
    println!(
        "wall {wall_s:.1} s; CPU ms/candidate: profiles(360x64) {profile_ms:.2}, full model {full_ms:.2}, fast model {fast_ms:.2}, geometry+TPI {geom_ms:.3}"
    );

    let truth: Vec<f64> = cands
        .iter()
        .map(|c| c.full.iter().map(|&v| v as f64).sum())
        .collect();
    let all: Vec<usize> = (0..n).collect();
    let truth_adj = suppressed(&cands, &truth, &all, res_m);
    let true10 = top_k(&truth_adj, 10);
    let true50 = top_k(&truth_adj, 50);
    let best_raw = truth.iter().copied().fold(f64::NEG_INFINITY, f64::max);

    // (name, scores, CPU ms/candidate estimate including the terrain samples it needs)
    let profile_per_ray = profile_ms / RAYS as f64;
    let full_per_ray = full_ms / RAYS as f64;
    let fast_per_ray = fast_ms / RAYS as f64;
    let geom_per_ray = geom_ms / RAYS as f64;
    let col = |f: &dyn Fn(&Candidate) -> f64| cands.iter().map(f).collect::<Vec<f64>>();
    let filters: Vec<(&str, Vec<f64>, f64)> = vec![
        ("elevation", col(&|c| c.elevation), 0.0),
        (
            "tpi_1km",
            col(&|c| c.tpi[0]),
            RAYS as f64 * (profile_per_ray + geom_per_ray),
        ),
        (
            "tpi_3km",
            col(&|c| c.tpi[1]),
            RAYS as f64 * (profile_per_ray + geom_per_ray),
        ),
        (
            "tpi_range",
            col(&|c| c.tpi[2]),
            RAYS as f64 * (profile_per_ray + geom_per_ray),
        ),
        (
            "openness_36",
            col(&|c| -every(&c.horizon_deg, 10) / 36.0),
            36.0 * (profile_per_ray + geom_per_ray),
        ),
        (
            "openness_360",
            col(&|c| -every(&c.horizon_deg, 1) / 360.0),
            360.0 * (profile_per_ray + geom_per_ray),
        ),
        (
            "los_count_36",
            col(&|c| every(&c.los_count, 10)),
            36.0 * (profile_per_ray + geom_per_ray),
        ),
        (
            "los_fspl_36",
            col(&|c| every(&c.los_fspl, 10)),
            36.0 * (profile_per_ray + geom_per_ray),
        ),
        (
            "los_fspl_360",
            col(&|c| every(&c.los_fspl, 1)),
            360.0 * (profile_per_ray + geom_per_ray),
        ),
        (
            "fast_45",
            col(&|c| every(&c.fast, 8)),
            45.0 * (profile_per_ray + fast_per_ray),
        ),
        (
            "fast_360",
            col(&|c| every(&c.fast, 1)),
            360.0 * (profile_per_ray + fast_per_ray),
        ),
        (
            "full_20",
            col(&|c| every(&c.full, 18)),
            20.0 * (profile_per_ray + full_per_ray),
        ),
        (
            "full_45",
            col(&|c| every(&c.full, 8)),
            45.0 * (profile_per_ray + full_per_ray),
        ),
        (
            "full_90",
            col(&|c| every(&c.full, 4)),
            90.0 * (profile_per_ray + full_per_ray),
        ),
    ];
    let full_cost = profile_ms + full_ms;
    println!("full 360-ray candidate cost (profiles + model): {full_cost:.2} CPU ms");

    let keeps = [0.02, 0.05, 0.10, 0.20, 0.30, 0.50];
    println!();
    println!(
        "filter,cost_pct_of_full,spearman,keep_pct_for_all_top10,keep_pct_for_all_top50,{}",
        keeps
            .iter()
            .flat_map(|k| {
                let p = (k * 100.0) as u32;
                [
                    format!("r10@{p}"),
                    format!("r50@{p}"),
                    format!("pipe10@{p}"),
                    format!("best@{p}"),
                ]
            })
            .collect::<Vec<_>>()
            .join(",")
    );
    for (name, score, cost) in &filters {
        let rank = ranks(score);
        let need10 = true10.iter().map(|&i| rank[i] + 1).max().unwrap() as f64 / n as f64;
        let need50 = true50.iter().map(|&i| rank[i] + 1).max().unwrap() as f64 / n as f64;
        let mut row = format!(
            "{name},{:.1},{:.3},{:.1},{:.1}",
            100.0 * cost / full_cost,
            spearman(score, &truth),
            100.0 * need10,
            100.0 * need50
        );
        for &keep in &keeps {
            let m = ((keep * n as f64).ceil() as usize).max(10);
            let kept = top_k(score, m);
            let in_kept = |set: &[usize]| set.iter().filter(|i| rank[**i] < m).count();
            // Simulated pipeline: full scan only the kept candidates, cluster them, take top 10.
            let adj = suppressed(&cands, &truth, &kept, res_m);
            let found: Vec<usize> = top_k(&adj, 10).into_iter().map(|j| kept[j]).collect();
            let pipe = found.iter().filter(|i| true10.contains(i)).count();
            let best = kept
                .iter()
                .map(|&i| truth[i])
                .fold(f64::NEG_INFINITY, f64::max);
            row += &format!(
                ",{},{},{},{:.3}",
                in_kept(&true10),
                in_kept(&true50),
                pipe,
                best / best_raw
            );
        }
        println!("{row}");
    }

    if let Some(path) = csv_out {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&path).unwrap());
        writeln!(
            f,
            "lat,lon,elevation,truth,truth_adj,tpi_1km,tpi_3km,tpi_range,openness_360,los_fspl_360,fast_360,full_45"
        )
        .unwrap();
        for (i, c) in cands.iter().enumerate() {
            writeln!(
                f,
                "{},{},{:.1},{:.2},{:.2},{:.1},{:.1},{:.1},{:.3},{:.2},{:.2},{:.2}",
                c.lat,
                c.lon,
                c.elevation,
                truth[i],
                truth_adj[i],
                c.tpi[0],
                c.tpi[1],
                c.tpi[2],
                -every(&c.horizon_deg, 1) / 360.0,
                every(&c.los_fspl, 1),
                every(&c.fast, 1),
                every(&c.full, 8)
            )
            .unwrap();
        }
        println!("wrote {path}");
    }
}
