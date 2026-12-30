//! Conditional height sensitivity with the other sites held at their fitted settings.
use super::{Candidate, Grid, HeightSearch, HeightSpan, Observation, SiteCandidates, SiteFit};

const NEAR_BEST_DB: f64 = 1.0;

/// For absolute error at a fixed gain, a median outgoing residual is an
/// optimal continuous TX adjustment. Check its two discrete neighbors.
fn minimum_error(
    gains: &[f64],
    powers: &[f64],
    base: Candidate,
    incoming: &[f64],
    outgoing: &[f64],
) -> f64 {
    let median = outgoing.get(outgoing.len() / 2).copied().unwrap_or(0.0);
    let error = |values: &[f64], delta: f64| values.iter().map(|v| (v - delta).abs()).sum::<f64>();
    let mut best = f64::INFINITY;
    for gain in gains {
        let delta = gain - base.gain_dbi;
        let rx = error(incoming, delta);
        let j = powers.partition_point(|&p| p < base.tx_dbm + median - delta);
        for power in &powers[j.saturating_sub(1)..(j + 1).min(powers.len())] {
            best = best.min(rx + error(outgoing, delta + (power - base.tx_dbm)));
        }
    }
    best / (incoming.len() + outgoing.len()) as f64
}

fn near_best(scores: &[(f64, f64)], best: f64, grid: &Grid) -> Option<HeightSpan> {
    let mut heights = scores
        .iter()
        .filter(|s| s.1 <= best + NEAR_BEST_DB)
        .map(|s| s.0);
    let low_m = heights.next()?;
    let mut high_m = low_m;
    let mut count = 1;
    for h in heights {
        high_m = h;
        count += 1;
    }
    Some(HeightSpan {
        low_m,
        high_m,
        count,
        touches_limit: low_m <= grid.heights[0] || high_m >= grid.heights[grid.heights.len() - 1],
    })
}

