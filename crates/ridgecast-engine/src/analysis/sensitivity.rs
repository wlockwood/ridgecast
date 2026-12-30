//! Two named builds and a short list of single changes.
//! Only complete, matched Full CPU comparisons enter the scenario counts.
use super::{
    assumptions::{AssumptionCase, Change, ServiceObjective},
    builder::margin_policy,
    comparison::{ComparisonBase as Validated, ComparisonSources, LinkReceipt, check_threshold},
    coverage::DenseBitSet,
    evidence::{CoverageEvidence, CoverageSource},
    finalists::{
        FinalistPins, FinalistRequest, FinalistSettings, PairReceipt, PairStudy, verify_observing,
        verify_pairs,
    },
    jobs::{AnalysisError, CancellationToken},
    readiness::participant,
    service_policy::{ForwardingRule, service_members},
    sweep::ServiceDirection,
};
use crate::{
    engine::ambient_noise::{
        AmbientNoiseConfig, NoiseFloorInput, NoiseFloorMode, calculate_noise_floor,
    },
    graph::models::{NodeId, NodeType, ResolvedNodeProfile},
    headless::session::Bounds,
    jobs::ServiceReceipt,
};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};

pub const MAX_CASES: usize = 12;
type Stamp = [u8; 32];
fn invalid(msg: impl Into<String>) -> AnalysisError {
    AnalysisError::InvalidInput(msg.into())
}

/// Requires the immutable radio inputs, since a validated cell comparison
/// alone cannot be used to recompute a changed antenna or noise figure.
pub struct ComparisonBase {
    pub name: String,
    pub request: FinalistRequest,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct PairChoice {
    pub label: char,
    pub sites: [NodeId; 2],
}

pub trait BuildChoice: Eq + Copy + Serialize {
    fn members(&self) -> &[NodeId];
    fn description(&self) -> String;
}

impl BuildChoice for NodeId {
    fn members(&self) -> &[NodeId] {
        std::slice::from_ref(self)
    }
    fn description(&self) -> String {
        format!("#{self}")
    }
}

impl BuildChoice for PairChoice {
    fn members(&self) -> &[NodeId] {
        &self.sites
    }
    fn description(&self) -> String {
        format!("{} (#{} + #{})", self.label, self.sites[0], self.sites[1])
    }
}

/// Each proof index addresses both evidence and the four matching receipts.
#[derive(Serialize)]
pub struct PairReport {
    #[serde(flatten)]
    pub study: StabilityReport<PairChoice>,
    pub host_pool: Vec<NodeId>,
    pub max_cases: usize,
    pub max_solves: usize,
    receipts: Vec<PairStudy>,
}

#[derive(Serialize)]
pub struct StabilityReport<C = NodeId> {
    pub schema: u8,
    pub reference: String,
    pub choices: [C; 2],
    pub settings: FinalistSettings,
    pub frequency_mhz: f64,
    pub noise: AmbientNoiseConfig,
    pub link_cutoff_db: f64,
    pub radios: Vec<ResolvedNodeProfile>,
    pub hubs: Vec<NodeId>,
    pub cases: Vec<AssumptionCase>,
    pub scenarios: Vec<ScenarioResult<C>>,
    pub evidence: Vec<Proof<C>>,
    pub wins: [usize; 2],
    pub ties: usize,
    pub omissions: usize,
    pub min_cells: [usize; 2],
    pub max_cells: [usize; 2],
    pub reversals: Vec<Reversal>,
    pub disagreement: Option<Disagreement<C>>,
}

#[derive(Serialize)]
pub struct Disagreement<C = NodeId> {
    pub cases: [String; 2],
    pub winners: [C; 2],
    pub observation: String,
}

#[derive(Clone, Serialize)]
pub struct ScenarioResult<C = NodeId> {
    pub name: String,
    pub effective_margin_db: f64,
    pub scenario_digest: Stamp,
    pub proof: Option<usize>,
    pub cells: Option<[usize; 2]>,
    pub winner: Option<C>,
    pub omission: Option<String>,
}

#[derive(Serialize)]
pub struct Reversal {
    pub name: String,
    pub assumption: String,
    pub absolute_change: f64,
}

#[derive(Serialize)]
pub struct Proof<C = NodeId> {
    pub radius_m: f64,
    pub grid_digest: Stamp,
    pub grid_cells: usize,
    pub choices: Vec<ChoiceEvidence<C>>,
}

#[derive(Serialize)]
pub struct ChoiceEvidence<C = NodeId> {
    pub site: C,
    pub contributors: Vec<NodeId>,
    pub extent: Bounds,
    pub coverage: ServiceReceipt,
    pub links: Option<LinkReceipt>,
    pub link_digest: Stamp,
}

fn effective(m: f64) -> f64 {
    f64::from(margin_policy(m).minimum_margin_db_tenths) / 10.
}

fn reusable(service: ServiceObjective, change: Change) -> bool {
    // Connected thresholds need the f64 link checks that the retained
    // snapshot cannot reproduce from its f32 edges.
    service == ServiceObjective::Local && matches!(change, Change::MinimumMarginDb(_))
}

pub fn estimated_solves(service: ServiceObjective, cases: &[AssumptionCase]) -> usize {
    // C4 verifies baseline, both choices and the entire pool for each batch.
    4 * (1 + cases
        .iter()
        .filter(|c| !reusable(service, c.change))
        .count())
}

impl ComparisonBase {
    fn validate(&self, cases: &[AssumptionCase]) -> Result<[NodeId; 2], AnalysisError> {
        self.validate_inputs(cases, None)?;
        let mut ids = [self.request.selected[0], self.request.selected[1]];
        ids.sort_unstable();
        Ok(ids)
    }

