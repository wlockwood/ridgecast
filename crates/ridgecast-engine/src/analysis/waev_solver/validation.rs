//! Grouped validation and measurement diagnostics for the Waev solver.

use super::{Candidate, Observation, Settings, SiteCandidates, search};
use std::collections::{BTreeMap, HashSet};

#[derive(Clone, Copy, Debug, Default)]
pub struct HeightAgreement {
    pub comparable_folds: usize,
    pub agreeing_folds: usize,
}

#[derive(Debug)]
pub struct FitValidation {
    pub directions: usize,
    pub current_mae_db: f64,
    pub fitted_mae_db: f64,
    pub receiver_adjusted_mae_db: Option<f64>,
    pub attenuation_mae_db: Option<f64>,
    pub(crate) height_agreement: Vec<HeightAgreement>,
}

/// All three values use the original antenna locations, heights, and radio settings.
pub(super) struct LossTerms {
    pub current_rsl_dbm: f64,
    pub terrain_excess_db: f64,
    pub clutter_loss_db: f64,
}

pub(super) struct Inputs<'a> {
    pub observations: &'a [Observation],
    pub current: &'a [Candidate],
    pub fitted: &'a [Candidate],
    pub loss_terms: Option<&'a [LossTerms]>,
    pub settings: Settings,
}

pub(crate) fn unordered_pair<T: Ord + Copy>(a: T, b: T) -> (T, T) {
    (a.min(b), a.max(b))
}

pub(crate) fn assign_folds<T>(groups: &mut BTreeMap<T, usize>) -> usize {
    let folds = groups.len().min(5);
    for (index, group) in groups.values_mut().enumerate() {
        *group = index % folds;
    }
    folds
}

fn pair_groups(observations: &[Observation]) -> (Vec<usize>, usize) {
    let pair = |o: &Observation| unordered_pair(o.source, o.target);
    let mut groups: BTreeMap<_, _> = observations.iter().map(|o| (pair(o), 0)).collect();
    let folds = assign_folds(&mut groups);
    (
        observations.iter().map(|o| groups[&pair(o)]).collect(),
        folds,
    )
}

fn receiver_offsets(
    site_count: usize,
    training: impl Iterator<Item = (Observation, f64)>,
) -> Vec<Option<f64>> {
    let mut residuals = vec![Vec::new(); site_count];
    let mut peers = vec![HashSet::new(); site_count];
    for (observation, predicted) in training {
        peers[observation.target].insert(observation.source);
        residuals[observation.target].push(observation.rssi_dbm - predicted);
    }
    residuals
        .into_iter()
        .zip(peers)
        .map(|(mut values, peers)| {
            if peers.len() < 4 {
                return None;
            }
            values.sort_unstable_by(f64::total_cmp);
            let median = values[(values.len() - 1) / 2].midpoint(values[values.len() / 2]);
            let count = peers.len() as f64;
            Some((median * count / (count + 8.0)).clamp(-12.0, 12.0))
        })
        .collect()
}

/// The empirical comparison only changes excess loss. Free-space loss and
/// existing below-free-space model results are retained.
fn adjusted_signal(terms: &LossTerms, (terrain, clutter): (f64, f64)) -> f64 {
    terms.current_rsl_dbm
        + (1.0 - terrain) * terms.terrain_excess_db
        + (1.0 - clutter) * terms.clutter_loss_db
}

fn attenuation_factors(
    observations: &[Observation],
    terms: &[LossTerms],
    groups: &[usize],
    held_out: usize,
    canceled: &dyn Fn() -> bool,
) -> Result<(f64, f64), String> {
    let mut best = (1.0, 1.0);
    let mut lowest = f64::INFINITY;
    for terrain in 0..=15 {
        for clutter in 0..=15 {
            if canceled() {
                return Err("Solver canceled.".into());
            }
            let factors = (terrain as f64 / 10.0, clutter as f64 / 10.0);
            let error = observations
                .iter()
                .zip(terms)
                .zip(groups)
                .filter(|(_, group)| **group != held_out)
                .map(|((obs, terms), _)| (obs.rssi_dbm - adjusted_signal(terms, factors)).abs())
                .sum::<f64>();
            let distance = |(a, b): (f64, f64)| (a - 1.0).abs() + (b - 1.0).abs();
            if error < lowest || (error == lowest && distance(factors) < distance(best)) {
                best = factors;
                lowest = error;
            }
        }
    }
    Ok(best)
}

