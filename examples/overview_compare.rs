//! Compares ways of decimating a 10 m terrain tile to 100 m for hillshading.
//!
//! Ground truth is what a zoomed-out view should show: shade the 10 m tile, then box-average
//! the *shading* down to 100 m. Each candidate builds a 100 m elevation grid (plus, for some,
//! extra per-cell statistics) and is shaded at 100 m, then scored against that truth.
//!
//! Run: `overview_compare <out_dir> <lambert|app:PIXEL_M> <fit_tile.tif> [other_tile.tif ...]`
//! Tuned parameters are chosen on the first tile only and then applied unchanged to the rest.

use rayon::prelude::*;
use std::io::BufReader;
use std::path::{Path, PathBuf};

const N: usize = 10812; // 1° at 1/3 arc-second, plus a 6 px overlap border on each side.
const MARGIN: usize = 6;
const F: usize = 10; // decimation factor: 10 m -> 100 m.
const M: usize = 1080; // output cells per side.
const ALT_DEG: f32 = 45.0;
const AZIMUTHS: [f32; 4] = [315.0, 45.0, 135.0, 225.0];
const BORDER: usize = 6; // cells excluded from scoring, so every method has valid neighbours.
const CROP: usize = 256;

type Cell = [f32; 11]; // z_mean, z_point, mp, mq, E[pp], E[qq], E[pq], truth x4

/// A shading model for one sun azimuth. `pixel_m > 0` selects the overlay's own model (a clamped
/// linear response to metres of rise per screen pixel, default contrast/brightness); `0` is
/// scale-free Lambert shading at a 45 degree sun.
#[derive(Clone, Copy)]
struct Shader {
    l: [f32; 3],
    sin_az: f32,
    cos_az: f32,
    pixel_m: f32,
}

fn shader(azimuth_deg: f32, pixel_m: f32) -> Shader {
    let (a, e) = (azimuth_deg.to_radians(), ALT_DEG.to_radians());
    Shader {
        l: [e.cos() * a.sin(), e.cos() * a.cos(), e.sin()],
        sin_az: a.sin(),
        cos_az: a.cos(),
        pixel_m,
    }
}

/// Brightness of a surface with slope `p` (east) and `q` (north). A negative `pixel_m` selects a
/// candidate soft model: zoom-independent, `tanh` response to true slope, range 0.2..1.0.
fn shade(p: f32, q: f32, s: &Shader) -> f32 {
    if s.pixel_m < 0.0 {
        let facing = -(p * s.sin_az + q * s.cos_az);
        0.2 + 0.8 * 0.5 * ((-s.pixel_m * facing).tanh() + 1.0)
    } else if s.pixel_m > 0.0 {
        let intensity = (-s.pixel_m * (p * s.sin_az + q * s.cos_az)).clamp(-1.0, 1.0);
        ((intensity + 1.0) * 0.5 + 0.2).clamp(0.0, 1.0)
    } else {
        ((-p * s.l[0] - q * s.l[1] + s.l[2]) / (1.0 + p * p + q * q).sqrt()).max(0.0)
    }
}

fn load(path: &Path) -> Vec<f32> {
    let file = std::fs::File::open(path).expect("open tile");
    let mut limits = tiff::decoder::Limits::default();
    limits.decoding_buffer_size = 2 << 30;
    limits.intermediate_buffer_size = 2 << 30;
    let mut decoder = tiff::decoder::Decoder::new(BufReader::new(file))
        .expect("tiff header")
        .with_limits(limits);
    let (w, h) = decoder.dimensions().expect("dimensions");
    assert_eq!((w as usize, h as usize), (N, N), "unexpected tile size");
    let tiff::decoder::DecodingResult::F32(mut z) = decoder.read_image().expect("decode") else {
        panic!("tile is not f32");
    };
    z.par_iter_mut().for_each(|v| {
        if !v.is_finite() || *v < -500.0 || *v > 9000.0 {
            *v = f32::NAN;
        }
    });
    z
}

