use super::grid::{hex_to_latlon_global, latlon_to_hex_global};
use crate::jobs::SiteFinderResult;
use rayon::prelude::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// Child-to-parent radius ratio used by recursive Site Finder scans.
///
/// At 1/2 resolution, a center child and its six immediate neighbors fully
/// cover the parent hex. Adjacent parent clusters overlap at their boundary
/// children, which callers can deduplicate by child-grid coordinate.
pub const SUBDIVISION_RESOLUTION_RATIO: f64 = 0.5;

/// Retains only the requested leaders, preserving input order for score ties.
/// This avoids copying and sorting every retained candidate on a UI frame.
pub fn top_site_results<'a>(
    results: impl IntoIterator<Item = &'a SiteFinderResult>,
    limit: usize,
) -> Vec<SiteFinderResult> {
    // Hard cap keeps the insertion-sorted list cheap even if a caller asks for far more.
    let limit = limit.min(100);
    let mut best: Vec<SiteFinderResult> = Vec::with_capacity(limit);
    if limit == 0 {
        return best;
    }
    for result in results {
        if !result.score.is_finite()
            || (best.len() == limit && result.score <= best[limit - 1].score)
        {
            continue;
        }
        let position = best
            .iter()
            .position(|kept| kept.score < result.score)
            .unwrap_or(best.len());
        best.insert(position, result.clone());
        if best.len() > limit {
            best.pop();
        }
    }
    best
}

/// Centers of the seven child hexes in a nested cluster at half the parent's
/// resolution: one centered on the parent and its six immediate neighbors.
pub fn subdivide_hex(lat: f64, lon: f64, parent_res_m: f64) -> Vec<(f64, f64)> {
    let child_res = parent_res_m * SUBDIVISION_RESOLUTION_RATIO;
    const CHILD_OFFSETS: [(i32, i32); 7] =
        [(0, 0), (1, 0), (1, -1), (0, -1), (-1, 0), (-1, 1), (0, 1)];

    // Children are cells of the global lattice at the child resolution, so they bin the same way
    // coverage filtering and cluster suppression do. A lattice-aligned parent center is itself a
    // child-lattice center (axial (2q, 2r) at half resolution).
    let (center_q, center_r) = latlon_to_hex_global(lat, lon, child_res);
    CHILD_OFFSETS
        .into_iter()
        .map(|(q, r)| hex_to_latlon_global(center_q + q, center_r + r, child_res))
        .collect()
}

/// Best-site cluster suppression, recomputable at any time from `base_score`.
///
/// Every site keeps `score = base_score` unless a higher-scoring site sits
/// within `radius` hex steps. Suppression is smooth in distance —
/// smoothstep from full effect adjacent to zero just past the radius, so
/// donut-shaped suppression rings form around each local best site — and the
/// strongest single suppressor wins, which is continuous across basin
/// boundaries.
///
/// `jealousy` (0..=1) blends what it takes to suppress a neighbor:
///
/// - 0.0: proportional to the relative score gap ((s_best - s) / s_best).
///   Real scans often score neighboring cells within a fraction of a percent
///   of each other, so this end barely changes the picture.
/// - 1.0: winner-take-all. *Any* better site within the radius suppresses
///   this one by the full distance falloff, regardless of how small the gap
///   is — only each neighborhood's single best site keeps its score, so the
///   true peaks pop out of an otherwise uniform "goodish" plateau.
///
/// Exact ties survive together at any jealousy (neither beats the other).
pub fn apply_cluster_suppression(results: &mut [SiteFinderResult], radius: u32, jealousy: f32) {
    apply_cluster_suppression_cancellable(results, radius, jealousy, None);
}