    fn validate_inputs(
        &self,
        cases: &[AssumptionCase],
        pairs: Option<[[NodeId; 2]; 2]>,
    ) -> Result<(), AnalysisError> {
        let r = &self.request;
        let s = &r.settings;
        if cases.len() > MAX_CASES || self.name.len() > 128 || self.name.trim().is_empty() {
            return Err(invalid(
                "Name the reference (up to 128 bytes) and author at most 12 cases.",
            ));
        }
        let valid_pool = if pairs.is_some() { 3..=8 } else { 2..=2 };
        if !valid_pool.contains(&r.selected.len())
            || r.pins.sites().len() != r.selected.len()
            || r.pins.sites().iter().any(|p| p.scan.is_some())
            || r.placement.is_some()
            || r.mesh.node_count() > 32
            || r.mesh.link_count() > 32 * 31
        {
            return Err(invalid(
                "Select two project repeaters for one kit or 3–8 for two kits, without placement screening. Maximum 32 project nodes.",
            ));
        }
        let solves = estimated_solves(s.service, cases);
        // Use the coverage worker's per-radio cost model. Charge all sites
        // for both directions on every solve, even on the smaller subsets.
        let mut work = crate::coverage_eta::CoverageWork::default();
        for n in r.mesh.nodes().filter(|n| participant(n)) {
            let range = n.coverage_range_m.unwrap_or(s.range_m);
            if !(100. ..=500_000.).contains(&range) {
                return Err(invalid("Check node coverage ranges and resolution."));
            }
            work.add_node(
                range,
                s.requested_radius_m,
                s.angular_resolution_deg,
                s.algorithm,
            );
        }
        if work.cells.max(work.units) * 2. * solves as f64 > 12_000_000.
            || (s.service == ServiceObjective::HubConnected
                && solves * r.mesh.node_count().pow(2) > 16_384)
        {
            return Err(invalid(format!(
                "{solves} Full CPU coverage solves exceed the sensitivity budget. Reduce range, sites or scenarios, or use coarser resolution."
            )));
        }
        for (i, c) in cases.iter().enumerate() {
            if [&c.name, &c.source, &c.rationale]
                .iter()
                .any(|v| v.trim().is_empty() || v.len() > 256)
                || c.name.trim() == self.name.trim()
                || cases[..i].iter().any(|p| p.name.trim() == c.name.trim())
            {
                return Err(invalid(
                    "Give each case a unique name, source and rationale, each within 256 bytes.",
                ));
            }
            let active = |id| {
                r.mesh.get_node(id).is_some_and(participant)
                    && pairs.is_none_or(|p| {
                        !r.selected.contains(&id) || p.iter().any(|sites| sites.contains(&id))
                    })
            };
            let valid = match c.change {
                Change::MinimumMarginDb(m) => {
                    if s.service == ServiceObjective::HubConnected {
                        check_threshold(
                            r.mesh.config.snr_color_marginal,
                            margin_policy(m).minimum_margin_db_tenths,
                        )?;
                    }
                    (-300. ..=300.).contains(&m)
                }
                Change::HeightM { site, value } => active(site) && (0.1..=3000.).contains(&value),
                Change::NoiseFigureDb { site, value } => {
                    active(site) && (0. ..=100.).contains(&value)
                }
                Change::SiteOutage(id) => active(id),
                Change::AllowEndpointTransit => s.service == ServiceObjective::HubConnected,
            };
            if !valid {
                return Err(invalid(format!(
                    "Check site, value or service objective for {}.",
                    c.name
                )));
            }
        }
        Ok(())
    }

    fn changed(&self, change: Change) -> Result<FinalistRequest, AnalysisError> {
        let r = &self.request;
        let mut mesh = r.mesh.analysis_source_snapshot();
        let mut settings = r.settings.clone();
        match change {
            Change::MinimumMarginDb(m) => settings.margin_db = m,
            Change::HeightM { site, value } | Change::NoiseFigureDb { site, value } => {
                let mut node = mesh
                    .get_node(site)
                    .ok_or_else(|| invalid("Missing site"))?
                    .clone();
                if matches!(change, Change::HeightM { .. }) {
                    node.antenna_height_agl = Some(value);
                } else {
                    node.receiver_noise_figure_db = Some(value);
                }
                mesh.update_node(site, node);
            }
            _ => {}
        }
        let mut pins = FinalistPins::default();
        for &id in &r.selected {
            pins.manual(&mesh, id)?;
        }
        Ok(FinalistRequest {
            mesh,
            pins,
            settings,
            selected: r.selected.clone(),
            sources: r.sources.clone(),
            placement: None,
        })
    }
}

fn count(
    base: &Validated<'_>,
    source: &CoverageSource,
    change: Change,
    cancel: &CancellationToken,
) -> Result<usize, AnalysisError> {
    let mut policy = base.study().policy.clone();
    let mut enabled = base.baseline_enabled().to_vec();
    let snapshot = base.snapshot();
    let extra = match change {
        Change::MinimumMarginDb(m) if reusable(policy.objective, change) => {
            policy.links = margin_policy(m);
            Some(CoverageEvidence::build(
                source.clone(),
                base.domain().cells,
                snapshot,
                &policy.links,
                None,
                cancel,
            )?)
        }
        Change::SiteOutage(id) => {
            if let Ok(ix) = snapshot.node_project_ids.binary_search(&id) {
                enabled[ix] = false;
            }
            None
        }
        Change::AllowEndpointTransit => {
            policy.forwarding = ForwardingRule::AllRadios;
            None
        }
        _ => return Ok(base.baseline_served().count_ones() as usize),
    };
    let domain = extra.as_ref().map_or(base.domain(), |e| &e.domain);
    let members = service_members(snapshot, &enabled, &policy)?;
    let masks = policy.site_masks(snapshot, &domain.grid.index)?;
    let mut served = DenseBitSet::new(domain.cells.len());
    for (mask, active) in masks.iter().zip(members.connected) {
        cancel.check()?;
        if active {
            served.union_with(mask);
        }
    }
    Ok(served.count_ones() as usize)
}

struct Batch<C> {
    proof: Proof<C>,
    receipts: Option<PairStudy>,
    cells: [usize; 2],
    thresholds: Vec<[usize; 2]>,
}

fn solve<C: BuildChoice>(
    r: &FinalistRequest,
    choices: [C; 2],
    change: Option<Change>,
    thresholds: &[Change],
    cancel: &CancellationToken,
) -> Result<Batch<C>, AnalysisError> {
    let mut evidence = Vec::new();
    let mut cells = [0; 2];
    let mut totals = vec![[0; 2]; thresholds.len()];
    let mut observe = |sites: &[NodeId], base: &Validated<'_>, source: &CoverageSource| {
        let i = evidence.len();
        let domain = base.domain();
        if domain.missing_directions != 0 || i >= 2 || choices[i].members() != sites {
            return Err(AnalysisError::MissingData(
                "Incomplete comparison evidence.".into(),
            ));
        }
        cells[i] = match change {
            Some(change) => count(base, source, change, cancel)?,
            None => base.baseline_served().count_ones() as usize,
        };
        for (row, &threshold) in totals.iter_mut().zip(thresholds) {
            cancel.check()?;
            row[i] = count(base, source, threshold, cancel)?;
        }
        evidence.push(ChoiceEvidence {
            site: choices[i],
            contributors: source.contributors.to_vec(),
            extent: domain.extent,
            coverage: source
                .outcome
                .service
                .ok_or_else(|| invalid("Missing receipt"))?,
            links: base.study().link_receipt,
            link_digest: base.study().link_digest,
        });
        Ok(())
    };
    let (radius_m, grid_digest, grid_cells, receipts) =
        match [choices[0].members(), choices[1].members()] {
            [[a, b], [c, d]] => {
                let proof = verify_pairs(
                    r,
                    [[*a, *b], [*c, *d]],
                    cancel,
                    &mut |pair, base, source| observe(&pair, base, source),
                )?;
                (
                    proof.domain.coverage.radius_m,
                    proof.grid_digest,
                    proof.grid_cells,
                    Some(proof),
                )
            }
            [[_], [_]] => {
                let rows = verify_observing(r, cancel, &mut |site, base, source| {
                    observe(&[site], base, source)
                })?;
                if rows.len() != 4 {
                    return Err(invalid("Incomplete verification."));
                }
                (
                    rows[0].coverage.radius_m,
                    rows[0].grid_digest,
                    rows[0].grid.len(),
                    None,
                )
            }
            _ => return Err(invalid("Expected two sites or two pairs.")),
        };
    if evidence.len() != 2 {
        return Err(invalid(
            "Two independent choices and a common grid are required.",
        ));
    }
    let proof = Proof {
        radius_m,
        grid_digest,
        grid_cells,
        choices: evidence,
    };
    Ok(Batch {
        proof,
        receipts,
        cells,
        thresholds: totals,
    })
}