/// Horn slopes (east `p`, north `q`); NaN wherever a neighbour is missing.
fn horn(z: &[f32], w: usize, h: usize, dx: f32, dy: f32) -> (Vec<f32>, Vec<f32>) {
    let mut p = vec![f32::NAN; w * h];
    let mut q = vec![f32::NAN; w * h];
    p.par_chunks_mut(w)
        .zip(q.par_chunks_mut(w))
        .enumerate()
        .for_each(|(r, (pr, qr))| {
            if r == 0 || r + 1 == h {
                return;
            }
            for c in 1..w - 1 {
                let at = |dr: usize, dc: usize| z[(r + dr - 1) * w + c + dc - 1];
                let (a, b, cc) = (at(0, 0), at(0, 1), at(0, 2));
                let (d, f) = (at(1, 0), at(1, 2));
                let (g, hh, i) = (at(2, 0), at(2, 1), at(2, 2));
                pr[c] = ((cc + 2.0 * f + i) - (a + 2.0 * d + g)) / (8.0 * dx);
                qr[c] = ((a + 2.0 * b + cc) - (g + 2.0 * hh + i)) / (8.0 * dy);
            }
        });
    (p, q)
}

fn shade_grid(z: &[f32], dx: f32, dy: f32, l: &Shader) -> Vec<f32> {
    let (p, q) = horn(z, M, M, dx, dy);
    p.par_iter()
        .zip(q.par_iter())
        .map(|(p, q)| shade(*p, *q, l))
        .collect()
}

