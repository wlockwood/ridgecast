//! Independent validation of Stage 2 (relay reachability) on 50-node networks.
//!
//! One hundred deterministic scenarios (ten topology families, ten parameter variants) are built
//! from a plain description of the network, run through [`compute_node_reachability`], and
//! compared with two oracles that never touch the production solver:
//!
//! * **Closed form.** When the origin is an existing node and the network is tree-like or a
//!   ring, every route is a simple path and the routes share no link, so
//!   `P = 1 - product(1 - product(p along route))` is exact.
//! * **Monte Carlo.** Every link is drawn once per trial, packets flood outward from the origin
//!   through enabled repeaters, and the fraction of trials that reach a node is its probability.
//!
//! The scenarios are heavy, so the test is ignored by default:
//! `cargo test validation_tests -- --ignored --nocapture`.

use super::*;
use crate::analysis::fixtures::SnapshotBuilder;
use std::collections::HashSet;

const NODES: usize = 50;
const TRIALS: usize = 100_000;
/// Standard errors of slack when comparing against a Monte Carlo estimate.
const SIGMAS: f64 = 5.0;

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ 0xD1B5_4A32_D192_ED03)
    }
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    fn range(&mut self, lo: f64, hi: f64) -> f64 {
        lo + (hi - lo) * self.unit()
    }
}

#[derive(Clone, Copy, Debug)]
enum Dist {
    Uniform(f64, f64),
    Const(f64),
    Bimodal { strong: f64, weak: f64 },
}

impl Dist {
    fn draw(self, rng: &mut Rng) -> f64 {
        let p = match self {
            Dist::Uniform(lo, hi) => rng.range(lo, hi),
            Dist::Const(c) => c,
            Dist::Bimodal { strong, weak } => {
                if rng.unit() < 0.5 {
                    strong
                } else {
                    weak
                }
            }
        };
        // The app caps every hop at 99%.
        p.clamp(0.001, 0.99)
    }
}

/// A plain description of one scenario: the oracles read this, not the snapshot.
struct Scenario {
    label: String,
    enabled: Vec<bool>,
    repeater: Vec<bool>,
    /// Directed links `(from, to, success probability)`.
    links: Vec<(usize, usize, f32)>,
    origin: Option<usize>,
    /// Map-point mode: nodes that hear the transmitter directly, and how often.
    ingress: Vec<(usize, f32)>,
    min_ppm: u32,
    /// Whether every route is a simple path sharing no link, so the closed form applies.
    closed_form: bool,
}

impl Scenario {
    fn relays(&self, node: usize) -> bool {
        self.enabled[node] && (self.repeater[node] || self.origin == Some(node))
    }

    /// Links a packet can actually use: out of a relay, into an enabled node, above the floor.
    fn usable_links(&self) -> Vec<Vec<(usize, f32)>> {
        let mut out = vec![Vec::new(); NODES];
        for &(from, to, p) in &self.links {
            let ppm = (p.clamp(0.0, 1.0) * 1_000_000.0).round() as u32;
            if from != to && self.relays(from) && self.enabled[to] && p > 0.0 && ppm >= self.min_ppm
            {
                out[from].push((to, p));
            }
        }
        out
    }
}

// ----- Topologies -----------------------------------------------------------------------------

fn geometric(rng: &mut Rng, count: usize, offset: usize, degree: f64) -> Vec<(usize, usize)> {
    let radius = (degree / ((count - 1) as f64 * std::f64::consts::PI)).sqrt();
    let points: Vec<(f64, f64)> = (0..count).map(|_| (rng.unit(), rng.unit())).collect();
    let mut pairs = Vec::new();
    for a in 0..count {
        for b in a + 1..count {
            let (dx, dy) = (points[a].0 - points[b].0, points[a].1 - points[b].1);
            if (dx * dx + dy * dy).sqrt() < radius {
                pairs.push((offset + a, offset + b));
            }
        }
    }
    pairs
}

