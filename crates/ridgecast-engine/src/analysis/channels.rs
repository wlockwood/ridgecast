//! Deterministic weighted coloring for coordination. A carrier is never
//! considered isolated by a different squelch code.
use super::jobs::CancellationToken;
use crate::graph::{
    models::{NodeId, NodeProfile, NodeType},
    radio::Radio,
    repeater::{Access, Repeater},
    routing::MeshNetwork,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap, HashSet};

const LIMIT: usize = 1024;
const MAX_EDGES: usize = 100_000;
const MAX_COLORS: usize = 512;

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubBand {
    pub start_hz: u64,
    pub end_hz: u64,
    pub step_hz: u64,
}

#[derive(Clone, Default, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Pool {
    pub channels_hz: Vec<u64>,
    pub sub_bands: Vec<SubBand>,
    pub tones: Vec<Access>,
    pub lock: Vec<NodeId>,
    pub adjacent_hz: u64,
    pub radius_km: f64,
}

impl Pool {
    fn frequencies(&self) -> Result<Vec<u64>, String> {
        if self.channels_hz.len() > MAX_COLORS
            || self.sub_bands.len() > 32
            || self.tones.len() > 64
            || self.lock.len() > LIMIT
            || !(0.0..=2000.).contains(&self.radius_km)
            || self.adjacent_hz > 1_000_000_000
        {
            return Err("Invalid channel pool, radius or adjacency bounds.".into());
        }
        let mut frequencies: BTreeSet<_> = self.channels_hz.iter().copied().collect();
        for band in &self.sub_bands {
            if band.start_hz > band.end_hz
                || band.step_hz == 0
                || (band.end_hz - band.start_hz) / band.step_hz >= MAX_COLORS as u64
            {
                return Err("Invalid sub-band or too many channels.".into());
            }
            for i in 0..=(band.end_hz - band.start_hz) / band.step_hz {
                frequencies.insert(band.start_hz + i * band.step_hz);
            }
        }
        if frequencies.is_empty() || frequencies.len() * self.tones.len().max(1) > MAX_COLORS {
            return Err("Choose 1 through 512 channel and tone combinations.".into());
        }
        for &hz in &frequencies {
            Radio {
                frequency_hz: Some(hz),
                ..Default::default()
            }
            .validate()?;
        }
        for &access in &self.tones {
            Radio {
                access: Some(access),
                ..Default::default()
            }
            .validate()?;
        }
        Ok(frequencies.into_iter().collect())
    }
}

#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Metrics {
    pub co_channel: u32,
    pub adjacent: u32,
    pub tone_clashes: u32,
    pub weighted_cost: u64,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct Assignment {
    pub hz: u64,
    pub access: Access,
    pub repeater: Option<Repeater>,
}
impl Assignment {
    fn tuned(self, hz: u64, access: Access) -> Option<Self> {
        // Preserve the signed subscriber split, materializing inherited
        // repeater settings locally so other system users are untouched.
        let repeater = if let Some(r) = self.repeater {
            let input_hz =
                u64::try_from(i128::from(hz) + i128::from(r.input_hz) - i128::from(r.output_hz))
                    .ok()?;
            let shifted = Repeater {
                input_hz,
                output_hz: hz,
                access,
            };
            shifted.validate().ok()?;
            Some(shifted)
        } else {
            None
        };
        Some(Self {
            hz,
            access,
            repeater,
        })
    }
    fn compare(self, b: Self, adjacent: u64, weight: u64) -> Metrics {
        let delta = self.hz.abs_diff(b.hz);
        let input = self
            .repeater
            .zip(b.repeater)
            .map(|(a, b)| a.input_hz.abs_diff(b.input_hz));
        let delta = input.map_or(delta, |d| d.min(delta));
        let co_channel = u32::from(delta == 0);
        let adjacent = u32::from(delta > 0 && delta <= adjacent);
        let tone_clashes = u32::from(delta == 0 && self.access.shared(b.access));
        Metrics {
            co_channel,
            adjacent,
            tone_clashes,
            weighted_cost: weight * u64::from(10 * co_channel + 3 * adjacent + 2 * tone_clashes),
        }
    }
}

#[derive(Debug, Serialize)]
pub struct Change {
    pub id: NodeId,
    pub locked: bool,
    pub before: Assignment,
    pub after: Assignment,
}

#[derive(Debug, Serialize)]
pub struct Plan {
    pub before: Metrics,
    pub after: Metrics,
    pub conflicts_checked: usize,
    pub changes: Vec<Change>,
    /// Authored edits for the exact snapshot on which this plan was made.
    #[serde(skip)]
    pub edits: Vec<(NodeProfile, NodeProfile)>,
}