fn digest(input: &impl Serialize) -> Result<Stamp, AnalysisError> {
    let mut value = serde_json::to_value(input).map_err(|e| invalid(e.to_string()))?;
    value.sort_all_objects();
    let mut hash = Sha256::new();
    hash.update(b"ridgecast/sensitivity/v1");
    serde_json::to_writer(&mut hash, &value).map_err(|e| invalid(e.to_string()))?;
    Ok(hash.finalize().into())
}

impl<C: Copy> ScenarioResult<C> {
    fn scored(
        name: String,
        margin: f64,
        key: Stamp,
        proof: usize,
        cells: [usize; 2],
        ids: [C; 2],
    ) -> Self {
        let winner = match cells[0].cmp(&cells[1]) {
            std::cmp::Ordering::Greater => Some(ids[0]),
            std::cmp::Ordering::Less => Some(ids[1]),
            std::cmp::Ordering::Equal => None,
        };
        Self {
            name,
            effective_margin_db: margin,
            proof: Some(proof),
            cells: Some(cells),
            winner,
            omission: None,
            scenario_digest: key,
        }
    }
    fn omitted(name: String, reason: String, margin: f64, key: Stamp) -> Self {
        Self {
            name,
            effective_margin_db: margin,
            proof: None,
            cells: None,
            winner: None,
            omission: Some(reason),
            scenario_digest: key,
        }
    }
}

pub fn evaluate_variants(
    base: &ComparisonBase,
    cases: &[AssumptionCase],
    cancel: &CancellationToken,
) -> Result<StabilityReport, AnalysisError> {
    cancel.check()?;
    let choices = base.validate(cases)?;
    Ok(evaluate(base, choices, cases, cancel)?.0)
}

/// The entire selected pool is held out. Only the two declared pairs compete.
pub fn evaluate_pair_variants(
    base: &ComparisonBase,
    mut pairs: [[NodeId; 2]; 2],
    cases: &[AssumptionCase],
    cancel: &CancellationToken,
) -> Result<PairReport, AnalysisError> {
    cancel.check()?;
    for pair in &mut pairs {
        pair.sort_unstable();
    }
    base.validate_inputs(cases, Some(pairs))?;
    let choices = [
        PairChoice {
            label: 'A',
            sites: pairs[0],
        },
        PairChoice {
            label: 'B',
            sites: pairs[1],
        },
    ];
    let (study, receipts) = evaluate(base, choices, cases, cancel)?;
    let mut host_pool = base.request.selected.clone();
    host_pool.sort_unstable();
    Ok(PairReport {
        max_solves: estimated_solves(study.settings.service, cases),
        max_cases: MAX_CASES,
        study,
        host_pool,
        receipts,
    })
}

fn memberships(p: &PairStudy) -> [&PairReceipt; 4] {
    [&p.baseline, &p.choices[0], &p.choices[1], &p.domain]
}

fn comparable(a: &PairReceipt, b: &PairReceipt, change: Change) -> bool {
    let radio_changed = match change {
        Change::HeightM { site, .. } | Change::NoiseFigureDb { site, .. } => {
            a.contributors.contains(&site)
        }
        _ => false,
    };
    let links = |l: LinkReceipt| (l.data_digest, l.checked_directions, l.retention_cutoff_db);
    let (x, y) = (&a.coverage, &b.coverage);
    a.sites == b.sites
        && a.contributors == b.contributors
        && x.data_digest == y.data_digest
        && x.schema == y.schema
        && x.method == y.method
        && x.requested_radius_m == y.requested_radius_m
        && x.radius_m == y.radius_m
        && x.cells == y.cells
        && a.link_receipt.map(links) == b.link_receipt.map(links)
        && (radio_changed || (x.input_digest == y.input_digest && a.link_digest == b.link_digest))
}