fn extra_pairs(rng: &mut Rng, pairs: &mut Vec<(usize, usize)>, count: usize) {
    let mut have: HashSet<(usize, usize)> = pairs.iter().copied().collect();
    let mut added = 0;
    while added < count {
        let (a, b) = (rng.below(NODES), rng.below(NODES));
        let key = (a.min(b), a.max(b));
        if a != b && have.insert(key) {
            pairs.push(key);
            added += 1;
        }
    }
}

/// Returns `(pairs, closed_form_possible)`.
fn topology(family: usize, variant: usize, rng: &mut Rng) -> (String, Vec<(usize, usize)>, bool) {
    match family {
        0 => (
            "geo-moderate(deg 5)".into(),
            geometric(rng, NODES, 0, 5.0),
            false,
        ),
        1 => (
            "geo-sparse(deg 2.5)".into(),
            geometric(rng, NODES, 0, 2.5),
            false,
        ),
        2 => (
            "geo-dense(deg 12)".into(),
            geometric(rng, NODES, 0, 12.0),
            false,
        ),
        3 => (
            "line".into(),
            (0..NODES - 1).map(|i| (i, i + 1)).collect(),
            true,
        ),
        4 => (
            "ring".into(),
            (0..NODES).map(|i| (i, (i + 1) % NODES)).collect(),
            true,
        ),
        5 => {
            let mut pairs = Vec::new();
            for r in 0..5 {
                for c in 0..10 {
                    let id = r * 10 + c;
                    if c + 1 < 10 {
                        pairs.push((id, id + 1));
                    }
                    if r + 1 < 5 {
                        pairs.push((id, id + 10));
                    }
                }
            }
            ("grid 5x10".into(), pairs, false)
        }
        6 => {
            let mut pairs = geometric(rng, 25, 0, 6.0);
            pairs.extend(geometric(rng, 25, 25, 6.0));
            for _ in 0..1 + variant % 3 {
                pairs.push((rng.below(25), 25 + rng.below(25)));
            }
            pairs.sort_unstable();
            pairs.dedup();
            ("two clusters + bridge".into(), pairs, false)
        }
        7 => {
            let mut pairs: Vec<_> = (0..NODES)
                .map(|i| (i.min((i + 1) % NODES), i.max((i + 1) % NODES)))
                .collect();
            extra_pairs(rng, &mut pairs, 10);
            ("small-world".into(), pairs, false)
        }
        8 => {
            let mut pairs: Vec<_> = (1..NODES).map(|i| (0, i)).collect();
            extra_pairs(rng, &mut pairs, 12);
            ("hub + cross links".into(), pairs, false)
        }
        _ => {
            let mut pairs: Vec<_> = (1..NODES).map(|i| (rng.below(i), i)).collect();
            if variant < 5 {
                ("random tree".into(), pairs, true)
            } else {
                extra_pairs(rng, &mut pairs, 5);
                ("tree + 5 extra links".into(), pairs, false)
            }
        }
    }
}