impl Plan {
    /// Call only inside a session edit or after checking document revision.
    pub fn apply(&self, mesh: &mut MeshNetwork) -> Result<(), String> {
        if self
            .edits
            .iter()
            .any(|(before, _)| mesh.get_node(before.id) != Some(before))
        {
            return Err("Radio settings changed. Preview again.".into());
        }
        if !self.edits.is_empty() {
            mesh.clear_links();
            mesh.network_link_cache = None;
            for (_, node) in &self.edits {
                mesh.update_node(node.id, node.clone());
            }
        }
        Ok(())
    }
}

struct Graph {
    neighbors: Vec<Vec<(usize, u64)>>,
    edges: usize,
    adjacent: u64,
}
impl Graph {
    fn build(
        mesh: &MeshNetwork,
        nodes: &[&NodeProfile],
        pool: &Pool,
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        let index: HashMap<_, _> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
        let mut links = HashSet::new();
        for link in mesh.links() {
            if cancel.is_canceled() {
                return Err("cancelled".into());
            }
            if let (Some(&a), Some(&b)) = (index.get(&link.source_id), index.get(&link.target_id)) {
                links.insert((a.min(b), a.max(b)));
            }
        }
        let mut neighbors = vec![vec![]; nodes.len()];
        let mut edges = 0;
        for (i, a) in nodes.iter().enumerate() {
            if cancel.is_canceled() {
                return Err("cancelled".into());
            }
            for (j, b) in nodes.iter().enumerate().skip(i + 1) {
                // Site coupling dominates direct RF evidence. The distance
                // fallback also catches neighbors yet to be solved.
                let weight = if a.radio.colocated(b.radio) {
                    16
                } else if links.contains(&(i, j)) {
                    4
                } else if crate::engine::terrain::haversine_distance_m(a.lat, a.lon, b.lat, b.lon)
                    <= pool.radius_km * 1000.
                {
                    1
                } else {
                    continue;
                };
                edges += 1;
                if edges > MAX_EDGES {
                    return Err("More than 100,000 conflict pairs. Reduce the radius.".into());
                }
                neighbors[i].push((j, weight));
                neighbors[j].push((i, weight));
            }
        }
        Ok(Self {
            neighbors,
            edges,
            adjacent: pool.adjacent_hz,
        })
    }

    fn metrics(&self, choices: &[Assignment]) -> Metrics {
        let mut total = Metrics::default();
        for (i, row) in self.neighbors.iter().enumerate() {
            for &(j, weight) in row {
                if i < j {
                    let m = choices[i].compare(choices[j], self.adjacent, weight);
                    total.co_channel += m.co_channel;
                    total.adjacent += m.adjacent;
                    total.tone_clashes += m.tone_clashes;
                    total.weighted_cost += m.weighted_cost;
                }
            }
        }
        total
    }
}