fn evaluate<C: BuildChoice>(
    base: &ComparisonBase,
    choices: [C; 2],
    cases: &[AssumptionCase],
    cancel: &CancellationToken,
) -> Result<(StabilityReport<C>, Vec<PairStudy>), AnalysisError> {
    let r = &base.request;
    let mut radios = Vec::new();
    let mut hubs = Vec::new();
    for n in r.mesh.nodes().filter(|n| participant(n)) {
        cancel.check()?;
        if n.is_backbone {
            hubs.push(n.id);
        }
        radios.push(
            r.mesh
                .resolve_node(n.id)
                .ok_or_else(|| invalid("Missing radio"))?,
        );
    }
    radios.sort_by_key(|n| n.id);
    hubs.sort_unstable();
    // Both coverage directions are solved even for one-way reports. The
    // worker can call the measurement selector at different wall times.
    // Reject expiring histories before a reference or cache entry exists.
    let noise = &r.mesh.config.ambient_noise;
    let timed = |radio: &ResolvedNodeProfile| {
        radio.noise_floor_mode != NoiseFloorMode::ModeledOnly
            && radio
                .measured_noise_floors
                .iter()
                .any(|m| m.measured_at != 0)
    };
    let atmospheric = noise.atmospheric.is_some();
    if noise.maximum_measurement_age_seconds > 0
        && ((atmospheric && timed(&r.settings.receiver))
            || ((atmospheric || r.settings.service == ServiceObjective::HubConnected)
                && radios.iter().any(timed)))
    {
        return Err(invalid(
            "A measured noise floor could expire during this study. On a project copy use Modeled only for radios with dated readings, or review the readings and disable measurement age checking.",
        ));
    }
    let margins: Vec<_> = cases
        .iter()
        .map(|c| c.change)
        .filter(|&v| reusable(r.settings.service, v))
        .collect();
    let reference = solve(r, choices, None, &margins, cancel)?;
    let mut receipts: Vec<_> = reference.receipts.into_iter().collect();
    let original = reference.cells;
    let mut report = StabilityReport {
        schema: if receipts.is_empty() { 1 } else { 2 },
        reference: base.name.clone(),
        choices,
        settings: r.settings.clone(),
        frequency_mhz: r.mesh.frequency_mhz,
        noise: r.mesh.config.ambient_noise.clone(),
        link_cutoff_db: r.mesh.config.snr_color_marginal,
        radios,
        hubs,
        cases: Vec::new(),
        scenarios: Vec::new(),
        evidence: vec![reference.proof],
        wins: [0; 2],
        ties: 0,
        omissions: 0,
        min_cells: original,
        max_cells: original,
        reversals: Vec::new(),
        disagreement: None,
    };
    // The reference domain receipt includes the sorted pool, including
    // unchosen hosts. Its footprint determines the common grid.
    let stamp = if receipts.is_empty() {
        digest(&report)?
    } else {
        digest(&(&report, &receipts, MAX_CASES))?
    };
    let nominal = effective(r.settings.margin_db);
    let mut totals = reference.thresholds.into_iter();
    report.scenarios.push(ScenarioResult::scored(
        base.name.clone(),
        nominal,
        stamp,
        0,
        original,
        choices,
    ));
    let mut cache = HashMap::<Stamp, ScenarioResult<C>>::new();
    for c in cases {
        cancel.check()?;
        r.sources.check()?;
        let margin = if let Change::MinimumMarginDb(m) = c.change {
            effective(m)
        } else {
            nominal
        };
        let key = digest(&(stamp, c.change))?;
        let result = if let Change::NoiseFigureDb { site, value } = c.change
            && let Some(reason) = report.noise_omission(site, value)?
        {
            ScenarioResult::omitted(c.name.clone(), reason, margin, key)
        } else if reusable(r.settings.service, c.change) {
            ScenarioResult::scored(
                c.name.clone(),
                margin,
                key,
                0,
                totals.next().ok_or_else(|| invalid("Missing threshold"))?,
                choices,
            )
        } else if let Some(prior) = cache.get(&key) {
            ScenarioResult {
                name: c.name.clone(),
                ..prior.clone()
            }
        } else {
            let request = base.changed(c.change)?;
            match solve(&request, choices, Some(c.change), &[], cancel) {
                Ok(batch) => {
                    let proof = &report.evidence[0];
                    if batch.proof.grid_digest != proof.grid_digest
                        || batch.proof.grid_cells != proof.grid_cells
                        || batch
                            .proof
                            .choices
                            .iter()
                            .zip(&proof.choices)
                            .any(|(a, b)| {
                                a.contributors != b.contributors
                                    || a.coverage.data_digest != b.coverage.data_digest
                                    || a.links.map(|l| l.data_digest)
                                        != b.links.map(|l| l.data_digest)
                            })
                    {
                        return Err(ComparisonSources::changed());
                    }
                    if let Some(new) = batch.receipts {
                        if !memberships(&receipts[0])
                            .into_iter()
                            .zip(memberships(&new))
                            .all(|(a, b)| comparable(a, b, c.change))
                        {
                            return Err(ComparisonSources::changed());
                        }
                        receipts.push(new);
                    }
                    let index = report.evidence.len();
                    report.evidence.push(batch.proof);
                    ScenarioResult::scored(c.name.clone(), margin, key, index, batch.cells, choices)
                }
                Err(AnalysisError::MissingData(reason)) => {
                    ScenarioResult::omitted(c.name.clone(), reason, margin, key)
                }
                Err(e) => return Err(e),
            }
        };
        if result.cells.is_some() {
            cache.insert(key, result.clone());
        }
        report.scenarios.push(result);
    }
    report.cases = cases.to_vec();
    report.summarize()?;
    let expected_links = r.link_source(&report.radios, cancel)?;
    let recheck = |ids: &[NodeId], coverage: ServiceReceipt, links: Option<LinkReceipt>| {
        if expected_links != links.map(|l| l.data_digest) {
            return Err(ComparisonSources::changed());
        }
        let nodes: Vec<_> = report
            .radios
            .iter()
            .filter(|r| ids.contains(&r.id))
            .cloned()
            .collect();
        r.data()
            .recheck_analysis_sources(&nodes, coverage.data_digest, cancel)
    };
    if let Some(reference) = receipts.first() {
        for row in memberships(reference) {
            recheck(&row.contributors, row.coverage, row.link_receipt)?;
        }
    } else {
        for choice in &report.evidence[0].choices {
            recheck(&choice.contributors, choice.coverage, choice.links)?;
        }
    }
    r.sources.check()?;
    cancel.check()?;
    Ok((report, receipts))
}