fn build_scenario(case: usize) -> Scenario {
    let family = case % 10;
    let variant = case / 10;
    let mut rng = Rng::new(case as u64 + 1);
    let (topo_name, pairs, closed_form_topology) = topology(family, variant, &mut rng);

    let (dist_name, dist) = match variant {
        0 => ("uniform .05-.99", Dist::Uniform(0.05, 0.99)),
        1 => ("strong .7-.99", Dist::Uniform(0.7, 0.99)),
        2 => ("weak .05-.4", Dist::Uniform(0.05, 0.4)),
        3 => ("all 0.5", Dist::Const(0.5)),
        4 => (
            "bimodal .95/.08",
            Dist::Bimodal {
                strong: 0.95,
                weak: 0.08,
            },
        ),
        5 => ("mid .3-.9", Dist::Uniform(0.3, 0.9)),
        6 => ("all 0.99", Dist::Const(0.99)),
        7 => ("very weak .02-.2", Dist::Uniform(0.02, 0.2)),
        8 => ("good .5-.99", Dist::Uniform(0.5, 0.99)),
        _ => ("uniform .05-.99", Dist::Uniform(0.05, 0.99)),
    };
    let symmetric = variant.is_multiple_of(2);
    let user_fraction = match variant {
        4 => 0.15,
        8 => 0.3,
        9 => 0.2,
        _ => 0.0,
    };
    let disabled_fraction = if variant == 6 || variant == 9 {
        0.1
    } else {
        0.0
    };
    let min_ppm = if variant == 9 { 200_000 } else { 0 };
    let map_point = variant % 3 == 2;

    let mut links = Vec::new();
    for &(a, b) in &pairs {
        let forward = dist.draw(&mut rng);
        let backward = if symmetric {
            forward
        } else {
            dist.draw(&mut rng)
        };
        links.push((a, b, forward as f32));
        links.push((b, a, backward as f32));
    }

    let origin_pick = rng.below(NODES);
    let mut enabled = vec![true; NODES];
    let mut repeater = vec![true; NODES];
    for node in 0..NODES {
        if node != origin_pick && rng.unit() < disabled_fraction {
            enabled[node] = false;
        }
        if rng.unit() < user_fraction {
            repeater[node] = false;
        }
    }

    let (origin, ingress, mode) = if map_point {
        let mut chosen = Vec::new();
        let wanted = 1 + rng.below(5);
        while chosen.len() < wanted {
            let node = rng.below(NODES);
            if enabled[node] && !chosen.iter().any(|(n, _)| *n == node) {
                chosen.push((node, rng.range(0.1, 0.95) as f32));
            }
        }
        (None, chosen, format!("map point, {wanted} ingress"))
    } else {
        (
            Some(origin_pick),
            Vec::new(),
            format!("origin n{origin_pick}"),
        )
    };

    let closed_form = closed_form_topology && !map_point;
    Scenario {
        label: format!(
            "{topo_name:<22} {dist_name:<16} {} users {:>2}% off {:>2}% floor {:>3}% | {mode}",
            if symmetric { "sym " } else { "asym" },
            (user_fraction * 100.0) as u32,
            (disabled_fraction * 100.0) as u32,
            min_ppm / 10_000,
        ),
        enabled,
        repeater,
        links,
        origin,
        ingress,
        min_ppm,
        closed_form,
    }
}

// ----- Running the production code ------------------------------------------------------------

fn run_production(s: &Scenario) -> RelayReachabilityResult {
    let mut builder = SnapshotBuilder::with_nodes(NODES);
    for node in 0..NODES {
        builder = builder.backbone(node as NodeIx);
    }
    for &(from, to, _) in &s.links {
        builder = builder.directed(from as NodeIx, to as NodeIx, 10.0);
    }
    let mut snap = builder.build();
    let mut edges = snap.edges.to_vec();
    for &(from, to, p) in &s.links {
        let ix = snap.find_edge(from as NodeIx, to as NodeIx).unwrap();
        edges[ix as usize].success_probability = p;
    }
    snap.edges = Arc::from(edges);
    let mut nodes = snap.nodes.to_vec();
    for (node, entry) in nodes.iter_mut().enumerate() {
        entry.enabled = s.enabled[node];
    }
    snap.nodes = Arc::from(nodes);

    let node_types: HashMap<NodeId, NodeType> = (0..NODES)
        .map(|node| {
            let kind = if s.repeater[node] {
                NodeType::Repeater
            } else {
                NodeType::User
            };
            (node as NodeId, kind)
        })
        .collect();
    let observation = |node: usize, prob: f32, is_origin: bool| IngressObservation {
        node_ix: node as NodeIx,
        node_id: node as NodeId,
        display_name: format!("n{node}"),
        node_type: node_types[&(node as NodeId)].clone(),
        can_relay: s.repeater[node] || is_origin,
        is_origin_node: is_origin,
        margin_db: Some(10.0),
        distance_m: 1000.0,
        policy_accepted: true,
        rejection_reason: None,
        ingress_prob: prob,
    };
    let observations: Vec<IngressObservation> = match s.origin {
        Some(origin) => vec![observation(origin, 1.0, true)],
        None => s
            .ingress
            .iter()
            .map(|&(node, prob)| observation(node, prob, false))
            .collect(),
    };
    let policy = LinkPolicy {
        minimum_margin_db_tenths: -1000,
        minimum_success_ppm: s.min_ppm,
        minimum_phy_rate_bps: 0,
        require_enabled_radios: false,
    };
    compute_node_reachability(
        &snap,
        &policy,
        &node_types,
        s.origin.map(|o| o as NodeId),
        &observations,
        &CancellationToken::new(),
    )
    .expect("reachability must not fail or be canceled")
}