/// Weighted largest-degree-first coloring, then coordinate descent with
/// stable tie breaks. Pins outside the pool remain part of every cost.
pub fn plan(mesh: &MeshNetwork, pool: &Pool, cancel: &CancellationToken) -> Result<Plan, String> {
    let freqs = pool.frequencies()?;
    let mut nodes = Vec::new();
    for n in mesh.nodes() {
        if cancel.is_canceled() {
            return Err("cancelled".into());
        }
        if n.enabled && n.node_type != NodeType::Marker {
            n.radio.validate()?;
            nodes.push(n);
            if nodes.len() > LIMIT {
                return Err("Select a network with at most 1024 active radios.".into());
            }
        }
    }
    nodes.sort_by_key(|n| n.id);
    if nodes.is_empty()
        || pool
            .lock
            .iter()
            .any(|id| !nodes.iter().any(|n| n.id == *id))
    {
        return Err("No active radios or an unknown lock ID.".into());
    }
    let graph = Graph::build(mesh, &nodes, pool, cancel)?;
    let mut fixed = Vec::new();
    let mut choices = Vec::new();
    for n in &nodes {
        let repeater = n.repeater_record(mesh);
        let hz = n
            .radio
            .frequency_hz
            .or(repeater.map(|r| r.output_hz))
            .unwrap_or_else(|| n.radio.hz(mesh.frequency_mhz));
        let access = repeater
            .map(|r| r.access)
            .or(n.radio.access)
            .unwrap_or_default();
        choices.push(Assignment {
            hz,
            access,
            repeater,
        });
        fixed.push(n.radio.locked || n.radio.follow_peer || pool.lock.contains(&n.id));
    }
    let initial = choices.clone();
    let before = graph.metrics(&initial);
    let mut order: Vec<_> = (0..nodes.len()).filter(|&i| !fixed[i]).collect();
    order.sort_by_key(|&i| {
        std::cmp::Reverse(graph.neighbors[i].iter().map(|(_, w)| *w).sum::<u64>())
    });
    // Start with high-conflict vertices so the earliest choices constrain
    // the most neighbors. On later sweeps every neighbor is colored, so
    // a move can only reduce the total pair cost. Retain the incumbent on
    // a tie to prevent cycling through equivalent tones.
    let mut colored = fixed.clone();
    for pass in 0..5 {
        let mut improved = false;
        for &i in &order {
            let mut best = None;
            let retained = [initial[i].access];
            let tones = if pool.tones.is_empty() {
                &retained[..]
            } else {
                &pool.tones
            };
            for &hz in &freqs {
                if cancel.is_canceled() {
                    return Err("cancelled".into());
                }
                for &tone in tones {
                    let Some(trial) = initial[i].tuned(hz, tone) else {
                        continue;
                    };
                    let cost = graph.neighbors[i]
                        .iter()
                        .filter(|(j, _)| colored[*j])
                        .map(|&(j, w)| trial.compare(choices[j], graph.adjacent, w).weighted_cost)
                        .sum::<u64>();
                    let rank = (cost, trial != choices[i], trial != initial[i]);
                    if best.as_ref().is_none_or(|(old, _)| rank < *old) {
                        best = Some((rank, trial));
                    }
                }
            }
            let (_, winner) =
                best.ok_or_else(|| format!("No legal split for radio #{}.", nodes[i].id))?;
            improved |= choices[i] != winner;
            choices[i] = winner;
            colored[i] = true;
        }
        if pass != 0 && !improved {
            break;
        }
    }
    let mut after = graph.metrics(&choices);
    // A feasible incumbent dominates a worse greedy restart.
    if after.weighted_cost > before.weighted_cost
        && order.iter().all(|&i| {
            freqs.contains(&initial[i].hz)
                && (pool.tones.is_empty() || pool.tones.contains(&initial[i].access))
        })
    {
        choices.clone_from(&initial);
        after = before;
    }
    let mut changes = Vec::new();
    let mut edits = Vec::new();
    for (i, &n) in nodes.iter().enumerate() {
        let choice = choices[i];
        changes.push(Change {
            id: n.id,
            locked: fixed[i],
            before: initial[i],
            after: choice,
        });
        if !fixed[i] {
            let mut updated = n.clone();
            updated.radio.frequency_hz = Some(choice.hz);
            updated.radio.access = Some(choice.access);
            if choice.repeater != initial[i].repeater {
                updated.repeater = choice.repeater;
            }
            if updated != *n {
                edits.push((n.clone(), updated));
            }
        }
    }
    Ok(Plan {
        before,
        after,
        changes,
        edits,
        conflicts_checked: graph.edges,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn dense() -> (MeshNetwork, Pool) {
        let mut mesh = MeshNetwork::new();
        mesh.frequency_mhz = 440.;
        for id in 1..=9 {
            let mut node = NodeProfile {
                id,
                lat: 47.,
                lon: -122.,
                ..Default::default()
            };
            node.radio.locked = id == 1;
            node.radio.site = Some(id / 3);
            node.repeater = Some(Repeater {
                input_hz: 445_000_000,
                output_hz: 440_000_000,
                access: Access::Ctcss(1000),
            });
            mesh.add_node(node);
        }
        (
            mesh,
            Pool {
                sub_bands: vec![SubBand {
                    start_hz: 440_000_000,
                    end_hz: 440_075_000,
                    step_hz: 25_000,
                }],
                tones: vec![Access::Ctcss(1000), Access::Dcs(23)],
                lock: vec![9],
                radius_km: 4.,
                adjacent_hz: 12_500,
                ..Default::default()
            },
        )
    }
    #[test]
    fn dense_network_reduces_conflicts_preserves_locks_and_split() {
        let (mut mesh, pool) = dense();
        let preview = plan(&mesh, &pool, &Default::default()).unwrap();
        assert_eq!(preview.before.co_channel, 36);
        assert!(preview.after.co_channel < 10);
        assert!(preview.after.tone_clashes < preview.before.tone_clashes);
        assert_eq!(preview.after.adjacent, 0);
        let old = mesh.to_state();
        preview.apply(&mut mesh).unwrap();
        for n in &old.nodes {
            let new = mesh.get_node(n.id).unwrap();
            if matches!(n.id, 1 | 9) {
                assert_eq!(n, new);
            }
            let r = new.repeater.unwrap();
            assert_eq!(r.input_hz - r.output_hz, 5_000_000);
        }
        assert!(preview.apply(&mut mesh).is_err());
        assert_eq!(
            plan(&mesh, &pool, &Default::default()).unwrap().before,
            preview.after
        );
    }
    #[test]
    fn canceled_and_malformed_pools_are_rejected() {
        let (mesh, mut pool) = dense();
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert!(plan(&mesh, &pool, &cancel).is_err());
        pool.sub_bands[0].step_hz = 0;
        assert!(plan(&mesh, &pool, &Default::default()).is_err());
        pool.sub_bands[0].step_hz = 1;
        assert!(plan(&mesh, &pool, &Default::default()).is_err());
    }
}