impl<C: BuildChoice> StabilityReport<C> {
    /// A changed profile digest alone cannot show that the receiver uses
    /// noise figure. Require a relevant receive path and modeled reference.
    fn noise_omission(&self, site: NodeId, value: f64) -> Result<Option<String>, AnalysisError> {
        let radio = self
            .radios
            .iter()
            .find(|r| r.id == site)
            .ok_or_else(|| invalid("Missing noise receiver"))?;
        if value == radio.receiver_noise_figure_db {
            return Ok(Some(format!("Site #{site} already uses {value} dB.")));
        }
        let repeater = radio.node_type == NodeType::Repeater;
        let hub = self.hubs.contains(&site);
        let uplink = self.noise.atmospheric.is_some()
            && repeater
            && self.settings.direction != ServiceDirection::Downlink;
        // A downlink begins at a hub and an uplink ends at one. An
        // incoming edge from a hub alone cannot change uplink service.
        let graph = self.settings.service == ServiceObjective::HubConnected
            && self.evidence[0].choices.iter().any(|choice| {
                choice.contributors.contains(&site)
                    && self.radios.iter().any(|other| {
                        let other_hub = self.hubs.contains(&other.id);
                        let other_repeater = other.node_type == NodeType::Repeater;
                        let down = self.settings.direction != ServiceDirection::Uplink
                            && repeater
                            && !hub
                            && (other_hub || other_repeater);
                        let up = self.settings.direction != ServiceDirection::Downlink
                            && (hub || repeater)
                            && other_repeater
                            && !other_hub;
                        other.id != site
                            && choice.contributors.contains(&other.id)
                            && (down || up)
                            && crate::engine::link_budget::node_types_can_link(other, radio)
                            && other
                                .radio
                                .pair_mhz(radio.radio, self.frequency_mhz)
                                .is_some()
                    })
            });
        if !uplink && !graph {
            return Ok(Some(format!(
                "No applicable receiver at #{site}. Site noise figure affects incoming network links and atmospheric uplink coverage. Ordinary coverage uses rated sensitivity."
            )));
        }
        // Selection depends on receiver, band, equipment and bandwidth,
        // independently of geography. Time-dependent inputs were rejected.
        let floor = calculate_noise_floor(
            NoiseFloorInput {
                receiver_coordinate: Some((radio.lat, radio.lon)),
                frequency_mhz: radio.radio.mhz(self.frequency_mhz),
                receiver_noise_figure_db: radio.receiver_noise_figure_db,
                noise_equivalent_bandwidth_hz: radio.noise_equivalent_bandwidth_hz,
                equipment_configuration_id: &radio.equipment_configuration_id,
                mode: radio.noise_floor_mode,
                measurements: &radio.measured_noise_floors,
                local: &Default::default(),
                context: None,
                population_density_per_km2: None,
                now_unix_seconds: 0,
            },
            &self.noise,
        );
        Ok(floor.selected_measurement.map(|_| {
            format!("A compatible measured floor at #{site} takes precedence over noise figure.")
        }))
    }

    fn disagreement(&self) -> Option<Disagreement<C>> {
        // With a clear reference, prefer a smallest tested reversal. A
        // tied reference can still have opposing winners in later cases.
        let (first, a) = self
            .scenarios
            .iter()
            .enumerate()
            .find_map(|(i, s)| Some((i, s.winner?)))?;
        let (second, b) = self.scenarios.iter().enumerate().find_map(|(i, s)| {
            let winner = s.winner?;
            (winner != a && (first != 0 || self.reversals.iter().any(|r| r.name == s.name)))
                .then_some((i, winner))
        })?;
        let mut checks = Vec::new();
        for i in [first, second] {
            let Some(case) = i.checked_sub(1).and_then(|j| self.cases.get(j)) else {
                continue;
            };
            let check = match case.change {
                Change::MinimumMarginDb(_) => format!(
                    "Record repeated directional margin readings at the service edge for {} and {}. Compare the observed fades with the tested reserves.",a.description(),b.description()
                ),
                Change::HeightM { site, .. } => format!(
                    "Survey the mount height at #{site} in metres above its configured ground or surface reference."
                ),
                Change::NoiseFigureDb { site, .. } => format!(
                    "Measure the receiver noise floor at #{site} on its operating channel with the installed equipment and bandwidth."
                ),
                Change::AllowEndpointTransit => {
                    "Check the operating policy and routing records for evidence that User radios can forward traffic.".into()
                }
                Change::SiteOutage(site) => format!(
                    "Check uptime and backup power records at #{site} for outages during planned service hours."
                ),
            };
            if !checks.contains(&check) {
                checks.push(check);
            }
        }
        Some(Disagreement {
            cases: [
                self.scenarios[first].name.clone(),
                self.scenarios[second].name.clone(),
            ],
            winners: [a, b],
            observation: checks.join(" "),
        })
    }

    fn summarize(&mut self) -> Result<(), AnalysisError> {
        self.ties = 0;
        self.wins = [0; 2];
        self.omissions = 0;
        let mut smallest = BTreeMap::new();
        for (i, s) in self.scenarios.iter().enumerate() {
            let Some(cells) = s.cells else {
                self.omissions += 1;
                continue;
            };
            for (k, &count) in cells.iter().enumerate() {
                self.min_cells[k] = self.min_cells[k].min(count);
                self.max_cells[k] = self.max_cells[k].max(count);
            }
            let Some(id) = s.winner else {
                self.ties += 1;
                continue;
            };
            self.wins[usize::from(id == self.choices[1])] += 1;
            if self.scenarios[0].winner.is_none_or(|old| old == id) {
                continue;
            }
            let radio = |site| {
                self.radios
                    .iter()
                    .find(|r| r.id == site)
                    .ok_or_else(|| invalid("Missing reference site"))
            };
            let (axis, diff) = match self.cases[i - 1].change {
                Change::MinimumMarginDb(_) => (
                    "Minimum margin (dB)".into(),
                    s.effective_margin_db - self.scenarios[0].effective_margin_db,
                ),
                Change::HeightM { site, value } => (
                    format!("#{site} height (m)"),
                    value - radio(site)?.antenna_height_agl,
                ),
                Change::NoiseFigureDb { site, value } => (
                    format!("#{site} noise figure (dB)"),
                    value - radio(site)?.receiver_noise_figure_db,
                ),
                Change::SiteOutage(site) => (format!("#{site} outage"), 1.),
                Change::AllowEndpointTransit => ("Endpoint transit allowed".into(), 1.),
            };
            let change = diff.abs();
            let row = smallest.entry(axis.clone()).or_insert_with(|| Reversal {
                name: s.name.clone(),
                assumption: axis,
                absolute_change: change,
            });
            if row.absolute_change > change {
                row.name.clone_from(&s.name);
                row.absolute_change = change;
            }
        }
        self.reversals = smallest.into_values().collect();
        self.disagreement = self.disagreement();
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis::{
            finalists::{FinalistPins, FinalistSettings, FinalistSources},
            fixtures::service_report_network,
        },
        headless::{SessionStore, engine::TestEngine, link::default_receiver},
        jobs::CoverageAlgorithm,
    };