// ----- Oracle 1: closed form ------------------------------------------------------------------

/// Probability that `target` hears the packet, or `None` when the routes are not edge-disjoint
/// simple paths (so the closed form does not apply).
fn closed_form(s: &Scenario, links: &[Vec<(usize, f32)>], target: usize) -> Option<f64> {
    let origin = s.origin?;
    let mut routes: Vec<Vec<(usize, usize, f32)>> = Vec::new();
    let mut path_nodes = vec![origin];
    let mut path_links = Vec::new();
    fn walk(
        links: &[Vec<(usize, f32)>],
        target: usize,
        path_nodes: &mut Vec<usize>,
        path_links: &mut Vec<(usize, usize, f32)>,
        routes: &mut Vec<Vec<(usize, usize, f32)>>,
    ) -> bool {
        let here = *path_nodes.last().unwrap();
        for &(next, p) in &links[here] {
            if path_nodes.contains(&next) {
                continue;
            }
            path_links.push((here, next, p));
            if next == target {
                routes.push(path_links.clone());
                if routes.len() > 8 {
                    return false;
                }
            } else {
                path_nodes.push(next);
                if !walk(links, target, path_nodes, path_links, routes) {
                    return false;
                }
                path_nodes.pop();
            }
            path_links.pop();
        }
        true
    }
    if !walk(links, target, &mut path_nodes, &mut path_links, &mut routes) {
        return None;
    }
    let mut seen = HashSet::new();
    for route in &routes {
        for &(a, b, _) in route {
            if !seen.insert((a, b)) {
                return None;
            }
        }
    }
    let fail: f64 = routes
        .iter()
        .map(|route| 1.0 - route.iter().map(|&(_, _, p)| f64::from(p)).product::<f64>())
        .product();
    Some(1.0 - fail)
}

// ----- Oracle 2: Monte Carlo ------------------------------------------------------------------

fn monte_carlo(s: &Scenario, links: &[Vec<(usize, f32)>], seed: u64) -> Vec<f64> {
    let mut rng = Rng::new(seed);
    let mut hits = [0u32; NODES];
    let mut heard = [false; NODES];
    let mut stack = Vec::with_capacity(NODES);
    for _ in 0..TRIALS {
        heard.fill(false);
        stack.clear();
        match s.origin {
            Some(origin) => {
                heard[origin] = true;
                stack.push(origin);
            }
            None => {
                for &(node, p) in &s.ingress {
                    if s.enabled[node] && rng.unit() < f64::from(p) {
                        heard[node] = true;
                        stack.push(node);
                    }
                }
            }
        }
        while let Some(node) = stack.pop() {
            for &(next, p) in &links[node] {
                // A link is only drawn when it could still matter; each is drawn at most once
                // because every node is expanded at most once.
                if !heard[next] && rng.unit() < f64::from(p) {
                    heard[next] = true;
                    stack.push(next);
                }
            }
        }
        for (node, was_heard) in heard.iter().enumerate() {
            hits[node] += u32::from(*was_heard);
        }
    }
    hits.iter().map(|&h| f64::from(h) / TRIALS as f64).collect()
}

// ----- Comparison -----------------------------------------------------------------------------

#[derive(Default)]
struct CaseReport {
    label: String,
    compared: usize,
    reached: usize,
    flagged: usize,
    closed_form_checked: usize,
    closed_form_worst: f64,
    /// Largest amount the reported value exceeds the estimate by, beyond the noise allowance.
    worst_over: f64,
    /// Largest amount the reported value falls short of the estimate by, beyond the allowance.
    worst_under: f64,
    worst_under_node: usize,
    mean_signed: f64,
    mean_abs: f64,
}