pub(super) fn evaluate(
    options: &[SiteCandidates],
    fitted: &[Candidate],
    observations: &[Observation],
    grid: &Grid,
    height_search: HeightSearch,
    canceled: &dyn Fn() -> bool,
    mut predict: impl FnMut(usize, Candidate, usize, Candidate) -> Option<f64>,
) -> Result<Vec<SiteFit>, String> {
    let mut links = vec![Vec::new(); fitted.len()];
    let mut result = vec![SiteFit::default(); fitted.len()];
    for &o in observations {
        if canceled() {
            return Err("Solver canceled.".into());
        }
        let predicted = predict(o.source, fitted[o.source], o.target, fitted[o.target])
            .filter(|v| v.is_finite())
            .ok_or("A fitted path is unavailable.")?;
        for i in [o.source, o.target] {
            links[i].push(o);
            result[i].excess_db += predicted - o.rssi_dbm;
        }
        result[o.source].power_fitted = !grid.powers.is_empty();
    }
    let mut heights = grid.heights.clone();
    if height_search == HeightSearch::RoofsAndTowers {
        heights.extend((3..=91).map(|k| k as f64 * 0.5));
    }
    for (i, site) in result.iter_mut().enumerate() {
        if links[i].is_empty() {
            continue;
        }
        let base = fitted[i];
        site.excess_db /= links[i].len() as f64;
        site.gain_fitted = !grid.gains.is_empty();
        if let Some((power, gain)) = grid.preferred {
            site.outside_preference = (site.power_fitted
                && !(power.min..=power.max).contains(&base.tx_dbm))
                || (site.gain_fitted && !(gain.min..=gain.max).contains(&base.gain_dbi));
        }
        let choices = &options[i];
        // A separate surface trial or an assumed mast does not imply a
        // searchable range above that surface.
        if choices.mounts.len() < 2 || base.height_reference != choices.mounts[0].height_reference {
            continue;
        }
        let mut trials = heights.clone();
        trials.extend([base.height_m, choices.mounts[0].height_m]);
        trials.sort_unstable_by(f64::total_cmp);
        trials.dedup();
        let mut scores = Vec::new();
        let mut preferred_scores = Vec::new();
        let mut best = f64::INFINITY;
        // Fixed fields (including power without outgoing evidence) stay
        // fixed in both sweeps. Reuse each prediction for the second score.
        let preferred = grid
            .preferred
            .filter(|_| site.power_fitted || site.gain_fitted);
        site.compared_preferences = preferred.is_some();
        let in_band = |values: &[f64], range: super::Range, active: bool| {
            if active {
                values.partition_point(|&v| v < range.min)
                    ..values.partition_point(|&v| v <= range.max)
            } else {
                0..values.len()
            }
        };
        let bands = preferred.map(|(power, gain)| {
            (
                &choices.powers[in_band(&choices.powers, power, site.power_fitted)],
                &choices.gains[in_band(&choices.gains, gain, site.gain_fitted)],
            )
        });
        let mut incoming = Vec::new();
        let mut outgoing = Vec::new();
        'mount: for height_m in trials {
            let mount = Candidate { height_m, ..base };
            incoming.clear();
            outgoing.clear();
            for o in &links[i] {
                if canceled() {
                    return Err("Solver canceled.".into());
                }
                let (tx, rx, errors) = if i == o.source {
                    (mount, fitted[o.target], &mut outgoing)
                } else {
                    (fitted[o.source], mount, &mut incoming)
                };
                let Some(value) = predict(o.source, tx, o.target, rx).filter(|v| v.is_finite())
                else {
                    continue 'mount;
                };
                errors.push(o.rssi_dbm - value);
            }
            outgoing.sort_unstable_by(f64::total_cmp);
            let error = minimum_error(&choices.gains, &choices.powers, base, &incoming, &outgoing);
            best = best.min(error);
            scores.push((height_m, error));
            if let Some((powers, gains)) = bands {
                preferred_scores.push((
                    height_m,
                    minimum_error(gains, powers, base, &incoming, &outgoing),
                ));
            }
        }
        site.heights = near_best(&scores, best, grid);
        site.preferred_heights = near_best(&preferred_scores, best, grid);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::super::{RadioFit, Range, Settings, site_candidates, site_evidence};
    use super::*;

    #[test]
    fn height_sweep_refits_the_radio_and_omits_incomplete_mounts() {
        let settings = Settings {
            height_search: HeightSearch::Custom,
            height: Range {
                min: 1.,
                max: 5.,
                step: 1.,
            },
            radio_fit: RadioFit::Power,
            power: Range {
                min: 22.,
                max: 24.,
                step: 2.,
            },
            allow_exceptions: true,
            ..Default::default()
        };
        let grid = settings.candidates().unwrap();
        let base = Candidate {
            height_m: 2.,
            height_reference: Default::default(),
            tx_dbm: 22.,
            gain_dbi: 5.,
        };
        let observations = [1, 2].map(|target| Observation {
            source: 0,
            target,
            rssi_dbm: -90.,
        });
        let evidence = site_evidence(4, &observations);
        let options: Vec<_> = evidence
            .iter()
            .map(|e| site_candidates(&grid, base, e, false, false))
            .collect();
        let predict = |_, a: Candidate, j, _| match a.height_m as usize {
            1 => Some(-92.), // A power adjustment can fit this height exactly.
            2 => Some(-89.), // Just inside the tolerance.
            3 if j == 2 => None,
            3 | 4 => Some(-90.),
            _ => Some(-88.),
        };
        let report = evaluate(
            &options,
            &[base; 4],
            &observations,
            &grid,
            settings.height_search,
            &|| false,
            predict,
        )
        .unwrap();
        assert_eq!(
            report[0].heights,
            Some(HeightSpan {
                low_m: 1.,
                high_m: 5.,
                count: 4,
                touches_limit: true
            })
        );
        assert_eq!(
            report[0].preferred_heights,
            Some(HeightSpan {
                low_m: 1.,
                high_m: 4.,
                count: 3,
                touches_limit: true
            })
        );
        assert!(report[0].power_fitted);
        assert!(!report[0].gain_fitted);
        assert_eq!(report[0].excess_db, 1.);
        assert!(!report[1].power_fitted);
        assert!(report[3].heights.is_none());
        assert!(
            evaluate(
                &options,
                &[base; 4],
                &observations,
                &grid,
                settings.height_search,
                &|| true,
                predict
            )
            .is_err()
        );
    }
}