    fn fixture(engine: &crate::headless::Engine) -> ComparisonBase {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let handle = store.handle(&id).unwrap();
        let mut session = handle.lock().unwrap();
        service_report_network(&mut session, engine);
        let mut weak = session.mesh.get_node(7).unwrap().clone();
        weak.lon += 0.018;
        weak.tx_power_dbm = Some(10.);
        session.mesh.update_node(7, weak);
        let mut strong = session.mesh.get_node(3).unwrap().clone();
        strong.lon -= 0.008;
        strong.id = 81;
        strong.tx_power_dbm = Some(50.);
        strong.is_backbone = false;
        session.mesh.add_node(strong);
        let mut pins = FinalistPins::default();
        for id in [7, 81] {
            pins.manual(&session.mesh, id).unwrap();
        }
        ComparisonBase {
            name: "One kit".into(),
            request: FinalistRequest {
                mesh: session.mesh.analysis_source_snapshot(),
                pins,
                selected: vec![7, 81],
                placement: None,
                sources: FinalistSources::new(
                    engine.cache_root().to_owned(),
                    engine.terrain().clone(),
                    engine.land_cover().clone(),
                    engine.population().clone(),
                ),
                settings: FinalistSettings {
                    receiver: default_receiver(),
                    algorithm: CoverageAlgorithm::VertexGrid,
                    propagation: engine.propagation(),
                    land_cover: engine.land_cover_config(),
                    requested_radius_m: 100.,
                    range_m: 1000.,
                    angular_resolution_deg: 1.,
                    margin_db: 0.,
                    direction: ServiceDirection::Downlink,
                    service: ServiceObjective::Local,
                },
            },
        }
    }

    fn case(name: &str, change: Change) -> AssumptionCase {
        AssumptionCase {
            name: name.into(),
            source: "fixture".into(),
            rationale: "compare hosts".into(),
            change,
        }
    }

