//! Joint relay reception for a whole map. Each relay stores one bit per graph
//! outcome; nearby cells sharing transmitters reuse their local
//! distribution, even when their final-hop margins differ.
use std::collections::HashMap;
use std::num::NonZeroUsize;

use lru::LruCache;

use super::{
    AnalysisError, CancellationToken, DirEdge, HexelRepeaterContribution, MONTE_CARLO_SEED, NodeId,
    RelayReachabilityResult, SplitMix64, independent_union,
};

const MAX_EXACT_EDGES: usize = 8;
const MAP_TRIALS: usize = 2_048;
const MAX_CACHED_EXITS: usize = 8;

#[derive(Clone, Debug, Default)]
pub(crate) struct HexRelayGraph {
    pub(super) source: usize,
    pub(super) edges: Vec<DirEdge>,
}

#[derive(Clone, Copy, Debug)]
pub enum HexRelayMethod {
    Individual,
    Enumerated,
    Sampled { trials: usize },
}

/// Cells with zero or one usable exit need no joint graph calculation.
pub(super) struct HexRelayEvaluator<'a> {
    pub(super) reachability: &'a RelayReachabilityResult,
    pub(super) outcomes: Option<HexRelayOutcomes>,
}

impl HexRelayEvaluator<'_> {
    pub(super) fn delivery(
        &mut self,
        contributors: &[HexelRepeaterContribution],
        cancel: &CancellationToken,
    ) -> Result<f64, AnalysisError> {
        let mut usable = contributors.iter().filter(|row| row.link_prob > 0.0);
        match (usable.next(), usable.next()) {
            (None, _) => Ok(0.0),
            (Some(only), None) => Ok(f64::from(only.repeater_rx_prob) * f64::from(only.link_prob)),
            _ => {
                let outcomes = match &mut self.outcomes {
                    Some(outcomes) => outcomes,
                    slot => slot.insert(HexRelayOutcomes::new(self.reachability, cancel)?),
                };
                outcomes.delivery(contributors, cancel)
            }
        }
    }

    pub(super) fn method(&self) -> HexRelayMethod {
        match &self.outcomes {
            None => HexRelayMethod::Individual,
            Some(outcomes) => match outcomes.trials {
                Some(trials) => HexRelayMethod::Sampled { trials },
                None => HexRelayMethod::Enumerated,
            },
        }
    }
}

pub(super) struct HexRelayOutcomes {
    pub(super) trials: Option<usize>,
    weights: Vec<f64>,
    heard: HashMap<NodeId, Vec<u64>>,
    local: LruCache<Vec<NodeId>, HearingDistribution>,
}

enum HearingDistribution {
    SmallMasks(Vec<(usize, f64)>),
    /// A representative trial and total weight for each distinct reception outcome.
    Groups(Vec<(usize, f64)>),
    DistinctWorlds,
}