fn cells_from(z10: &[f32], p10: &[f32], q10: &[f32], pixel_m: f32) -> Vec<Cell> {
    let lights: Vec<_> = AZIMUTHS.iter().map(|az| shader(*az, pixel_m)).collect();
    (0..M * M)
        .into_par_iter()
        .map(|k| {
            let (r0, c0) = (MARGIN + (k / M) * F, MARGIN + (k % M) * F);
            let (mut sz, mut sp, mut sq, mut spp, mut sqq, mut spq) =
                (0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
            let mut truth = [0f64; 4];
            let mut point = f32::NAN;
            for dr in 0..F {
                for dc in 0..F {
                    let idx = (r0 + dr) * N + c0 + dc;
                    let (z, p, q) = (z10[idx], p10[idx], q10[idx]);
                    if z.is_nan() || p.is_nan() || q.is_nan() {
                        return [f32::NAN; 11];
                    }
                    if dr == F / 2 && dc == F / 2 {
                        point = z;
                    }
                    let (p, q) = (p as f64, q as f64);
                    sz += z as f64;
                    sp += p;
                    sq += q;
                    spp += p * p;
                    sqq += q * q;
                    spq += p * q;
                    for (t, l) in truth.iter_mut().zip(&lights) {
                        *t += shade(p as f32, q as f32, l) as f64;
                    }
                }
            }
            let n = (F * F) as f64;
            [
                (sz / n) as f32,
                point,
                (sp / n) as f32,
                (sq / n) as f32,
                (spp / n) as f32,
                (sqq / n) as f32,
                (spq / n) as f32,
                (truth[0] / n) as f32,
                (truth[1] / n) as f32,
                (truth[2] / n) as f32,
                (truth[3] / n) as f32,
            ]
        })
        .collect()
}

fn blur(z: &[f32], sigma: f32) -> Vec<f32> {
    let radius = (3.0 * sigma).ceil() as isize;
    let kernel: Vec<f32> = (-radius..=radius)
        .map(|i| (-(i * i) as f32 / (2.0 * sigma * sigma)).exp())
        .collect();
    let total: f32 = kernel.iter().sum();
    let mut tmp = vec![f32::NAN; M * M];
    tmp.par_chunks_mut(M).enumerate().for_each(|(r, row)| {
        for c in radius as usize..M - radius as usize {
            let mut s = 0.0;
            for (k, w) in kernel.iter().enumerate() {
                s += w * z[r * M + c + k - radius as usize];
            }
            row[c] = s / total;
        }
    });
    let mut out = vec![f32::NAN; M * M];
    out.par_chunks_mut(M).enumerate().for_each(|(r, row)| {
        if r < radius as usize || r + radius as usize >= M {
            return;
        }
        for c in 0..M {
            let mut s = 0.0;
            for (k, w) in kernel.iter().enumerate() {
                s += w * tmp[(r + k - radius as usize) * M + c];
            }
            row[c] = s / total;
        }
    });
    out
}

fn sharpen(z_mean: &[f32], sigma: f32, lambda: f32) -> Vec<f32> {
    let soft = blur(z_mean, sigma);
    z_mean
        .iter()
        .zip(&soft)
        .map(|(m, s)| m + lambda * (m - s))
        .collect()
}

/// Edge-preserving decimation: each cell averages a 20x20 window of 10 m samples (overlapping
/// its neighbours by half a cell), weighting samples by closeness to the cell's median height.
fn bilateral(z10: &[f32], cells: &[Cell], range_scale: f32) -> Vec<f32> {
    (0..M * M)
        .into_par_iter()
        .map(|k| {
            if cells[k][0].is_nan() {
                return f32::NAN;
            }
            let (r0, c0) = (MARGIN + (k / M) * F, MARGIN + (k % M) * F);
            let mut own = Vec::with_capacity(F * F);
            for dr in 0..F {
                for dc in 0..F {
                    own.push(z10[(r0 + dr) * N + c0 + dc]);
                }
            }
            let mean = own.iter().sum::<f32>() / own.len() as f32;
            let std =
                (own.iter().map(|z| (z - mean).powi(2)).sum::<f32>() / own.len() as f32).sqrt();
            own.sort_by(|a, b| a.total_cmp(b));
            let median = 0.5 * (own[own.len() / 2 - 1] + own[own.len() / 2]);
            let sigma = (range_scale * std).max(2.0);
            let (mut sw, mut sz) = (0f32, 0f32);
            for r in r0 - F / 2..r0 + F + F / 2 {
                for c in c0 - F / 2..c0 + F + F / 2 {
                    let z = z10[r * N + c];
                    if z.is_nan() {
                        continue;
                    }
                    let w = (-(z - median).powi(2) / (2.0 * sigma * sigma)).exp();
                    sw += w;
                    sz += w * z;
                }
            }
            sz / sw
        })
        .collect()
}

/// Expected Lambert shade over the cell's slope distribution, from its mean and covariance,
/// using five unscented-transform points.
fn unscented(cell: &Cell, l: &Shader) -> f32 {
    let (mp, mq) = (cell[2], cell[3]);
    let cpp = (cell[4] - mp * mp).max(0.0);
    let cqq = (cell[5] - mq * mq).max(0.0);
    let cpq = cell[6] - mp * mq;
    let half_trace = 0.5 * (cpp + cqq);
    let spread = (half_trace * half_trace - (cpp * cqq - cpq * cpq))
        .max(0.0)
        .sqrt();
    let (l1, l2) = (
        (half_trace + spread).max(0.0),
        (half_trace - spread).max(0.0),
    );
    let (v1, v2) = if cpq.abs() > 1e-12 {
        let (a, b) = (l1 - cqq, cpq);
        let n = (a * a + b * b).sqrt();
        ((a / n, b / n), (-b / n, a / n))
    } else if cpp >= cqq {
        ((1.0, 0.0), (0.0, 1.0))
    } else {
        ((0.0, 1.0), (1.0, 0.0))
    };
    let k = 3f32.sqrt();
    let (s1, s2) = (k * l1.sqrt(), k * l2.sqrt());
    let at = |dp: f32, dq: f32| shade(mp + dp, mq + dq, l);
    at(0.0, 0.0) / 3.0
        + (at(s1 * v1.0, s1 * v1.1)
            + at(-s1 * v1.0, -s1 * v1.1)
            + at(s2 * v2.0, s2 * v2.1)
            + at(-s2 * v2.0, -s2 * v2.1))
            / 6.0
}

/// Mean-grid shading with its contrast about flat-ground brightness scaled by the cell's
/// sub-cell slope spread.
fn roughness_scaled(base: &[f32], cells: &[Cell], gain: f32, flat: f32) -> Vec<f32> {
    base.iter()
        .zip(cells)
        .map(|(s, c)| {
            let var = (c[4] - c[2] * c[2]).max(0.0) + (c[5] - c[3] * c[3]).max(0.0);
            (flat + (s - flat) * (1.0 + gain * var.sqrt())).clamp(0.0, 1.0)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
struct Score {
    rmse: f64,
    corr: f64,
    /// Local contrast (std of shade minus its 5x5 mean) relative to the truth.
    contrast: f64,
    bias: f64,
}

fn score(truth: &[f32], test: &[f32]) -> Score {
    let (mut n, mut st, mut se, mut stt, mut see, mut ste, mut sq) =
        (0f64, 0f64, 0f64, 0f64, 0f64, 0f64, 0f64);
    let (mut hn, mut ht, mut he) = (0f64, 0f64, 0f64);
    for r in BORDER..M - BORDER {
        for c in BORDER..M - BORDER {
            let (t, e) = (truth[r * M + c] as f64, test[r * M + c] as f64);
            if t.is_nan() || e.is_nan() {
                continue;
            }
            n += 1.0;
            st += t;
            se += e;
            stt += t * t;
            see += e * e;
            ste += t * e;
            sq += (t - e) * (t - e);
            let (mut mt, mut me, mut ok) = (0f64, 0f64, true);
            for dr in 0..5 {
                for dc in 0..5 {
                    let i = (r + dr - 2) * M + c + dc - 2;
                    let (a, b) = (truth[i] as f64, test[i] as f64);
                    if a.is_nan() || b.is_nan() {
                        ok = false;
                    }
                    mt += a / 25.0;
                    me += b / 25.0;
                }
            }
            if ok {
                hn += 1.0;
                ht += (t - mt).powi(2);
                he += (e - me).powi(2);
            }
        }
    }
    let (mt, me) = (st / n, se / n);
    let (vt, ve) = (stt / n - mt * mt, see / n - me * me);
    Score {
        rmse: (sq / n).sqrt(),
        corr: (ste / n - mt * me) / (vt * ve).sqrt(),
        contrast: ((he / hn) / (ht / hn)).sqrt(),
        bias: me - mt,
    }
}

struct Tile {
    name: String,
    z10: Vec<f32>,
    cells: Vec<Cell>,
    dx: f32,
    dy: f32,
    pixel_m: f32,
}

fn prepare(path: &Path, pixel_m: f32) -> Tile {
    let name = path.file_stem().unwrap().to_string_lossy().to_string();
    let lat_north: f64 = name
        .split('n')
        .nth(1)
        .and_then(|s| s.get(..2))
        .and_then(|s| s.parse().ok())
        .expect("tile name like USGS_13_n47w122");
    let lat = (lat_north - 0.5).to_radians();
    let dy = (111_132.0 / 10_800.0) as f32;
    let dx = (111_320.0 * lat.cos() / 10_800.0) as f32;
    let started = std::time::Instant::now();
    let z10 = load(path);
    let (p10, q10) = horn(&z10, N, N, dx, dy);
    let cells = cells_from(&z10, &p10, &q10, pixel_m);
    eprintln!(
        "{name}: decoded and summarised in {:.1}s",
        started.elapsed().as_secs_f64()
    );
    Tile {
        name,
        z10,
        cells,
        dx,
        dy,
        pixel_m,
    }
}

#[derive(Clone, Debug)]
struct Method {
    label: String,
    grids: Vec<Vec<f32>>, // shade per azimuth
}

fn methods(tile: &Tile, sharpen_p: (f32, f32), gain: f32, range_scale: f32) -> Vec<Method> {
    let (dx, dy) = (tile.dx * F as f32, tile.dy * F as f32);
    let lights: Vec<_> = AZIMUTHS
        .iter()
        .map(|az| shader(*az, tile.pixel_m))
        .collect();
    let z_mean: Vec<f32> = tile.cells.iter().map(|c| c[0]).collect();
    let z_point: Vec<f32> = tile.cells.iter().map(|c| c[1]).collect();
    let z_sharp = sharpen(&z_mean, sharpen_p.0, sharpen_p.1);
    let z_bil = bilateral(&tile.z10, &tile.cells, range_scale);
    let from_z = |z: &[f32]| {
        lights
            .iter()
            .map(|l| shade_grid(z, dx, dy, l))
            .collect::<Vec<_>>()
    };
    let mean_shade = from_z(&z_mean);
    vec![
        Method {
            label: "truth".into(),
            grids: (0..4)
                .map(|a| tile.cells.iter().map(|c| c[7 + a]).collect())
                .collect(),
        },
        Method {
            label: "point sample (today's overlay)".into(),
            grids: from_z(&z_point),
        },
        Method {
            label: "box mean".into(),
            grids: mean_shade.clone(),
        },
        Method {
            label: format!(
                "mean + sharpen (sigma {}, lambda {})",
                sharpen_p.0, sharpen_p.1
            ),
            grids: from_z(&z_sharp),
        },
        Method {
            label: format!("mean + roughness gain {gain}"),
            grids: mean_shade
                .iter()
                .map(|s| roughness_scaled(s, &tile.cells, gain, shade(0.0, 0.0, &lights[0])))
                .collect(),
        },
        Method {
            label: "slope moments (unscented)".into(),
            grids: lights
                .iter()
                .map(|l| {
                    tile.cells
                        .iter()
                        .map(|c| {
                            if c[0].is_nan() {
                                f32::NAN
                            } else {
                                unscented(c, l)
                            }
                        })
                        .collect()
                })
                .collect(),
        },
        Method {
            label: format!("bilateral (range {range_scale})"),
            grids: from_z(&z_bil),
        },
    ]
}

fn mean_rmse(tile: &Tile, m: &Method, truth: &Method) -> f64 {
    let _ = tile;
    m.grids
        .iter()
        .zip(&truth.grids)
        .map(|(g, t)| score(t, g).rmse)
        .sum::<f64>()
        / 4.0
}

fn pick<T: Copy>(tile: &Tile, options: &[T], build: impl Fn(T) -> Method) -> T {
    let truth = methods(tile, (1.0, 1.0), 0.0, 0.5).remove(0);
    let mut best = (f64::MAX, options[0]);
    for option in options {
        let rmse = mean_rmse(tile, &build(*option), &truth);
        if rmse < best.0 {
            best = (rmse, *option);
        }
    }
    best.1
}

fn montage(tile: &Tile, all: &[Method], out: &Path) {
    // Crop the most rugged 256-cell window with no missing data.
    let z: Vec<f32> = tile.cells.iter().map(|c| c[0]).collect();
    let mut best = (f64::MIN, 0, 0);
    for r in (0..M - CROP).step_by(64) {
        for c in (0..M - CROP).step_by(64) {
            let (mut n, mut s, mut ss, mut bad) = (0f64, 0f64, 0f64, false);
            for rr in (r..r + CROP).step_by(4) {
                for cc in (c..c + CROP).step_by(4) {
                    let v = z[rr * M + cc] as f64;
                    bad |= v.is_nan();
                    n += 1.0;
                    s += v;
                    ss += v * v;
                }
            }
            let std = (ss / n - (s / n).powi(2)).sqrt();
            if !bad && std > best.0 {
                best = (std, r, c);
            }
        }
    }
    let (_, r0, c0) = best;
    let scale = 2;
    let panel = CROP * scale;
    // Row 1: truth, point, mean, bilateral. Row 2: truth, sharpen, roughness, unscented.
    let order = [0usize, 1, 2, 6, 0, 3, 4, 5];
    let mut img = image::GrayImage::new((panel * 4) as u32, (panel * 2) as u32);
    for (slot, &mi) in order.iter().enumerate() {
        let grid = &all[mi].grids[0];
        let (ox, oy) = ((slot % 4) * panel, (slot / 4) * panel);
        for y in 0..panel {
            for x in 0..panel {
                let v = grid[(r0 + y / scale) * M + c0 + x / scale];
                let g = if v.is_nan() {
                    0
                } else {
                    (v.clamp(0.0, 1.0) * 255.0) as u8
                };
                img.put_pixel((ox + x) as u32, (oy + y) as u32, image::Luma([g]));
            }
        }
    }
    img.save(out).expect("save montage");
    eprintln!(
        "{}: crop at cell row {r0}, col {c0} -> {}",
        tile.name,
        out.display()
    );
}

fn main() {
    let mut args = std::env::args().skip(1);
    let out_dir = PathBuf::from(
        args.next()
            .expect("usage: overview_compare <out_dir> <lambert|app:PIXEL_M> <tile.tif>..."),
    );
    let model = args
        .next()
        .expect("model: lambert or app:<metres per pixel>");
    let pixel_m: f32 = if let Some(m) = model.strip_prefix("app:") {
        m.parse().expect("metres per pixel")
    } else if let Some(k) = model.strip_prefix("soft:") {
        -k.parse::<f32>().expect("soft gain")
    } else {
        0.0
    };
    std::fs::create_dir_all(&out_dir).expect("out dir");
    let tiles: Vec<PathBuf> = args.map(PathBuf::from).collect();
    assert!(!tiles.is_empty(), "give at least one tile");

    let fit = prepare(&tiles[0], pixel_m);
    let sharpen_options: Vec<(f32, f32)> = [1.0f32, 2.0]
        .iter()
        .flat_map(|s| [0.5f32, 1.0, 2.0, 3.0].map(|l| (*s, l)))
        .collect();
    let sharpen_p = pick(&fit, &sharpen_options, |p| {
        methods(&fit, p, 0.0, 0.5).remove(3)
    });
    let gain_options = [0.5f32, 1.0, 2.0, 4.0, 8.0, 16.0];
    let gain = pick(&fit, &gain_options, |g| {
        methods(&fit, sharpen_p, g, 0.5).remove(4)
    });
    let range_options = [0.3f32, 0.6, 1.0];
    let range_scale = pick(&fit, &range_options, |r| {
        methods(&fit, sharpen_p, gain, r).remove(6)
    });
    eprintln!(
        "tuned on {}: sharpen {sharpen_p:?}, roughness gain {gain}, bilateral range {range_scale}",
        fit.name
    );

    let mut report = Vec::new();
    let mut tiles_data = vec![fit];
    for path in &tiles[1..] {
        tiles_data.push(prepare(path, pixel_m));
    }
    for tile in &tiles_data {
        let all = methods(tile, sharpen_p, gain, range_scale);
        let truth = &all[0];
        println!("\n### {}\n", tile.name);
        println!("| method | RMSE | correlation | local contrast vs truth | bias |");
        println!("|---|---|---|---|---|");
        let mut rows = Vec::new();
        for m in &all[1..] {
            let scores: Vec<Score> = m
                .grids
                .iter()
                .zip(&truth.grids)
                .map(|(g, t)| score(t, g))
                .collect();
            let avg =
                |f: fn(&Score) -> f64| scores.iter().map(f).sum::<f64>() / scores.len() as f64;
            let s = Score {
                rmse: avg(|s| s.rmse),
                corr: avg(|s| s.corr),
                contrast: avg(|s| s.contrast),
                bias: avg(|s| s.bias),
            };
            println!(
                "| {} | {:.4} | {:.4} | {:.3} | {:+.4} |",
                m.label, s.rmse, s.corr, s.contrast, s.bias
            );
            rows.push(serde_json::json!({ "method": m.label, "score": s }));
        }
        report.push(serde_json::json!({ "tile": tile.name, "methods": rows }));
        montage(
            tile,
            &all,
            &out_dir.join(format!(
                "{}_{}_montage.png",
                tile.name,
                model.replace(':', "")
            )),
        );
    }
    std::fs::write(
        out_dir.join("results.json"),
        serde_json::to_vec_pretty(&serde_json::json!({
            "model": model, "tuned_on": tiles_data[0].name, "sharpen": [sharpen_p.0, sharpen_p.1],
            "roughness_gain": gain, "bilateral_range": range_scale, "tiles": report
        }))
        .unwrap(),
    )
    .unwrap();
}
