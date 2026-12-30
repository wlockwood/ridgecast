//! Search on packed coverage masks, with no calls to the RF engine.
use super::*;
use std::{
    cmp::Ordering,
    collections::{BinaryHeap, HashSet},
    time::Instant,
};

#[derive(Clone, Copy, PartialEq)]
struct Entry(f64, usize);
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0
            .total_cmp(&other.0)
            .then_with(|| other.1.cmp(&self.1))
    }
}

#[derive(Clone)]
pub(super) struct ResultSet {
    pub ids: Vec<usize>,
    pub score: Score,
}

pub(super) fn add(mask: &mut [u64], row: &[u64]) {
    for (a, b) in mask.iter_mut().zip(row) {
        *a |= *b;
    }
}
fn difference(a: &[u64], b: &[u64]) -> Mask {
    a.iter().zip(b).map(|(x, y)| x & !y).collect()
}

impl Prepared {
    pub(super) fn sum(&self, mask: &[u64], weight: impl Fn(&Demand) -> f64) -> f64 {
        let mut sum = 0.;
        for (word, &bits) in mask.iter().enumerate() {
            let mut left = bits;
            while left != 0 {
                let i = word * 64 + left.trailing_zeros() as usize;
                sum += weight(&self.demand[i]);
                left &= left - 1;
            }
        }
        sum
    }
    pub(super) fn weight(&self, mask: &[u64]) -> f64 {
        self.sum(mask, |d| d.weight)
    }
    pub(super) fn union(&self, ids: &[usize]) -> Mask {
        let mut mask = self.baseline.clone();
        for &i in ids {
            add(&mut mask, &self.rows[i].covered);
        }
        mask
    }
    // Multi-source BFS on the selected induced graph. An existing
    // backbone can be entered at any root with zero added hops.
    pub(super) fn reach(&self, ids: &[usize]) -> Vec<usize> {
        let mut hops = vec![usize::MAX; ids.len()];
        for (i, &id) in ids.iter().enumerate() {
            if self.adj[id].first().is_some_and(|r| *r < self.roots) {
                hops[i] = 1;
            }
        }
        for depth in 1..ids.len() {
            let mut changed = false;
            for (i, &id) in ids.iter().enumerate() {
                if hops[i] != usize::MAX {
                    continue;
                }
                if ids
                    .iter()
                    .enumerate()
                    .any(|(j, peer)| hops[j] == depth && self.adj[id].binary_search(peer).is_ok())
                {
                    hops[i] = depth + 1;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        hops
    }
    pub(super) fn survive(&self, ids: &[usize], failed: usize) -> Mask {
        let others: Vec<_> = ids.iter().copied().filter(|&i| i != failed).collect();
        let live: Vec<_> = self
            .reach(&others)
            .into_iter()
            .zip(others)
            .filter_map(|(h, i)| (h != usize::MAX).then_some(i))
            .collect();
        self.union(&live)
    }
    pub(super) fn score(&self, ids: &[usize], full: bool) -> Score {
        let mut covered = self.baseline.clone();
        let mut backup = vec![0; covered.len()];
        let mut strong = backup.clone();
        let mut cost = 0.;
        for &i in ids {
            cost += self.sites[i].cost;
            let row = &self.rows[i];
            for j in 0..covered.len() {
                backup[j] |= covered[j] & row.covered[j];
                covered[j] |= row.covered[j];
                strong[j] |= row.strong[j];
            }
        }
        let mut score = Score {
            covered: self.weight(&covered),
            backup: self.weight(&backup),
            strong: self.weight(&strong),
            cost,
            hops: self.reach(ids).into_iter().max().unwrap_or(0),
            ..Default::default()
        };
        if full {
            score.area_km2 = self.sum(&covered, |d| d.area_km2);
            score.people = self.sum(&covered, |d| d.people);
            for &i in ids {
                let lost = difference(&covered, &self.survive(ids, i));
                score.worst_loss = score.worst_loss.max(self.weight(&lost));
            }
        }
        score
    }
}

struct Search<'a> {
    p: &'a Prepared,
    limits: &'a Constraints,
    banned: Vec<bool>,
    cancel: &'a CancellationToken,
}
impl Search<'_> {
    fn valid(&self, ids: &[usize], pins: bool) -> bool {
        let p = self.p;
        let limits = self.limits;
        if ids.len() > limits.max_sites
            || ids.iter().map(|&i| p.sites[i].cost).sum::<f64>() > limits.budget + 1e-9
            || (pins
                && limits
                    .pin
                    .iter()
                    .any(|pin| !ids.iter().any(|&i| p.sites[i].id == *pin)))
        {
            return false;
        }
        for (ix, &i) in ids.iter().enumerate() {
            if self.banned[i] || ids[..ix].iter().any(|&j| !self.compatible(i, j)) {
                return false;
            }
        }
        p.reach(ids).iter().all(|&h| h <= limits.max_hops)
    }
    fn compatible(&self, i: usize, j: usize) -> bool {
        let (a, b) = (&self.p.sites[i], &self.p.sites[j]);
        a.id != b.id
            && (self.limits.spacing_m == 0.
                || crate::engine::terrain::haversine_distance_m(
                    a.node.lat, a.node.lon, b.node.lat, b.node.lon,
                ) >= self.limits.spacing_m)
    }

    /// Multi-source Dijkstra with node costs. A single distance per vertex
    /// can hide the only feasible route when a cheaper path uses more hops.
    /// Keep nondominated (cost, depth, new sites) labels. Both integer axes
    /// are capped at 16. Paths with the same label but different spatial
    /// exclusions are heuristic alternatives, so check the final set too.
    fn paths(&self, ids: &[usize]) -> Result<Vec<Vec<usize>>, String> {
        let p = self.p;
        let n = p.sites.len();
        let mut labels = vec![Vec::<(f64, usize, usize)>::new(); n];
        let mut heap = BinaryHeap::new();
        let mut allowed = vec![false; n];
        let mut paths = vec![vec![]; n];
        for (i, ok) in allowed.iter_mut().enumerate().skip(p.roots) {
            *ok = !self.banned[i] && ids.iter().all(|&j| self.compatible(i, j));
        }
        let roots = (0..p.roots).map(|i| (i, 0));
        for (i, depth) in roots.chain(ids.iter().copied().zip(p.reach(ids))) {
            heap.push((Entry(0., i), depth, Vec::new()));
        }
        while let Some((Entry(neg, i), depth, path)) = heap.pop() {
            check(self.cancel)?;
            if paths[i].is_empty() {
                paths[i].clone_from(&path);
            }
            if depth >= self.limits.max_hops || ids.len() + path.len() >= self.limits.max_sites {
                continue;
            }
            let next_depth = depth + 1;
            let count = path.len() + 1;
            for &j in &p.adj[i] {
                if !allowed[j] {
                    continue;
                }
                let next = -neg + p.sites[j].cost;
                // Each arrival at j pays the same cost for j. Labels are
                // generated in cost order, even before they leave the heap.
                if labels[j]
                    .iter()
                    .any(|&(cost, h, k)| cost <= next && h <= next_depth && k <= count)
                    || path.iter().any(|&k| !self.compatible(j, k))
                {
                    continue;
                }
                labels[j].push((next, next_depth, count));
                let mut bundle = path.clone();
                bundle.push(j);
                heap.push((Entry(-next, j), next_depth, bundle));
            }
        }
        Ok(paths)
    }

    /// Score only newly covered and newly backed-up demand. XOR would
    /// count already redundant points again on a third transmission.
    fn gain(&self, covered: &[u64], backup: &[u64], path: &[usize], bonus: f64) -> f64 {
        let mut first = vec![0; covered.len()];
        let mut second = vec![0; covered.len()];
        for &i in path {
            let row = &self.p.rows[i].covered;
            for j in 0..row.len() {
                if bonus != 0. {
                    second[j] |= row[j] & (first[j] | covered[j]) & !backup[j];
                }
                first[j] |= row[j] & !covered[j];
            }
        }
        let mut gain = self.p.weight(&first);
        if bonus != 0. {
            gain += bonus * self.p.weight(&second);
        }
        gain
    }

    fn greedy(&self, bonus: f64, power: f64, out: &mut Vec<ResultSet>) -> Result<(), String> {
        let p = self.p;
        let mut ids = vec![];
        let mut covered = p.baseline.clone();
        let mut backup = vec![0; covered.len()];
        let upper: Vec<_> = p
            .rows
            .iter()
            .map(|r| p.weight(&r.covered) * (1. + bonus))
            .collect();
        loop {
            check(self.cancel)?;
            let pin = self
                .limits
                .pin
                .iter()
                .find(|pin| !ids.iter().any(|&i: &usize| p.sites[i].id == **pin));
            if pin.is_none() && !ids.is_empty() {
                let mut sorted = ids.clone();
                sorted.sort_unstable();
                if !out.iter().any(|r| r.ids == sorted) {
                    let score = p.score(&sorted, true);
                    out.push(ResultSet { ids: sorted, score });
                }
            }
            if ids.len() >= self.limits.max_sites {
                break;
            }
            let paths = self.paths(&ids)?;
            // CELF heap keys are optimistic until the bundle is rescored.
            // Rebuild after each selection because a relay can change the
            // cheapest bundle and the second-cover bonus can increase gain.
            let mut heap = BinaryHeap::new();
            for (i, path) in paths.iter().enumerate() {
                if path.is_empty() || pin.is_some_and(|name| p.sites[i].id != *name) {
                    continue;
                }
                let cost = path.iter().map(|&j| p.sites[j].cost).sum::<f64>();
                heap.push(Entry(
                    path.iter().map(|&j| upper[j]).sum::<f64>() / cost.powf(power),
                    i,
                ));
            }
            let mut best = if pin.is_some() { -1. } else { 0. };
            let mut winner = None;
            while let Some(Entry(bound, i)) = heap.pop() {
                check(self.cancel)?;
                if bound <= best {
                    break;
                }
                let path = &paths[i];
                let cost = path.iter().map(|&j| p.sites[j].cost).sum::<f64>();
                let rank = self.gain(&covered, &backup, path, bonus) / cost.powf(power);
                if rank <= best {
                    continue;
                }
                let mut trial = ids.clone();
                trial.extend_from_slice(path);
                if !self.valid(&trial, false) {
                    continue;
                }
                winner = Some(trial);
                best = rank;
            }
            let Some(next) = winner else {
                break;
            };
            for &i in &next[ids.len()..] {
                for (j, &word) in p.rows[i].covered.iter().enumerate() {
                    backup[j] |= covered[j] & word;
                    covered[j] |= word;
                }
            }
            ids = next;
        }
        out.retain(|r| self.valid(&r.ids, true));
        Ok(())
    }

    /// Best improving moves plus a short tabu walk. Trial IDs are sorted
    /// so swapping the order of two ridge sites cannot evade the tabu set.
    fn refine(
        &self,
        seed: &ResultSet,
        resilient: bool,
        out: &mut Vec<ResultSet>,
    ) -> Result<(), String> {
        let p = self.p;
        let mut current = seed.clone();
        let mut tabu = HashSet::new();
        let n = p.sites.len() - p.roots;
        let reward = |s: &Score| {
            s.covered
                + if resilient {
                    s.backup * self.limits.redundancy_bonus - s.worst_loss
                } else {
                    0.
                }
        };
        let mut best = reward(&current.score);
        let mut rand = 73u64;
        let mut pick = |n: usize| {
            rand = rand.wrapping_mul(6364136223846793005).wrapping_add(1);
            (rand >> 32) as usize % n
        };
        for pass in 0..4 {
            let k = current.ids.len();
            let mut next = None;
            let mut high = f64::NEG_INFINITY;
            for trial in 0..(k * n + 64).min(160) {
                check(self.cancel)?;
                let mut ids = current.ids.clone();
                let pos = pick(k);
                let i = p.roots + pick(n);
                // Exchange one expensive installation for two cheaper
                // sites, or free a slot by merging two into one.
                if trial % 8 == 6 && k < self.limits.max_sites {
                    ids.push(p.roots + pick(n));
                } else if trial % 8 == 2 && k >= 2 {
                    let j = (pos + 1 + pick(k - 1)) % k;
                    ids[pos] = i;
                    ids.swap_remove(j);
                } else if trial % 4 == 0 && k >= 2 {
                    let j = (pos + 1 + pick(k - 1)) % k;
                    ids[j] = p.roots + pick(n);
                } else if trial % 4 == 1 {
                    // Densely visit alternative configurations at the same mast.
                    let old = ids[pos];
                    let j = old.saturating_add_signed(if pass % 2 == 0 { 1 } else { -1 });
                    if j >= p.roots && j < p.sites.len() && p.sites[old].id == p.sites[j].id {
                        ids[pos] = j;
                    } else {
                        ids[pos] = i;
                    }
                }
                if trial % 4 != 1 && !(trial % 8 == 2 && k >= 2) {
                    ids[pos] = i;
                }
                ids.sort_unstable();
                if !tabu.insert(ids.clone()) || !self.valid(&ids, true) {
                    continue;
                }
                let mut score = p.score(&ids, resilient);
                let value = reward(&score);
                if value > high {
                    if !resilient {
                        score = p.score(&ids, true);
                    }
                    high = value;
                    next = Some(ResultSet { ids, score });
                }
            }
            let Some(winner) = next else {
                break;
            };
            current = winner;
            if high > best {
                out.push(current.clone());
                best = high;
            }
        }
        Ok(())
    }
}
impl Prepared {
    pub fn solve(
        &self,
        limits: &Constraints,
        cancel: &CancellationToken,
    ) -> Result<Report, String> {
        let start = Instant::now();
        check(cancel)?;
        if !(1..=16).contains(&limits.max_sites)
            || !(1..=16).contains(&limits.max_hops)
            || !(0.001..=1e12).contains(&limits.budget)
            || !(0.0..=100_000.).contains(&limits.spacing_m)
            || !(0.0..=10.).contains(&limits.redundancy_bonus)
            || limits.pin.len() > limits.max_sites
            || limits.ban.len() > 500
            || limits.pin.iter().any(|id| limits.ban.contains(id))
            || limits
                .pin
                .iter()
                .chain(&limits.ban)
                .any(|id| !self.sites[self.roots..].iter().any(|s| s.id == *id))
        {
            return Err(
                "Invalid portfolio limits or conflicting or unknown pin and ban IDs.".into(),
            );
        }
        let banned = self
            .sites
            .iter()
            .map(|s| limits.ban.contains(&s.id))
            .collect();
        let search = Search {
            p: self,
            limits,
            banned,
            cancel,
        };
        let mut sets = vec![];
        for (bonus, power) in [(0., 1.), (limits.redundancy_bonus, 0.5), (0., 0.), (1., 1.)] {
            search.greedy(bonus, power, &mut sets)?;
        }
        if sets.is_empty() {
            return Err(
                "No feasible portfolio. Check coverage, backbone reach, locks, spacing and budget."
                    .into(),
            );
        }
        for resilient in [false, true] {
            let seed = sets
                .iter()
                .max_by(|a, b| {
                    let gain = |s: &Score| s.covered - if resilient { s.worst_loss } else { 0. };
                    gain(&a.score).total_cmp(&gain(&b.score))
                })
                .cloned();
            if let Some(seed) = seed {
                search.refine(&seed, resilient, &mut sets)?;
            }
        }
        let solver_ms = start.elapsed().as_secs_f64() * 1000.;
        self.verify(sets, limits, cancel, solver_ms)
    }
}
