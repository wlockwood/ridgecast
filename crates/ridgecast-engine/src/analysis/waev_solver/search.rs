use super::{Candidate, HeightSearch, Observation, Range, SearchResult, SiteCandidates};

// Blend absolute and Huber loss equally. Around zero the absolute term
// rewards exact matches while the smooth term reduces sensitivity to small
// changes in a reading. Beyond 4 dB the slope stays at one.
fn signal_cost(residuals: &[f64], delta: f64) -> f64 {
    residuals
        .iter()
        .map(|r| {
            let d = (r - delta).abs();
            if d < 4.0 {
                d * (0.5 + d / 16.0)
            } else {
                d - 1.0
            }
        })
        .sum()
}

// One penalty per site, independent of how many observations it has.
// The scales are fitting preferences, not measurement uncertainties.
fn radio_cost(
    value: f64,
    current: f64,
    preferred: Option<Range>,
    scale: f64,
    peer_count: usize,
) -> f64 {
    let penalty = |delta: f64| 2.0 * (delta / scale).powi(2);
    let change = penalty(value - current);
    match preferred {
        // Within the preferred band, a weak preference for the configured
        // value breaks power/gain ties on outgoing-only sites.
        Some(band) => {
            // A single path can trade height against radio settings. Give
            // small departures extra cost until another peer constrains it.
            let departure = (value - value.clamp(band.min, band.max)).abs();
            let sparse = if peer_count == 1 {
                1.25 * departure
            } else {
                0.0
            };
            0.1 * change + sparse + penalty(departure)
        }
        None => change,
    }
}

/// At fixed gain the loss plus the power penalty is convex. Compare adjacent
/// sorted powers to find its discrete minimum, including off-grid current power.
fn best_power(
    powers: &[f64],
    current: f64,
    outgoing: &[f64],
    gain_delta: f64,
    preferred: Option<Range>,
    peer_count: usize,
) -> (f64, f64) {
    if powers.len() == 1 {
        return (
            powers[0],
            signal_cost(outgoing, gain_delta + (powers[0] - current)),
        );
    }
    let cost = |i: usize| {
        signal_cost(outgoing, gain_delta + (powers[i] - current))
            + radio_cost(powers[i], current, preferred, 6.0, peer_count)
    };
    let mut left = 0;
    let mut right = powers.len() - 1;
    while left < right {
        let mid = left + (right - left) / 2;
        let difference = cost(mid + 1) - cost(mid);
        if difference < 0.0
            || (difference == 0.0
                && (powers[mid + 1] - current).abs() < (powers[mid] - current).abs())
        {
            left = mid + 1;
        } else {
            right = mid;
        }
    }
    (powers[left], cost(left))
}

#[test]
fn power_search_matches_exhaustive_regularized_score() {
    let powers = [10.0, 12.0, 14.0, 16.0, 17.3, 18.0, 20.0];
    let residuals = [-20.0, -4.5, -3.1, -0.1, 1.0, 1.0, 2.8, 18.0];
    for end in 0..=residuals.len() {
        for start in 0..=end {
            let outgoing = &residuals[start..end];
            for gain in [-4.0, -0.5, 0.0, 2.0, 4.5] {
                for preferred in [
                    None,
                    Some(Range {
                        min: 16.0,
                        max: 19.0,
                        step: 0.5,
                    }),
                ] {
                    let score = |p| {
                        signal_cost(outgoing, gain + (p - 17.3))
                            + radio_cost(p, 17.3, preferred, 6.0, 1)
                    };
                    let expected = powers
                        .iter()
                        .copied()
                        .map(score)
                        .fold(f64::INFINITY, f64::min);
                    let (power, cost) = best_power(&powers, 17.3, outgoing, gain, preferred, 1);
                    assert!((cost - expected).abs() < 1e-9);
                    assert_eq!(cost, score(power));
                }
            }
        }
    }
}

fn change_rank(start: Candidate, trial: Candidate) -> (u8, bool, f64, f64) {
    let mount_changed =
        trial.height_m != start.height_m || trial.height_reference != start.height_reference;
    (
        u8::from(mount_changed)
            + u8::from(trial.tx_dbm != start.tx_dbm)
            + u8::from(trial.gain_dbi != start.gain_dbi),
        trial.height_reference != start.height_reference,
        (trial.height_m - start.height_m).abs(),
        (trial.tx_dbm - start.tx_dbm).abs() + (trial.gain_dbi - start.gain_dbi).abs(),
    )
}