    #[test]
    fn sensitivity_pairs_reverse_on_full_pool() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        base.name = "Two kits".into();
        let r = &mut base.request;
        for id in [4, 8, 9, 10, 11, 12] {
            let mut host = r.mesh.get_node(7).unwrap().clone();
            host.id = id;
            host.lat += if id == 4 { 0.024 } else { -0.02 };
            host.lon += f64::from(id) * 0.002;
            host.tx_power_dbm = Some(if id == 12 { 65. } else { 20. });
            r.mesh.add_node(host);
            r.pins.manual(&r.mesh, id).unwrap();
            r.selected.push(id);
        }
        let cancel = CancellationToken::new();
        let pairs = [[7, 4], [81, 4]];
        let cases = [
            case("High reserve", Change::MinimumMarginDb(45.)),
            case("Shared loss", Change::SiteOutage(4)),
            case("Low mast", Change::HeightM { site: 7, value: 1. }),
        ];
        let result = evaluate_pair_variants(&base, pairs, &cases, &cancel).unwrap();
        let report = &result.study;
        let [a, b] = report.choices;
        assert_eq!((a.sites, b.sites), ([4, 7], [4, 81]));
        assert_eq!(report.scenarios[0].winner, Some(a));
        assert_eq!(report.scenarios[1].winner, Some(b));
        assert_eq!(report.scenarios[1].proof, Some(0));
        assert_eq!(report.reversals[0].name, "High reserve");
        let note = &report.disagreement.as_ref().unwrap().observation;
        assert!(note.contains("A (#4 + #7)") && note.contains("B (#4 + #81)"));
        assert_eq!(result.receipts.len(), 3);
        for proof in &result.receipts {
            assert_eq!(proof.grid_digest, report.evidence[0].grid_digest);
            assert_eq!(proof.baseline.contributors, [3]);
            assert_eq!(proof.choices[0].contributors, [3, 4, 7]);
            assert_eq!(proof.choices[1].contributors, [3, 4, 81]);
            assert_eq!(proof.domain.contributors, [3, 4, 7, 8, 9, 10, 11, 12, 81]);
        }
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(
            json["host_pool"],
            serde_json::json!([4, 7, 8, 9, 10, 11, 12, 81])
        );
        assert_eq!(
            json["scenarios"][1]["winner"],
            serde_json::json!({"label":"B","sites":[4,81]})
        );
        assert_eq!(json["max_cases"], 12);
        assert_eq!(json["max_solves"], 12);
        for (i, pair) in pairs.into_iter().enumerate() {
            let mut fresh = base.changed(Change::MinimumMarginDb(0.)).unwrap();
            fresh.selected = pair.to_vec();
            for (j, margin) in [0., 45.].into_iter().enumerate() {
                fresh.settings.margin_db = margin;
                let rows = crate::analysis::finalists::verify_finalists(&fresh, &cancel).unwrap();
                assert_eq!(rows[3].served_cells, report.scenarios[j].cells.unwrap()[i]);
                if j == 0 {
                    assert_eq!(rows[2].served_cells, report.scenarios[2].cells.unwrap()[i]);
                    assert!(rows[2].served_cells < rows[3].served_cells);
                }
            }
        }
        // Map selection iteration and the order of clicks within a pair
        // have no meaning. Both must yield the same full report.
        base.request.selected.reverse();
        let repeated = evaluate_pair_variants(&base, [[4, 7], [4, 81]], &cases, &cancel).unwrap();
        assert_eq!(json, serde_json::to_value(&repeated).unwrap());
        let reversed = evaluate_pair_variants(&base, [[4, 81], [4, 7]], &[], &cancel).unwrap();
        let swapped = &reversed.study.scenarios[0];
        assert_eq!(swapped.winner.unwrap().label, 'B');
        assert_ne!(swapped.scenario_digest, report.scenarios[0].scenario_digest);
        for invalid in [[[4, 7], [7, 4]], [[7, 7], [4, 81]], [[7, 4], [81, 3]]] {
            assert!(evaluate_pair_variants(&base, invalid, &[], &cancel).is_err());
        }
        assert!(
            evaluate_pair_variants(
                &base,
                pairs,
                &[case("Excluded", Change::SiteOutage(12))],
                &cancel
            )
            .is_err()
        );
        base.request.mesh.config.snr_color_marginal = -20.;
        base.request.settings.service = ServiceObjective::HubConnected;
        let connected = evaluate_pair_variants(&base, pairs, &cases, &cancel).unwrap();
        assert!(
            connected
                .receipts
                .iter()
                .all(|p| p.domain.link_receipt.is_some() && p.baseline.link_receipt.is_some())
        );
    }

    #[test]
    fn sensitivity_rank_reversal() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        let cases = [
            case("High reserve", Change::MinimumMarginDb(45.)),
            case("Low mast", Change::HeightM { site: 7, value: 1. }),
        ];
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        let nominal_winner = report.scenarios[0].winner;
        let reserve_winner = report.scenarios[1].winner;
        assert_ne!(nominal_winner, reserve_winner);
        assert_eq!((nominal_winner, reserve_winner), (Some(7), Some(81)));
        assert_eq!(report.scenarios[0].proof, report.scenarios[1].proof);
        assert_ne!(report.scenarios[0].proof, report.scenarios[2].proof);
        assert_eq!(report.reversals[0].name, "High reserve");
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["disagreement"]["cases"],
            serde_json::json!(["One kit", "High reserve"])
        );
        assert!(
            json["disagreement"]["observation"]
                .as_str()
                .unwrap()
                .contains("margin")
        );
        base.request.settings.margin_db = 45.;
        let independent =
            crate::analysis::finalists::verify_finalists(&base.request, &Default::default())
                .unwrap();
        assert_eq!(
            report.scenarios[1].cells,
            Some([independent[1].served_cells, independent[2].served_cells])
        );
        let mut report = report;
        let omitted = ScenarioResult::omitted("Unknown".into(), "missing path".into(), 0., [0; 32]);
        assert_eq!(omitted.winner, None);
        assert_eq!(omitted.cells, None);
        let before = report.wins;
        report.scenarios.push(omitted);
        report.summarize().unwrap();
        assert_eq!(report.wins, before);
        assert_eq!(report.omissions, 1);
    }

    #[test]
    fn sensitivity_tied_reference_disagreement() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        base.request.settings.margin_db = 290.;
        let cases = [
            case("Low", Change::MinimumMarginDb(0.)),
            case("High", Change::MinimumMarginDb(45.)),
        ];
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        assert_eq!(report.scenarios[0].winner, None);
        assert_eq!(report.wins, [1, 1]);
        assert!(report.reversals.is_empty());
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json["disagreement"]["cases"],
            serde_json::json!(["Low", "High"])
        );
        assert_eq!(json["disagreement"]["winners"], serde_json::json!([7, 81]));
        assert!(
            json["disagreement"]["observation"]
                .as_str()
                .unwrap()
                .contains("margin")
        );
    }

    fn add_reading(r: &mut FinalistRequest, measured_at: u64) {
        let radio = r.mesh.resolve_node(7).unwrap();
        let mut raw = r.mesh.get_node(7).unwrap().clone();
        raw.measured_noise_floors
            .push(crate::engine::ambient_noise::MeasuredNoiseFloor {
                center_frequency_hz: Some(r.mesh.frequency_mhz * 1e6),
                frequency_range_hz: None,
                value_dbm: -103.,
                measured_at,
                duration_seconds: 10.,
                noise_equivalent_bandwidth_hz: radio.noise_equivalent_bandwidth_hz,
                equipment_configuration_id: radio.equipment_configuration_id,
                statistic: Default::default(),
                broadband_white_noise: false,
                notes: String::new(),
            });
        r.mesh.update_node(7, raw);
        r.pins.remove(7);
        r.pins.manual(&r.mesh, 7).unwrap();
    }

    #[test]
    fn sensitivity_noise_actual_uplink_and_measured_floor() {
        let engine = TestEngine::new();
        let path = engine.land_cover().cache_dir().join("nlcd_n43_w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .new_image::<tiff::encoder::colortype::Gray8>(4, 4)
            .unwrap()
            .write_data(&[11; 16])
            .unwrap();
        let mut base = fixture(&engine);
        base.request.settings.direction = ServiceDirection::Uplink;
        base.request.settings.requested_radius_m = 250.;
        base.request.mesh.frequency_mhz = 25.;
        base.request.mesh.config.ambient_noise.local_radius_m = 1.;
        base.request.mesh.config.ambient_noise.context_radius_m = 1.;
        base.request.mesh.config.ambient_noise.atmospheric =
            Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0));
        let cases = [case(
            "Noisy",
            Change::NoiseFigureDb {
                site: 7,
                value: 100.,
            },
        )];
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        let changed = report.scenarios[1].cells.unwrap();
        assert!(changed[0] < report.scenarios[0].cells.unwrap()[0]);
        add_reading(&mut base.request, 0);
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        assert_eq!(report.omissions, 1);
        assert!(
            report.scenarios[1]
                .omission
                .as_ref()
                .unwrap()
                .contains("measured")
        );
        assert_eq!(report.wins.iter().sum::<usize>() + report.ties, 1);
        let r = &mut base.request;
        let mut raw = r.mesh.get_node(7).unwrap().clone();
        raw.receiver_noise_figure_db = Some(100.);
        raw.measured_noise_floors.clear();
        r.mesh.update_node(7, raw);
        r.pins.remove(7);
        r.pins.manual(&r.mesh, 7).unwrap();
        let full = crate::analysis::finalists::verify_finalists(r, &Default::default()).unwrap();
        assert_eq!(changed, [full[1].served_cells, full[2].served_cells]);
    }

    #[test]
    fn sensitivity_noise_inapplicable_and_timed_readings() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        let cases = [case(
            "Noise",
            Change::NoiseFigureDb {
                site: 7,
                value: 35.,
            },
        )];
        for direction in [ServiceDirection::Downlink, ServiceDirection::Uplink] {
            base.request.settings.direction = direction;
            let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
            assert_eq!(report.omissions, 1);
            assert_eq!(report.scenarios[1].proof, None);
            assert_eq!(report.scenarios[1].winner, None);
        }
        base.request.settings.service = ServiceObjective::HubConnected;
        // A proposal receives from the hub only. In uplink-only service
        // with rated user coverage this noise change cannot affect service.
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        assert_eq!(report.omissions, 1);
        base.request
            .mesh
            .config
            .ambient_noise
            .maximum_measurement_age_seconds = 1;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        add_reading(&mut base.request, now - 1);
        assert!(
            matches!(evaluate_variants(&base,&cases,&Default::default()),Err(AnalysisError::InvalidInput(m)) if m.contains("age"))
        );
        base.request.settings.service = ServiceObjective::Local;
        base.request.settings.receiver.measured_noise_floors = base
            .request
            .mesh
            .get_node(7)
            .unwrap()
            .measured_noise_floors
            .clone();
        base.request.settings.receiver.measured_noise_floors[0].measured_at = now;
        base.request.settings.receiver.noise_floor_mode = NoiseFloorMode::Automatic;
        let mut raw = base.request.mesh.get_node(7).unwrap().clone();
        raw.noise_floor_mode = NoiseFloorMode::ModeledOnly;
        base.request.mesh.update_node(7, raw);
        base.request.mesh.config.ambient_noise.atmospheric =
            Some(crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(1, 0));
        assert!(
            matches!(evaluate_variants(&base,&cases,&Default::default()),Err(AnalysisError::InvalidInput(m)) if m.contains("age"))
        );
    }

    #[test]
    fn sensitivity_maximum_batch() {
        use std::time::{Duration, Instant};
        let engine = TestEngine::new();
        let base = fixture(&engine);
        let cases: Vec<_> = (1..=MAX_CASES)
            .map(|i| {
                case(
                    &format!("Height {i}"),
                    Change::HeightM {
                        site: 7,
                        value: i as f64,
                    },
                )
            })
            .collect();
        let start = Instant::now();
        let report = evaluate_variants(&base, &cases, &CancellationToken::new()).unwrap();
        assert_eq!(report.evidence.len(), 13);
        assert_eq!(report.scenarios.len(), 13);
        assert_eq!(report.wins.iter().sum::<usize>() + report.ties, 13);
        // Opt-in wall-clock probe only. Avoid scheduler timing assertions in CI.
        if std::env::var_os("RIDGECAST_SENSITIVITY_TIMING").is_some() {
            eprintln!("F3 52 solves {:?}", start.elapsed());
            let cancel = CancellationToken::new();
            std::thread::scope(|scope| {
                let worker = scope.spawn(|| evaluate_variants(&base, &cases, &cancel));
                std::thread::sleep(Duration::from_millis(50));
                let sent = Instant::now();
                cancel.cancel();
                assert!(matches!(
                    worker.join().unwrap(),
                    Err(AnalysisError::Canceled)
                ));
                eprintln!("F3 cancel to join {:?}", sent.elapsed());
            });
        }
    }
    #[test]
    fn sensitivity_connected_outage_and_noise_keep_the_domain() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        base.request.settings.service = ServiceObjective::HubConnected;
        base.request.settings.direction = ServiceDirection::TwoWay;
        base.request.mesh.config.snr_color_marginal = -20.;
        let cases = [
            case("No hub", Change::SiteOutage(3)),
            case("Role", Change::AllowEndpointTransit),
            case("Reserve", Change::MinimumMarginDb(5.)),
            case(
                "Noise",
                Change::NoiseFigureDb {
                    site: 7,
                    value: 35.,
                },
            ),
            case(
                "Duplicate",
                Change::NoiseFigureDb {
                    site: 7,
                    value: 35.,
                },
            ),
        ];
        assert_eq!(estimated_solves(base.request.settings.service, &cases), 24);
        let report = evaluate_variants(&base, &cases, &Default::default()).unwrap();
        assert_eq!(report.scenarios[1].cells, Some([0, 0]));
        assert_eq!(report.scenarios[1].winner, None);
        assert!(report.ties >= 1);
        assert_eq!(report.evidence.len(), 5);
        assert_eq!(report.scenarios[4].proof, report.scenarios[5].proof);
        assert_ne!(
            report.evidence[4].choices[0].coverage.input_digest,
            report.evidence[0].choices[0].coverage.input_digest
        );
        assert!(report.evidence.iter().all(
            |e| e.grid_digest == report.evidence[0].grid_digest && e.choices[0].links.is_some()
        ));
        assert_ne!(
            base.request
                .mesh
                .resolve_node(7)
                .unwrap()
                .receiver_noise_figure_db,
            35.
        );
    }

    #[test]
    fn sensitivity_preflight_and_cancel() {
        let engine = TestEngine::new();
        let mut base = fixture(&engine);
        let cancel = CancellationToken::new();
        let cases = vec![case("A", Change::SiteOutage(7)); 13];
        assert!(base.validate(&cases).is_err());
        assert!(
            base.validate(&[case(
                "Noise",
                Change::NoiseFigureDb {
                    site: 7,
                    value: f64::NAN
                }
            )])
            .is_err()
        );
        assert!(
            base.validate(&[case(
                "Height",
                Change::HeightM {
                    site: 55,
                    value: 7.
                }
            )])
            .is_err()
        );
        assert!(
            base.validate(&[case("Role", Change::AllowEndpointTransit)])
                .is_err()
        );
        cancel.cancel();
        assert!(matches!(
            evaluate_variants(&base, &[], &cancel),
            Err(AnalysisError::Canceled)
        ));
        base.request.settings.range_m = 500000.;
        let heavy: Vec<_> = (1..=MAX_CASES)
            .map(|i| {
                case(
                    &i.to_string(),
                    Change::HeightM {
                        site: 7,
                        value: i as f64,
                    },
                )
            })
            .collect();
        assert!(base.validate(&heavy).is_err());
    }
}