impl HexRelayOutcomes {
    pub(super) fn new(
        reachability: &RelayReachabilityResult,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        let graph = &reachability.hex_graph;
        let mut outgoing = vec![Vec::new(); graph.source + 1];
        let mut uncertain = Vec::new();
        for edge in &graph.edges {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let index = uncertain.len();
            if edge.prob < 1.0 {
                uncertain.push(edge.prob);
            }
            outgoing[edge.from].push((edge.to, edge.prob, index));
        }
        let exact = uncertain.len() <= MAX_EXACT_EDGES;
        let worlds = if exact {
            1 << uncertain.len()
        } else {
            MAP_TRIALS
        };
        let mut heard = vec![Vec::new(); graph.source + 1];
        for row in &reachability.node_rows {
            if reachability.repeater_probs.contains_key(&row.node_id) {
                heard[usize::from(row.node_ix)].resize(worlds.div_ceil(64), 0);
            }
        }
        let mut visited = vec![usize::MAX; graph.source + 1];
        let mut stack = Vec::new();
        let mut rng = SplitMix64(MONTE_CARLO_SEED);
        let mut weights = Vec::with_capacity(worlds);
        for world in 0..worlds {
            if cancel.is_canceled() {
                return Err(AnalysisError::Canceled);
            }
            let weight = if exact {
                uncertain
                    .iter()
                    .enumerate()
                    .map(|(i, &p)| if world & (1 << i) != 0 { p } else { 1.0 - p })
                    .product()
            } else {
                1.0 / worlds as f64
            };
            weights.push(weight);
            stack.push(graph.source);
            visited[graph.source] = world;
            while let Some(node) = stack.pop() {
                if cancel.is_canceled() {
                    return Err(AnalysisError::Canceled);
                }
                if !heard[node].is_empty() {
                    heard[node][world / 64] |= 1 << (world % 64);
                }
                for &(next, p, index) in &outgoing[node] {
                    if visited[next] == world {
                        continue;
                    }
                    if p == 1.0
                        || if exact {
                            world & (1 << index) != 0
                        } else {
                            rng.unit() < p
                        }
                    {
                        visited[next] = world;
                        stack.push(next);
                    }
                }
            }
        }
        let heard = reachability
            .node_rows
            .iter()
            .filter(|row| reachability.repeater_probs.contains_key(&row.node_id))
            .map(|row| {
                (
                    row.node_id,
                    std::mem::take(&mut heard[usize::from(row.node_ix)]),
                )
            })
            .collect();
        Ok(Self {
            trials: (!exact).then_some(worlds),
            weights,
            heard,
            local: LruCache::new(NonZeroUsize::new(256).unwrap()),
        })
    }

    pub(super) fn delivery(
        &mut self,
        contributors: &[HexelRepeaterContribution],
        cancel: &CancellationToken,
    ) -> Result<f64, AnalysisError> {
        let mut exits: Vec<_> = contributors.iter().filter(|c| c.link_prob > 0.0).collect();
        let strongest = f64::from(exits[0].repeater_rx_prob) * f64::from(exits[0].link_prob);
        exits.sort_unstable_by_key(|row| row.node_id);
        let ids: Vec<_> = exits.iter().map(|row| row.node_id).collect();
        let distribution = self.local.try_get_or_insert(ids, || {
            if exits.len() <= MAX_CACHED_EXITS {
                let mut masks = vec![0usize; self.weights.len()];
                for (i, exit) in exits.iter().enumerate() {
                    for world in heard_worlds(&self.heard[&exit.node_id]) {
                        masks[world] |= 1 << i;
                    }
                }
                let mut weights = vec![0.0; 1 << exits.len()];
                for (mask, weight) in masks.into_iter().zip(&self.weights) {
                    weights[mask] += weight;
                }
                Ok(HearingDistribution::SmallMasks(
                    weights
                        .into_iter()
                        .enumerate()
                        .skip(1)
                        .filter(|(_, w)| *w > 0.0)
                        .collect(),
                ))
            } else {
                group_reception_worlds(
                    &self.weights,
                    exits
                        .iter()
                        .map(|exit| self.heard[&exit.node_id].as_slice()),
                    cancel,
                )
            }
        })?;
        let probability = match distribution {
            HearingDistribution::SmallMasks(distribution) => distribution
                .iter()
                .map(|&(mut mask, weight)| {
                    let mut conditional = 0.0;
                    while mask != 0 {
                        let i = mask.trailing_zeros() as usize;
                        conditional = independent_union(conditional, f64::from(exits[i].link_prob));
                        mask &= mask - 1;
                    }
                    weight * conditional
                })
                .sum::<f64>(),
            HearingDistribution::Groups(groups) => {
                let mut probability = 0.0;
                for &(world, weight) in groups {
                    cancel.check()?;
                    let mut conditional = 0.0;
                    for exit in &exits {
                        if heard_in_world(&self.heard[&exit.node_id], world) {
                            conditional = independent_union(conditional, f64::from(exit.link_prob));
                        }
                    }
                    probability += weight * conditional;
                }
                probability
            }
            HearingDistribution::DistinctWorlds => {
                let mut conditional = vec![0.0; self.weights.len()];
                for exit in exits {
                    cancel.check()?;
                    for world in heard_worlds(&self.heard[&exit.node_id]) {
                        conditional[world] =
                            independent_union(conditional[world], f64::from(exit.link_prob));
                    }
                }
                conditional
                    .iter()
                    .zip(&self.weights)
                    .map(|(p, w)| p * w)
                    .sum()
            }
        };
        Ok(probability.max(strongest).min(1.0))
    }
}