/// Coordinate descent over sites. Within each site jointly minimize the
/// regularized score over mounting options, transmit power and gain. The predictor must
/// include TX power at the source and antenna gain at both ends additively.
pub(super) fn search(
    candidates: &[SiteCandidates],
    observations: &[Observation],
    max_passes: usize,
    height_search: HeightSearch,
    canceled: &dyn Fn() -> bool,
    mut predict: impl FnMut(usize, Candidate, usize, Candidate) -> Option<f64>,
) -> Result<SearchResult, String> {
    if observations.is_empty()
        || candidates
            .iter()
            .any(|s| s.mounts.is_empty() || s.powers.is_empty() || s.gains.is_empty())
        || observations.iter().any(|o| {
            o.source >= candidates.len()
                || o.target >= candidates.len()
                || o.source == o.target
                || !o.rssi_dbm.is_finite()
        })
    {
        return Err("No usable matched directional RSSI observations or candidates.".into());
    }
    let mut incident = vec![Vec::new(); candidates.len()];
    for &o in observations {
        incident[o.source].push(o);
        incident[o.target].push(o);
    }
    // Let sites constrained by many paths move before a leaf can absorb
    // the entire discrepancy on its only path.
    let mut order: Vec<_> = (0..candidates.len())
        .filter(|&i| !incident[i].is_empty())
        .collect();
    order.sort_by_key(|&i| std::cmp::Reverse(incident[i].len()));
    let mut fitted: Vec<_> = candidates.iter().map(|site| site.mounts[0]).collect();
    let mean_error =
        |values: &[Candidate],
         predict: &mut dyn FnMut(usize, Candidate, usize, Candidate) -> Option<f64>|
         -> Result<f64, String> {
            let mut total = 0.0;
            for o in observations {
                if canceled() {
                    return Err("Solver canceled.".into());
                }
                let prediction = predict(o.source, values[o.source], o.target, values[o.target])
                    .filter(|v| v.is_finite())
                    .ok_or(
                        "A measured link that passed the starting check could not be re-evaluated.",
                    )?;
                total += (prediction - o.rssi_dbm).abs();
            }
            Ok(total / observations.len() as f64)
        };
    let initial_mean_absolute_error_db = mean_error(&fitted, &mut predict)?;
    let mut passes = 0;
    for _ in 0..max_passes {
        let mut changed = false;
        passes += 1;
        for &site in &order {
            let options = &candidates[site];
            let start = options.mounts[0];
            let mut best = fitted[site];
            let mut best_score = f64::INFINITY;
            let mut incoming = Vec::new();
            let mut outgoing = Vec::new();
            let mut try_mount = |mount: Candidate, best: &mut Candidate| -> Result<(), String> {
                incoming.clear();
                outgoing.clear();
                for o in &incident[site] {
                    if canceled() {
                        return Err("Solver canceled.".into());
                    }
                    let sending = o.source == site;
                    let (a, b) = if sending {
                        (mount, fitted[o.target])
                    } else {
                        (fitted[o.source], mount)
                    };
                    let Some(value) = predict(o.source, a, o.target, b).filter(|v| v.is_finite())
                    else {
                        // Reject the entire mount if even one measured path is lost.
                        return Ok(());
                    };
                    let residuals = if sending {
                        &mut outgoing
                    } else {
                        &mut incoming
                    };
                    residuals.push(o.rssi_dbm - value);
                }
                // Reduce the tower preference only as independent peers accumulate.
                // Reciprocal readings from a single peer keep the full cost.
                let cost = height_search.preference_cost(start.height_m, mount.height_m)
                    / options.peer_count.clamp(1, 4) as f64;
                for &gain_dbi in &options.gains {
                    if canceled() {
                        return Err("Solver canceled.".into());
                    }
                    let gain_delta = gain_dbi - start.gain_dbi;
                    let gain_penalty = if options.gains.len() > 1 {
                        radio_cost(
                            gain_dbi,
                            start.gain_dbi,
                            options.preferred.map(|r| r.1),
                            3.0,
                            options.peer_count,
                        )
                    } else {
                        0.0
                    };
                    let fixed = cost + signal_cost(&incoming, gain_delta) + gain_penalty;
                    if fixed > best_score + 1e-9 {
                        continue;
                    }
                    let (tx_dbm, outgoing_cost) = best_power(
                        &options.powers,
                        start.tx_dbm,
                        &outgoing,
                        gain_delta,
                        options.preferred.map(|r| r.0),
                        options.peer_count,
                    );
                    let score = fixed + outgoing_cost;
                    let trial = Candidate {
                        tx_dbm,
                        gain_dbi,
                        ..mount
                    };
                    if score + 1e-9 < best_score
                        || ((score - best_score).abs() <= 1e-9
                            && change_rank(start, trial) < change_rank(start, *best))
                    {
                        *best = trial;
                        best_score = score;
                    }
                }
                Ok(())
            };
            for &mount in &options.mounts {
                try_mount(mount, &mut best)?;
            }
            if height_search == HeightSearch::RoofsAndTowers && options.mounts.len() > 1 {
                // Keep any previous refinement eligible on later passes.
                let prior = fitted[site];
                if prior.height_reference == start.height_reference {
                    try_mount(
                        Candidate {
                            height_m: prior.height_m,
                            ..start
                        },
                        &mut best,
                    )?;
                }
                if best.height_reference == start.height_reference {
                    let center = best.height_m;
                    for offset in [-1.5, -1.0, -0.5, 0.5, 1.0, 1.5] {
                        let height_m = center + offset;
                        if (1.5..=45.72).contains(&height_m) {
                            try_mount(Candidate { height_m, ..start }, &mut best)?;
                        }
                    }
                }
            }
            if !best_score.is_finite() {
                return Err("No mounting option retained every measured path.".into());
            }
            changed |= fitted[site] != best;
            fitted[site] = best;
        }
        if !changed {
            break;
        }
    }
    Ok(SearchResult {
        mean_absolute_error_db: mean_error(&fitted, &mut predict)?,
        fitted,
        passes,
        initial_mean_absolute_error_db,
    })
}