fn evaluate(case: usize) -> CaseReport {
    let s = build_scenario(case);
    let links = s.usable_links();
    let result = run_production(&s);
    let estimate = monte_carlo(&s, &links, 0xC0FFEE + case as u64);

    let mut report = CaseReport {
        label: s.label.clone(),
        ..Default::default()
    };
    let (mut signed, mut absolute) = (0.0, 0.0);
    for row in &result.node_rows {
        let node = usize::from(row.node_ix);
        if !s.enabled[node] || s.origin == Some(node) {
            continue;
        }
        let reported = f64::from(row.total_rx_prob);
        let m = estimate[node];
        let noise = (m * (1.0 - m) / TRIALS as f64)
            .sqrt()
            .max(1.0 / TRIALS as f64);
        // A row the solver estimated by simulation carries its own noise on top of ours.
        let both = if row.exact_reachability {
            1.0
        } else {
            std::f64::consts::SQRT_2
        };
        let allowance = SIGMAS * noise * both + 2e-6;
        report.compared += 1;
        report.reached += usize::from(m > 0.0);
        report.flagged += usize::from(!row.exact_reachability);
        signed += reported - m;
        absolute += (reported - m).abs();
        if reported - m > allowance {
            report.worst_over = report.worst_over.max(reported - m - allowance);
        }
        if m - reported > allowance && m - reported - allowance > report.worst_under {
            report.worst_under = m - reported - allowance;
            report.worst_under_node = node;
        }
        if s.closed_form
            && let Some(exact) = closed_form(&s, &links, node)
        {
            report.closed_form_checked += 1;
            report.closed_form_worst = report.closed_form_worst.max((reported - exact).abs());
        }
    }
    report.mean_signed = signed / report.compared.max(1) as f64;
    report.mean_abs = absolute / report.compared.max(1) as f64;
    report
}

#[test]
#[ignore = "heavy validation of 100 scenarios; run with --ignored --nocapture"]
fn stage_two_matches_independent_math_on_one_hundred_fifty_node_networks() {
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(16);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let mut reports: Vec<(usize, CaseReport)> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                std::thread::Builder::new()
                    .stack_size(SOLVER_THREAD_STACK_BYTES)
                    .spawn_scoped(scope, || {
                        let mut done = Vec::new();
                        loop {
                            let case = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            if case >= 100 {
                                return done;
                            }
                            done.push((case, evaluate(case)));
                        }
                    })
                    .unwrap()
            })
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    reports.sort_by_key(|(case, _)| *case);

    println!(
        "case | scenario{:<68} | nodes reached  *  | cf checks (worst err) | worst over | worst under | mean (r-m) | mean |r-m|",
        ""
    );
    for (case, r) in &reports {
        println!(
            "{case:>4} | {:<76} | {:>3}/{:<3} {:>3} {:>2} | {:>3} ({:.1e}) | {:>8.5} | {:>8.5} (n{:<2}) | {:>+9.5} | {:>9.5}",
            r.label,
            r.reached,
            r.compared,
            r.flagged,
            "",
            r.closed_form_checked,
            r.closed_form_worst,
            r.worst_over,
            r.worst_under,
            r.worst_under_node,
            r.mean_signed,
            r.mean_abs,
        );
    }
    let overs = reports.iter().filter(|(_, r)| r.worst_over > 0.0).count();
    let cf_bad = reports
        .iter()
        .filter(|(_, r)| r.closed_form_worst > 2e-5)
        .count();
    let unders = reports.iter().filter(|(_, r)| r.worst_under > 0.0).count();
    let rows: usize = reports.iter().map(|(_, r)| r.compared).sum();
    let cf_rows: usize = reports.iter().map(|(_, r)| r.closed_form_checked).sum();
    println!(
        "\n{} scenarios, {rows} node rows ({cf_rows} also checked in closed form): \
         {overs} scenarios overstate, {unders} scenarios understate beyond noise, \
         {cf_bad} closed-form mismatches",
        reports.len()
    );
    assert_eq!(cf_bad, 0, "closed-form mismatch");
    assert_eq!(
        overs, 0,
        "reported delivery exceeded the independent estimate"
    );
    assert_eq!(
        unders, 0,
        "reported delivery fell short of the independent estimate"
    );
}
