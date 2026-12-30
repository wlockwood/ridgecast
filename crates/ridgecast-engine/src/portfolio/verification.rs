//! Verify finalists against full CPU coverage masks and the retained
//! directional RF budgets. No rounded planning score enters the report.
use super::*;
use crate::{
    analysis::{builder, resilience},
    graph::{models::DirectedLink, routing::MeshNetwork},
};
use solver::ResultSet;
use std::collections::HashSet;
use std::time::Instant;

fn dominates(a: &Score, b: &Score) -> bool {
    a.covered >= b.covered
        && a.backup >= b.backup
        && a.worst_loss <= b.worst_loss
        && a.cost <= b.cost
        && a.hops <= b.hops
        && (a.covered > b.covered
            || a.backup > b.backup
            || a.worst_loss < b.worst_loss
            || a.cost < b.cost
            || a.hops < b.hops)
}

impl Prepared {
    fn portfolio(
        &self,
        ids: &[usize],
        objective: &str,
        before: &Score,
        cancel: &CancellationToken,
    ) -> Result<Portfolio, String> {
        let selected = |i: usize| i < self.roots || ids.contains(&i);
        let mut graph = MeshNetwork::new();
        for i in (0..self.roots).chain(ids.iter().copied()) {
            let mut node = self.sites[i].node.clone();
            node.id = i as u32;
            node.is_backbone = i < self.roots;
            // The projected graph is already screened for tuning.
            node.radio = Default::default();
            graph.add_node(node);
        }
        let mut links = vec![];
        for &link in &self.links {
            if !selected(link.a) || !selected(link.b) {
                continue;
            }
            links.push(link);
            for (a, b, margin) in [
                (link.a, link.b, link.forward_db),
                (link.b, link.a, link.reverse_db),
            ] {
                graph.add_link(DirectedLink {
                    source_id: a as u32,
                    target_id: b as u32,
                    snr_db: margin,
                    path_loss_db: 0.,
                    rsl_dbm: 0.,
                    receiver_noise: None,
                    provenance: Default::default(),
                });
            }
        }
        let (snapshot, _) =
            builder::build_snapshot_cancellable(&graph, &Default::default(), cancel)
                .map_err(|e| e.to_string())?;
        let cuts = resilience::analyze_articulation_points_cancellable(
            &snapshot,
            &builder::permissive_policy(),
            false,
            cancel,
        )
        .map_err(|e| e.to_string())?;
        let bridge: HashSet<_> = cuts
            .articulation_points
            .iter()
            .map(|c| snapshot.nodes[c.node as usize].project_id as usize)
            .collect();
        let coverage = self.union(ids);
        let mut sites = vec![];
        for &i in ids {
            check(cancel)?;
            let others = self.union(&ids.iter().copied().filter(|&j| i != j).collect::<Vec<_>>());
            let surviving = self.survive(ids, i);
            let mut lost = 0.;
            let mut unique_km2 = 0.;
            let mut unique_people = 0.;
            let mut backup_weight = 0.;
            for (j, d) in self.demand.iter().enumerate() {
                let has = |mask: &Mask| mask[j / 64] & (1 << (j % 64)) != 0;
                if has(&coverage) && !has(&surviving) {
                    lost += d.weight;
                }
                if has(&self.rows[i].covered) {
                    if has(&others) {
                        backup_weight += d.weight;
                    } else {
                        unique_km2 += d.area_km2;
                        unique_people += d.people;
                    }
                }
            }
            sites.push(Contribution {
                index: i,
                unique_km2,
                unique_people,
                backup_weight,
                bridge: bridge.contains(&i),
                lost_without_site: lost,
            });
        }
        let gained = self
            .demand
            .iter()
            .enumerate()
            .filter(|(i, _)| (coverage[i / 64] & !self.baseline[i / 64]) & (1 << (i % 64)) != 0)
            .map(|(_, d)| d.position)
            .collect();
        let after = self.score(ids, true);
        Ok(Portfolio {
            objective: objective.into(),
            sites,
            links,
            added_weight: after.covered - before.covered,
            added_km2: after.area_km2 - before.area_km2,
            added_people: after.people - before.people,
            after,
            gained,
        })
    }
    pub(super) fn verify(
        &self,
        sets: Vec<ResultSet>,
        limits: &Constraints,
        cancel: &CancellationToken,
        solver_ms: f64,
    ) -> Result<Report, String> {
        let start = Instant::now();
        let before = self.score(&[], true);
        let mut seen = HashSet::new();
        let frontier = sets
            .iter()
            .filter(|a| seen.insert(&a.ids) && !sets.iter().any(|b| dominates(&b.score, &a.score)))
            .collect::<Vec<_>>();
        // Keep the real winner of each objective. Removing an earlier
        // winner before ranking the next criterion can label a runner-up
        // as the cheapest or most resilient set.
        let mut finalists: Vec<(usize, String)> = vec![];
        for (mode, label) in [
            "Max coverage",
            "Best N-1 resilience",
            "Lowest cost",
            "Min hops",
            "Redundant coverage",
        ]
        .into_iter()
        .enumerate()
        {
            check(cancel)?;
            let value = |s: &Score| match mode {
                1 => s.covered - s.worst_loss,
                2 => -s.cost,
                3 => -(s.hops as f64),
                4 => s.backup,
                _ => s.covered,
            };
            let Some((index, _)) = frontier.iter().enumerate().max_by(|(_, a), (_, b)| {
                value(&a.score)
                    .total_cmp(&value(&b.score))
                    .then_with(|| a.score.covered.total_cmp(&b.score.covered))
                    .then_with(|| b.score.cost.total_cmp(&a.score.cost))
            }) else {
                break;
            };
            if let Some((_, name)) = finalists.iter_mut().find(|(i, _)| *i == index) {
                name.push_str(" / ");
                name.push_str(label);
            } else {
                finalists.push((index, label.into()));
            }
        }
        for index in 0..frontier.len() {
            if finalists.len() >= 5 {
                break;
            }
            if !finalists.iter().any(|(i, _)| *i == index) {
                finalists.push((index, "Trade-off".into()));
            }
        }
        let mut portfolios = Vec::new();
        for (index, label) in finalists {
            let result = self.portfolio(&frontier[index].ids, &label, &before, cancel)?;
            if result.after.hops > limits.max_hops || result.after.cost > limits.budget + 1e-9 {
                return Err("Portfolio failed final constraints.".into());
            }
            portfolios.push(result);
        }
        Ok(Report {
            before,
            portfolios,
            demand_count: self.demand.len(),
            candidate_configurations: self.sites.len() - self.roots,
            backbone_links: self.links.len(),
            resolution_m: self.resolution_m,
            preparation_ms: self.preparation_ms,
            solver_ms,
            verification_ms: start.elapsed().as_secs_f64() * 1000.,
        })
    }
}