pub(super) fn evaluate(
    inputs: Inputs<'_>,
    candidates_for: impl Fn(&[Observation]) -> Vec<SiteCandidates>,
    canceled: &dyn Fn() -> bool,
    mut predict: impl FnMut(usize, Candidate, usize, Candidate) -> Option<f64>,
) -> Result<FitValidation, String> {
    let Inputs {
        observations,
        current,
        fitted,
        loss_terms,
        settings,
    } = inputs;
    let (groups, folds) = pair_groups(observations);
    if folds < 5 {
        return Err("Validation needs at least five distinct measured station pairs.".into());
    }
    let mut initial_abs = 0.0;
    let mut fitted_abs = 0.0;
    let mut receiver_abs = 0.0;
    let mut has_receiver_offsets = false;
    let mut attenuation_abs = 0.0;
    let mut height_agreement = vec![HeightAgreement::default(); current.len()];
    let height = |c: Candidate| (c.height_reference, c.height_m);

    for held_out in 0..folds {
        let training: Vec<_> = observations
            .iter()
            .zip(&groups)
            .filter_map(|(&obs, &group)| (group != held_out).then_some(obs))
            .collect();
        let candidates = candidates_for(&training);
        let result = search(
            &candidates,
            &training,
            settings.passes,
            settings.height_search,
            canceled,
            &mut predict,
        )?;
        let fold_fit = result.fitted;
        for i in 0..current.len() {
            if height(current[i]) != height(fitted[i])
                && candidates[i]
                    .mounts
                    .iter()
                    .skip(1)
                    .any(|&candidate| height(candidate) != height(candidates[i].mounts[0]))
            {
                height_agreement[i].comparable_folds += 1;
                if fold_fit[i].height_reference == fitted[i].height_reference
                    && (fold_fit[i].height_m - fitted[i].height_m).abs() <= 4.5
                {
                    height_agreement[i].agreeing_folds += 1;
                }
            }
        }

        let mut training_residual_inputs = Vec::with_capacity(training.len());
        let mut evaluated = |o: Observation, values: &[Candidate]| {
            if canceled() {
                return Err("Solver canceled.".to_owned());
            }
            predict(o.source, values[o.source], o.target, values[o.target])
                .filter(|v| v.is_finite())
                .ok_or_else(|| "A validation path could not be evaluated.".to_owned())
        };
        for o in training {
            training_residual_inputs.push((o, evaluated(o, &fold_fit)?));
        }
        let offsets = receiver_offsets(current.len(), training_residual_inputs.into_iter());
        let factors = loss_terms
            .map(|terms| attenuation_factors(observations, terms, &groups, held_out, canceled))
            .transpose()?;
        for (index, (&o, &group)) in observations.iter().zip(&groups).enumerate() {
            if group != held_out {
                continue;
            }
            let observed = o.rssi_dbm;
            let predicted = evaluated(o, &fold_fit)?;
            initial_abs += (observed - evaluated(o, current)?).abs();
            fitted_abs += (observed - predicted).abs();
            let offset = offsets[o.target];
            has_receiver_offsets |= offset.is_some();
            receiver_abs += (observed - predicted - offset.unwrap_or(0.0)).abs();
            if let (Some(factors), Some(terms)) = (factors, loss_terms) {
                attenuation_abs += (observed - adjusted_signal(&terms[index], factors)).abs();
            }
        }
    }

    let count = observations.len() as f64;
    Ok(FitValidation {
        directions: observations.len(),
        current_mae_db: initial_abs / count,
        fitted_mae_db: fitted_abs / count,
        receiver_adjusted_mae_db: has_receiver_offsets.then_some(receiver_abs / count),
        attenuation_mae_db: loss_terms.map(|_| attenuation_abs / count),
        height_agreement,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reciprocal_directions_are_held_out_together() {
        let observation = |source, target| Observation {
            source,
            target,
            rssi_dbm: -90.0,
        };
        let observations = [
            observation(0, 1),
            observation(1, 0),
            observation(0, 2),
            observation(2, 3),
            observation(3, 4),
            observation(4, 5),
        ];
        let (groups, folds) = pair_groups(&observations);
        assert_eq!(folds, 5);
        assert_eq!(groups, [0, 0, 1, 2, 3, 4]);
    }

    #[test]
    fn receiver_offset_uses_distinct_training_peers_and_shrinks() {
        let read = |source| {
            (
                Observation {
                    source,
                    target: 4,
                    rssi_dbm: -70.0,
                },
                -100.0,
            )
        };
        assert_eq!(receiver_offsets(5, (0..5).map(|_| read(0)))[4], None);
        let mut four = receiver_offsets(5, (0..4).map(read));
        assert_eq!(four.pop(), Some(Some(10.0)));
        assert!(four.iter().all(Option::is_none));
    }

    #[test]
    fn attenuation_comparison_fits_only_training_pairs() {
        let observations = [
            Observation {
                source: 0,
                target: 1,
                rssi_dbm: -70.0,
            },
            Observation {
                source: 0,
                target: 2,
                rssi_dbm: -150.0,
            },
        ];
        let terms = [
            LossTerms {
                current_rsl_dbm: -80.0,
                terrain_excess_db: 20.0,
                clutter_loss_db: 0.0,
            },
            LossTerms {
                current_rsl_dbm: -80.0,
                terrain_excess_db: 20.0,
                clutter_loss_db: 0.0,
            },
        ];
        assert_eq!(
            attenuation_factors(&observations, &terms, &[0, 1], 1, &|| false).unwrap(),
            (0.5, 1.0)
        );
    }
}