fn heard_in_world(bits: &[u64], world: usize) -> bool {
    bits[world / 64] & (1 << (world % 64)) != 0
}

/// Split the trials by one exit at a time. The scratch space depends on the
/// number of trials, so even a map with many exits can cache a small partition.
fn group_reception_worlds<'a>(
    weights: &[f64],
    reception: impl IntoIterator<Item = &'a [u64]>,
    cancel: &CancellationToken,
) -> Result<HearingDistribution, AnalysisError> {
    let limit = (weights.len() / 4).max(1);
    let mut groups = vec![0; weights.len()];
    let mut split = Vec::new();
    let mut group_count = 1;
    for bits in reception {
        cancel.check()?;
        split.clear();
        split.resize(group_count, [usize::MAX; 2]);
        group_count = 0;
        for (world, group) in groups.iter_mut().enumerate() {
            let new = &mut split[*group][usize::from(heard_in_world(bits, world))];
            if *new == usize::MAX {
                *new = group_count;
                group_count += 1;
                // Later exits can only split groups further. Use the per-world
                // evaluator when grouping would save little work.
                if group_count > limit {
                    return Ok(HearingDistribution::DistinctWorlds);
                }
            }
            *group = *new;
        }
    }
    let mut representatives = vec![(0, 0.0); group_count];
    for (world, (group, weight)) in groups.into_iter().zip(weights).enumerate() {
        let representative = &mut representatives[group];
        representative.0 = world;
        representative.1 += weight;
    }
    Ok(HearingDistribution::Groups(representatives))
}

fn heard_worlds(bits: &[u64]) -> impl Iterator<Item = usize> + '_ {
    bits.iter().enumerate().flat_map(|(word, &bits)| {
        let mut remaining = bits;
        std::iter::from_fn(move || {
            if remaining == 0 {
                return None;
            }
            let index = remaining.trailing_zeros() as usize;
            remaining &= remaining - 1;
            Some(word * 64 + index)
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dense_cells_reuse_reception_groups_with_different_final_hops() {
        let ids: Vec<_> = (1..=65).collect();
        let heard = ids
            .iter()
            .map(|&id| {
                let bits = if id == 1 {
                    u64::MAX
                } else {
                    0x5555_5555_5555_5555
                };
                (id, vec![bits; MAP_TRIALS / 64])
            })
            .collect();
        let mut outcomes = HexRelayOutcomes {
            trials: Some(MAP_TRIALS),
            weights: vec![1.0 / MAP_TRIALS as f64; MAP_TRIALS],
            heard,
            local: LruCache::new(NonZeroUsize::new(2).unwrap()),
        };
        let cancel = CancellationToken::default();
        for hop in [0.01_f32, 0.02] {
            let exits: Vec<_> = ids
                .iter()
                .map(|&id| HexelRepeaterContribution {
                    node_id: id,
                    display_name: id.to_string(),
                    repeater_rx_prob: if id == 1 { 1.0 } else { 0.5 },
                    margin_db: 0.0,
                    link_prob: hop,
                    combined_contribution: if id == 1 { hop } else { hop * 0.5 },
                })
                .collect();
            let calculated = outcomes.delivery(&exits, &cancel).unwrap();
            let hop = f64::from(hop);
            let expected = 0.5 * (hop + 1.0 - (1.0 - hop).powi(65));
            assert!((calculated - expected).abs() < 1e-12);
            assert!(matches!(
                outcomes.local.peek(&ids),
                Some(HearingDistribution::Groups(groups)) if groups.len() == 2
            ));
        }
    }
}