/// Same as [`apply_cluster_suppression`], but checks `cancellation` between resolution tiers
/// and per site. When cancelled, scores are left partly updated, so callers must discard the
/// results rather than display them.
pub fn apply_cluster_suppression_cancellable(
    results: &mut [SiteFinderResult],
    radius: u32,
    jealousy: f32,
    cancellation: Option<(&AtomicU64, u64)>,
) {
    for res in results.iter_mut() {
        res.score = res.base_score;
        res.diversity = None;
    }
    if radius == 0 || results.is_empty() {
        return;
    }
    let n = radius as i32;
    let jealousy = jealousy.clamp(0.0, 1.0);

    // Recursion scans mix resolutions; hex adjacency only makes sense within
    // one resolution tier, so suppress within each tier independently.
    let mut tiers: std::collections::HashMap<u64, Vec<usize>> = std::collections::HashMap::new();
    for (i, res) in results.iter().enumerate() {
        tiers.entry(res.resolution_m.to_bits()).or_default().push(i);
    }

    // Axial-neighbor directions, in the ring-walk order used below.
    const DIRS: [(i32, i32); 6] = [(1, 0), (1, -1), (0, -1), (-1, 0), (-1, 1), (0, 1)];

    for indices in tiers.values() {
        if cancellation.is_some_and(|(flag, version)| flag.load(Ordering::Relaxed) != version) {
            return;
        }
        let coords: Vec<(i32, i32)> = indices
            .iter()
            .map(|&i| latlon_to_hex_global(results[i].lat, results[i].lon, results[i].resolution_m))
            .collect();

        // Dense grid over the tier's bounding box: the ring scan below hits it
        // hard enough that HashMap lookups would dominate. Fall back to a map
        // if stray coordinates would make the box absurd.
        let (mut q_min, mut q_max, mut r_min, mut r_max) = (i32::MAX, i32::MIN, i32::MAX, i32::MIN);
        for &(q, r) in &coords {
            q_min = q_min.min(q);
            q_max = q_max.max(q);
            r_min = r_min.min(r);
            r_max = r_max.max(r);
        }
        let w = (q_max - q_min + 1) as i64;
        let h = (r_max - r_min + 1) as i64;
        let use_dense = w * h <= 8_000_000;
        let mut dense = if use_dense {
            vec![f32::NEG_INFINITY; (w * h) as usize]
        } else {
            Vec::new()
        };
        let mut sparse: std::collections::HashMap<(i32, i32), f32> =
            std::collections::HashMap::new();
        for (k, &i) in indices.iter().enumerate() {
            let (q, r) = coords[k];
            let s = results[i].base_score;
            if use_dense {
                let cell = &mut dense[((r - r_min) as i64 * w + (q - q_min) as i64) as usize];
                *cell = cell.max(s);
            } else {
                let cell = sparse.entry((q, r)).or_insert(f32::NEG_INFINITY);
                *cell = cell.max(s);
            }
        }
        let at = |q: i32, r: i32| -> f32 {
            if use_dense {
                if q < q_min || q > q_max || r < r_min || r > r_max {
                    f32::NEG_INFINITY
                } else {
                    dense[((r - r_min) as i64 * w + (q - q_min) as i64) as usize]
                }
            } else {
                sparse.get(&(q, r)).copied().unwrap_or(f32::NEG_INFINITY)
            }
        };

        let results_ref: &[SiteFinderResult] = results;
        let new_scores: Vec<(f32, Option<crate::jobs::SiteDiversityCalculation>)> = indices
            .par_iter()
            .enumerate()
            .map(|(k, &i)| {
                let base = results_ref[i].base_score;
                if cancellation
                    .is_some_and(|(flag, version)| flag.load(Ordering::Relaxed) != version)
                {
                    return (base, None);
                }
                // Non-positive scores are left alone: the relative gap divides by the
                // neighbor's score, which only makes sense for positive scores.
                if base <= 0.0 {
                    return (base, None);
                }
                let (q0, r0) = coords[k];
                let mut supp: f32 = 0.0;
                let mut explanation = None;
                // Walk outward ring by ring. Falloff shrinks with distance and
                // contrast is capped at 1, so once falloff(d) can't beat the
                // suppression already found, no farther ring can either.
                for d in 1..=n {
                    let t = 1.0 - d as f32 / (n as f32 + 1.0);
                    let falloff = t * t * (3.0 - 2.0 * t);
                    if falloff <= supp {
                        break;
                    }
                    let mut q = q0 + DIRS[4].0 * d;
                    let mut r = r0 + DIRS[4].1 * d;
                    for dir in DIRS {
                        for _ in 0..d {
                            let s = at(q, r);
                            if s > base {
                                let gap = ((s - base) / s).clamp(0.0, 1.0);
                                // Blend from gap-proportional to winner-take-all.
                                let contrast = gap + jealousy * (1.0 - gap);
                                let candidate = falloff * contrast;
                                if candidate > supp {
                                    supp = candidate;
                                    explanation = Some(crate::jobs::SiteDiversityCalculation {
                                        radius,
                                        jealousy,
                                        neighbor_score: s,
                                        neighbor_hex: [q, r],
                                        distance: d as u32,
                                        falloff,
                                        contrast,
                                        factor: 1.0 - supp,
                                    });
                                }
                            }
                            q += dir.0;
                            r += dir.1;
                        }
                    }
                }
                (base * (1.0 - supp), explanation)
            })
            .collect();

        for (k, &i) in indices.iter().enumerate() {
            results[i].score = new_scores[k].0;
            results[i].diversity = new_scores[k].1;
        }
    }
}
