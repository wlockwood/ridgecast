//! Bounded coordinate search over a coupled network of directional observations.
use crate::graph::models::{HeightReference, ResolvedNodeProfile};
use std::collections::HashSet;
mod validation;
pub(crate) use validation::{FitValidation, HeightAgreement};
pub(crate) use validation::{assign_folds, unordered_pair};

pub const DEFAULT_PROVISIONAL_ROOF_M: f64 = 1.5;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Candidate {
    pub height_m: f64,
    pub height_reference: HeightReference,
    pub tx_dbm: f64,
    pub gain_dbi: f64,
}

impl From<&ResolvedNodeProfile> for Candidate {
    fn from(node: &ResolvedNodeProfile) -> Self {
        Self {
            height_m: node.antenna_height_agl,
            height_reference: node.antenna_height_reference,
            tx_dbm: node.tx_power_dbm,
            gain_dbi: node.antenna_gain_dbi,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Observation {
    pub source: usize,
    pub target: usize,
    pub rssi_dbm: f64,
}

pub(crate) struct SearchResult {
    pub fitted: Vec<Candidate>,
    pub mean_absolute_error_db: f64,
    pub passes: usize,
    pub initial_mean_absolute_error_db: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Range {
    pub min: f64,
    pub max: f64,
    pub step: f64,
}

impl Range {
    fn values(self, low: f64, high: f64) -> Result<Vec<f64>, String> {
        if !self.min.is_finite()
            || !self.max.is_finite()
            || !self.step.is_finite()
            || self.min < low
            || self.max > high
            || self.min > self.max
            || self.step <= 0.0
        {
            return Err(format!(
                "Invalid range: use {low} to {high}, with a positive step."
            ));
        }
        let count = (((self.max - self.min) / self.step) + 1e-10).floor() + 1.0;
        if count > 64.0 {
            return Err("Each range may have at most 64 values.".into());
        }
        Ok((0..count as usize)
            .map(|i| (self.min + i as f64 * self.step).min(self.max))
            .collect())
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Settings {
    pub height: Range,
    pub height_search: HeightSearch,
    pub power: Range,
    pub gain: Range,
    pub radio_fit: RadioFit,
    pub allow_exceptions: bool,
    pub try_surface_mount: bool,
    pub provisional_roof_m: Option<f64>,
    pub validate_fit: bool,
    pub passes: usize,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HeightSearch {
    #[default]
    RoofsAndTowers,
    Custom,
}

// Keep more resolution near roofs and include 100, 125, and 150 ft towers.
const ROOF_AND_TOWER_HEIGHTS_M: &[f64] = &[
    1.5, 3.0, 4.5, 6.0, 9.0, 12.0, 15.0, 21.0, 30.48, 38.1, 45.72,
];

impl HeightSearch {
    fn preference_cost(self, current_m: f64, candidate_m: f64) -> f64 {
        match self {
            Self::RoofsAndTowers => {
                // A taller replacement must reduce more total error across its
                // measured paths. Existing tall mounts carry no cost.
                const ROOF_HEIGHT_M: f64 = 12.0;
                const COST_DB_PER_M: f64 = 1.2;
                (candidate_m - current_m.max(ROOF_HEIGHT_M)).max(0.0) * COST_DB_PER_M
            }
            Self::Custom => 0.0,
        }
    }
}

/// Incoming readings constrain gain independently of this site's transmit power.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RadioFit {
    Fixed,
    Power,
    Gain,
    #[default]
    PowerAndGain,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            height: Range {
                min: 3.0,
                max: 33.0,
                step: 6.0,
            },
            height_search: HeightSearch::default(),
            power: Range {
                min: 22.0,
                max: 30.0,
                step: 0.5,
            },
            gain: Range {
                min: 5.0,
                max: 8.0,
                step: 0.5,
            },
            radio_fit: RadioFit::default(),
            allow_exceptions: true,
            try_surface_mount: true,
            provisional_roof_m: None,
            validate_fit: true,
            passes: 4,
        }
    }
}

impl Settings {
    pub fn candidates(self) -> Result<Grid, String> {
        if self
            .provisional_roof_m
            .is_some_and(|height| !(0.1..=10.0).contains(&height))
        {
            return Err("Set the provisional roof mast height between 0.1 and 10 m.".into());
        }
        let heights = match self.height_search {
            HeightSearch::RoofsAndTowers => ROOF_AND_TOWER_HEIGHTS_M.to_vec(),
            HeightSearch::Custom => self.height.values(0.1, 1000.0)?,
        };
        let (powers, gains) = match self.radio_fit {
            RadioFit::PowerAndGain => (
                self.power.values(-30.0, 80.0)?,
                self.gain.values(0.0, 60.0)?,
            ),
            RadioFit::Fixed => (Vec::new(), Vec::new()),
            RadioFit::Power => (self.power.values(-30.0, 80.0)?, Vec::new()),
            RadioFit::Gain => (Vec::new(), self.gain.values(0.0, 60.0)?),
        };
        if !(1..=20).contains(&self.passes) {
            return Err("Use 1-20 passes.".into());
        }
        Ok(Grid {
            preferred: self.allow_exceptions.then_some((self.power, self.gain)),
            heights,
            powers,
            gains,
        })
    }
}

pub struct Grid {
    preferred: Option<(Range, Range)>,
    heights: Vec<f64>,
    powers: Vec<f64>,
    gains: Vec<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HeightSpan {
    pub low_m: f64,
    pub high_m: f64,
    pub count: usize,
    pub touches_limit: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct SiteFit {
    pub heights: Option<HeightSpan>,
    /// Subset meeting the same error threshold with in-band radio values.
    pub preferred_heights: Option<HeightSpan>,
    pub compared_preferences: bool,
    /// Positive when the model predicts stronger signals than were observed.
    pub excess_db: f64,
    pub power_fitted: bool,
    pub gain_fitted: bool,
    pub outside_preference: bool,
}

pub struct ProposedSite {
    pub fit: SiteFit,
    pub id: crate::graph::models::NodeId,
    pub name: String,
    pub candidate: Candidate,
    pub changed: bool,
    pub peers: usize,
    pub incoming: usize,
    pub outgoing: usize,
    pub height_agreement: Option<HeightAgreement>,
    pub provisional_roof: bool,
}

pub struct Proposal {
    pub sites: Vec<ProposedSite>,
    pub changed_sites: usize,
    pub outgoing_only_sites: usize,
    pub observations: usize,
    pub screened_observations: usize,
    pub provisional_roof_sites: usize,
    pub lower_height_sites: usize,
    pub upper_height_sites: usize,
    pub mean_absolute_error_db: f64,
    pub passes: usize,
    pub initial_mean_absolute_error_db: f64,
    pub terrain_only_baseline_mae_db: Option<f64>,
    pub validation: Option<Result<FitValidation, String>>,
    pub unavailable_links: Vec<UnavailableLink>,
}

pub struct UnavailableLink {
    pub source_id: crate::graph::models::NodeId,
    pub target_id: crate::graph::models::NodeId,
    pub source: String,
    pub target: String,
    /// Why the direction was excluded, as a sentence fragment.
    pub reason: String,
    /// Whether downloading and preparing data for this path could resolve it.
    pub preparable: bool,
}

/// Directed paths whose frozen profiles the solver keeps for the whole search.
/// Each profile owns at most 600 samples (roughly 15 KB), so this bounds the
/// profile memory near 150 MB.
const MAX_MEASURED_DIRECTIONS: usize = 10_000;

/// Extra room for differences between nominal and observed gain, reflections,
/// and errors in the advertised positions. Screen only gross inconsistencies.
const OBSERVED_RSSI_HEADROOM_DB: f64 = 12.0;

fn rssi_above_open_air_budget(
    source: &ResolvedNodeProfile,
    target: &ResolvedNodeProfile,
    frequency_mhz: f64,
    grid: &Grid,
    observed: f64,
) -> Option<f64> {
    let distance = crate::engine::terrain::haversine_distance_m(
        source.lat, source.lon, target.lat, target.lon,
    );
    if distance < 1.0 {
        return None;
    }
    let adjustment = |current: f64, values: &[f64]| {
        values.last().map_or(0.0, |&value| {
            if grid.preferred.is_some() {
                (value - current).max(0.0)
            } else {
                value - current
            }
        })
    };
    // Only the preferred-range mode allows keeping an off-grid radio value.
    // Heights and diffraction are irrelevant to this optimistic open-air budget.
    let open_air = crate::engine::link_budget::free_space_link_ceiling_db(
        source,
        target,
        frequency_mhz,
        distance,
    ) + target.rx_sensitivity_dbm
        + adjustment(source.tx_power_dbm, &grid.powers)
        + adjustment(source.antenna_gain_dbi, &grid.gains)
        + adjustment(target.antenna_gain_dbi, &grid.gains);
    let excess = observed - open_air;
    (excess.is_finite() && excess > OBSERVED_RSSI_HEADROOM_DB).then_some(excess)
}

/// Select the fixed set used by every trial. No candidate may improve its
/// score by losing a path after this preflight.
fn preflight_observations(
    current: &[Candidate],
    observations: &[Observation],
    canceled: &dyn Fn() -> bool,
    predict: &mut impl FnMut(usize, Candidate, usize, Candidate) -> Option<f64>,
) -> Result<(Vec<Observation>, Vec<Observation>), String> {
    let mut included = Vec::new();
    let mut excluded = Vec::new();
    for &observation in observations {
        if canceled() {
            return Err("Solver canceled.".into());
        }
        let source = current.get(observation.source);
        let target = current.get(observation.target);
        let (Some(&source), Some(&target)) = (source, target) else {
            return Err("Invalid starting candidate.".into());
        };
        if predict(observation.source, source, observation.target, target)
            .is_some_and(f64::is_finite)
        {
            included.push(observation);
        } else {
            excluded.push(observation);
        }
    }
    Ok((included, excluded))
}

#[derive(Default)]
struct SiteEvidence {
    peers: HashSet<usize>,
    outgoing: HashSet<usize>,
    incoming: HashSet<usize>,
}

fn site_evidence(count: usize, observations: &[Observation]) -> Vec<SiteEvidence> {
    let mut evidence: Vec<_> = (0..count).map(|_| SiteEvidence::default()).collect();
    for observation in observations {
        let (source, target) = (observation.source, observation.target);
        evidence[source].peers.insert(target);
        evidence[source].outgoing.insert(target);
        evidence[target].peers.insert(source);
        evidence[target].incoming.insert(source);
    }
    evidence
}

fn roof_surface(class: u8, height_m: f64) -> bool {
    use crate::engine::landcover::LandCoverClass::{
        self, DevelopedHighIntensity, DevelopedLowIntensity, DevelopedMediumIntensity,
    };
    matches!(
        LandCoverClass::from_value(class),
        DevelopedLowIntensity | DevelopedMediumIntensity | DevelopedHighIntensity
    ) && height_m > 0.0
        && height_m <= 20.0
}

fn provisional_roof(
    current: Candidate,
    eligible: bool,
    peers: usize,
    mast_height_m: Option<f64>,
) -> Option<Candidate> {
    if !eligible || !(1..3).contains(&peers) || current.height_reference != HeightReference::Ground
    {
        return None;
    }
    Some(Candidate {
        height_m: mast_height_m?,
        height_reference: HeightReference::Surface,
        ..current
    })
}

// Store each dimension separately. Only the mounting options require new
// propagation calculations. The first mount always has the starting settings.
struct SiteCandidates {
    preferred: Option<(Range, Range)>,
    peer_count: usize,
    mounts: Vec<Candidate>,
    powers: Vec<f64>,
    gains: Vec<f64>,
}

fn site_candidates(
    grid: &Grid,
    current: Candidate,
    evidence: &SiteEvidence,
    try_surface_mount: bool,
    fixed_roof: bool,
) -> SiteCandidates {
    let measured = !evidence.peers.is_empty();
    let options = |current: f64, values: &[f64], supported: bool, floor: f64, minimum: f64| {
        if !supported || values.is_empty() {
            return vec![current];
        }
        let mut options = values.to_vec();
        if grid.preferred.is_some() {
            // Offer lower-output equipment on a bounded half-dB grid, even
            // when the user has chosen very fine steps in the preferred band.
            let mut value = floor;
            while value < values[0] {
                options.push(value);
                value += 0.5;
            }
            if current.is_finite() && current >= minimum {
                options.push(current);
            }
            options.sort_unstable_by(f64::total_cmp);
            options.dedup();
        }
        options
    };
    let mut mounts = vec![current];
    if measured && !fixed_roof {
        mounts.extend(
            grid.heights
                .iter()
                .copied()
                .filter(|&h| h != current.height_m)
                .map(|height_m| Candidate {
                    height_m,
                    ..current
                }),
        );
        if try_surface_mount && current.height_reference == HeightReference::Ground {
            mounts.push(Candidate {
                height_reference: HeightReference::Surface,
                ..current
            });
        }
    }
    SiteCandidates {
        preferred: grid.preferred,
        peer_count: evidence.peers.len(),
        mounts,
        powers: options(
            current.tx_dbm,
            &grid.powers,
            !evidence.outgoing.is_empty(),
            10.0,
            -30.0,
        ),
        gains: options(current.gain_dbi, &grid.gains, measured, 0.0, 0.0),
    }
}

pub struct Inputs {
    pub mesh: crate::graph::routing::MeshNetwork,
    pub dataset: std::sync::Arc<super::waev::Dataset>,
    pub mappings: std::collections::HashMap<String, crate::graph::models::NodeId>,
    pub terrain: std::sync::Arc<crate::engine::terrain::TerrainManager>,
    pub land_cover: std::sync::Arc<crate::engine::landcover::LandCoverManager>,
    pub land_cover_config: crate::engine::landcover::LandCoverConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub settings: Settings,
}

/// A solver failure, with any measured links already found to be unavailable
/// so the user can still prepare them.
pub struct SolveFailure {
    pub message: String,
    pub unavailable: Vec<UnavailableLink>,
}

impl From<String> for SolveFailure {
    fn from(message: String) -> Self {
        Self {
            message,
            unavailable: Vec::new(),
        }
    }
}

impl From<&str> for SolveFailure {
    fn from(message: &str) -> Self {
        message.to_string().into()
    }
}

/// Inputs for downloading and preparing the data behind measured paths.
pub struct PrepareInputs {
    pub mesh: crate::graph::routing::MeshNetwork,
    pub directions: Vec<(crate::graph::models::NodeId, crate::graph::models::NodeId)>,
    pub terrain: std::sync::Arc<crate::engine::terrain::TerrainManager>,
    pub land_cover: std::sync::Arc<crate::engine::landcover::LandCoverManager>,
    pub land_cover_config: crate::engine::landcover::LandCoverConfig,
    pub propagation: crate::engine::propagation::PropagationSettings,
}

/// How many measured paths were prepared, out of how many attempted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrepareSummary {
    pub prepared: usize,
    pub attempted: usize,
}

/// Download and prepare terrain, land cover and surface data for each measured
/// direction, using the same full-path request the calibration evaluator reads.
/// Blocking network and disk work; run it on a worker. `None` when canceled.
pub fn prepare_paths(
    inputs: PrepareInputs,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    progress: &std::sync::atomic::AtomicUsize,
) -> Option<PrepareSummary> {
    use std::sync::atomic::Ordering;
    let canceled = || cancel.load(Ordering::Relaxed);
    let mut prepared = 0;
    for &(source, target) in &inputs.directions {
        if canceled() {
            return None;
        }
        if let (Some(src), Some(dst)) = (
            inputs.mesh.resolve_node(source),
            inputs.mesh.resolve_node(target),
        ) && crate::link_eval::prepare_link_profile_cancellable(
            &src,
            &dst,
            inputs.mesh.frequency_mhz,
            &inputs.terrain,
            &inputs.land_cover,
            &inputs.land_cover_config,
            &inputs.propagation,
            cancel,
            &canceled,
            true,
        )
        .is_some_and(|evaluation| evaluation.path_loss_db.is_finite())
        {
            prepared += 1;
        }
        progress.fetch_add(1, Ordering::Relaxed);
    }
    (!canceled()).then_some(PrepareSummary {
        prepared,
        attempted: inputs.directions.len(),
    })
}

/// Re-evaluate candidate heights against the captured terrain and propagation settings.
pub fn solve(
    inputs: Inputs,
    cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    progress: &std::sync::atomic::AtomicUsize,
) -> Result<Proposal, SolveFailure> {
    use crate::link_eval::CalibrationGap;
    use std::cell::RefCell;
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::Ordering;
    let canceled = || cancel.load(Ordering::Relaxed);
    let grid = inputs.settings.candidates()?;
    let comparison = super::waev::compare(
        &inputs.dataset,
        &inputs.mesh,
        None,
        &inputs.mappings,
        cancel,
    )?;
    let mapping: HashMap<_, _> = comparison
        .matches
        .iter()
        .filter_map(|m| m.node_id.map(|id| (m.waev_id.as_str(), id)))
        .collect();
    let has_rssi_on_frequency = comparison.links.iter().any(|row| {
        row.status != super::waev::LinkStatus::DifferentChannel && row.observed_rssi_dbm.is_some()
    });
    if !has_rssi_on_frequency {
        return Err(format!(
            "The export has no directional RSSI readings at {:.3} MHz. Under Links, clear Only comparable to see the export's channels.",
            inputs.mesh.frequency_mhz
        )
        .into());
    }
    let mut ids = BTreeMap::new();
    for row in &comparison.links {
        if row.status == super::waev::LinkStatus::DifferentChannel
            || row.observed_rssi_dbm.is_none()
        {
            continue;
        }
        if let (Some(&source), Some(&target)) = (
            mapping.get(row.source.as_str()),
            mapping.get(row.target.as_str()),
        ) {
            ids.insert(source, ());
            ids.insert(target, ());
        }
    }
    let nodes: Vec<_> = ids
        .keys()
        .filter_map(|id| inputs.mesh.resolve_node(*id))
        .collect();
    let indices: HashMap<_, _> = nodes.iter().enumerate().map(|(i, n)| (n.id, i)).collect();
    let observations: Vec<_> = comparison
        .links
        .iter()
        .filter(|row| row.status != super::waev::LinkStatus::DifferentChannel)
        .filter_map(|row| {
            let source = *indices.get(mapping.get(row.source.as_str())?)?;
            let target = *indices.get(mapping.get(row.target.as_str())?)?;
            Some(Observation {
                source,
                target,
                rssi_dbm: row.observed_rssi_dbm?,
            })
        })
        .collect();
    if observations.is_empty() {
        return Err("No measured path has both endpoints matched. Choose Compare and review station matches under Nodes.".into());
    }
    let excluded_link = |o: &Observation, reason, preparable| UnavailableLink {
        source_id: nodes[o.source].id,
        target_id: nodes[o.target].id,
        source: format!("{} (node {})", nodes[o.source].name, nodes[o.source].id),
        target: format!("{} (node {})", nodes[o.target].name, nodes[o.target].id),
        reason,
        preparable,
    };
    let mut excluded = Vec::new();
    let mut eligible = Vec::with_capacity(observations.len());
    for o in observations {
        if canceled() {
            return Err("Solver canceled.".into());
        }
        if let Some(excess) = rssi_above_open_air_budget(
            &nodes[o.source],
            &nodes[o.target],
            inputs.mesh.frequency_mhz,
            &grid,
            o.rssi_dbm,
        ) {
            excluded.push(excluded_link(&o, format!(
                "the observed RSSI exceeds the best-case free-space signal from the configured and candidate radios by {excess:.1} dB"
            ), false));
        } else {
            eligible.push(o);
        }
    }
    let screened_observations = excluded.len();
    let directions: HashSet<_> = eligible.iter().map(|o| (o.source, o.target)).collect();
    if directions.len() > MAX_MEASURED_DIRECTIONS {
        return Err(format!(
            "The solver can fit at most {MAX_MEASURED_DIRECTIONS} measured directions at once; this comparison has {}. Load a smaller Waev export.",
            directions.len()
        )
        .into());
    }
    let current: Vec<_> = nodes.iter().map(Candidate::from).collect();
    // Freeze each directed path once, and then run all candidate heights
    // against the same terrain and surface profiles. Every measured direction
    // keeps its profile for the whole search (bounded by
    // MAX_MEASURED_DIRECTIONS), so a later trial never re-reads the caches and
    // cannot see different data from the preflight.
    let mut ground_nodes = nodes.clone();
    for node in &mut ground_nodes {
        node.antenna_height_reference = HeightReference::Ground;
    }
    let mut surface_nodes = nodes.clone();
    for node in &mut surface_nodes {
        node.antenna_height_reference = HeightReference::Surface;
    }
    type Profile = Result<crate::engine::parallel::LinkEvaluation, CalibrationGap>;
    let profiles = RefCell::new(HashMap::<(usize, usize), Profile>::new());
    // RSSI for base radio settings depends on endpoint heights, not candidate
    // power or gain. Those terms are added after the geometry cache lookup.
    type PathKey = (usize, usize, u64, HeightReference, u64, HeightReference);
    type PathResult = Option<f64>;
    // Fitting both endpoints of sparse links can exceed the cache even on
    // a single pass. Evicted heights are recomputed from the frozen profiles.
    let mut paths =
        lru::LruCache::<PathKey, PathResult>::new(std::num::NonZeroUsize::new(100_000).unwrap());
    let mut predict = |source: usize, a: Candidate, target: usize, b: Candidate| {
        let key = (
            source,
            target,
            a.height_m.to_bits(),
            a.height_reference,
            b.height_m.to_bits(),
            b.height_reference,
        );
        let base_rsl = *paths.get_or_insert(key, || {
            if canceled() {
                return None;
            }
            progress.fetch_add(1, Ordering::Relaxed);
            let direction = (source, target);
            if !profiles.borrow().contains_key(&direction) {
                let prepared = crate::link_eval::evaluate_link_profile_for_calibration(
                    &nodes[source],
                    &nodes[target],
                    inputs.mesh.frequency_mhz,
                    &inputs.terrain,
                    &inputs.land_cover,
                    &inputs.land_cover_config,
                    &inputs.propagation,
                    cancel,
                );
                // A canceled read is not a property of the path; do not keep it.
                if matches!(prepared, Err(CalibrationGap::Canceled)) {
                    return None;
                }
                profiles.borrow_mut().insert(direction, prepared);
            }
            let profiles = profiles.borrow();
            let evaluated = profiles.get(&direction)?.as_ref().ok()?;
            if canceled() {
                return None;
            }
            let endpoint = |i, candidate: Candidate| match candidate.height_reference {
                HeightReference::Ground => &ground_nodes[i],
                HeightReference::Surface => &surface_nodes[i],
            };
            let received = crate::solve_height::calculate_margin_for_pair(
                evaluated,
                endpoint(source, a),
                endpoint(target, b),
                a.height_m,
                b.height_m,
                0.0,
                &inputs.land_cover_config,
            );
            (!canceled() && received.is_finite()).then_some(received)
        });
        Some(
            base_rsl? + a.tx_dbm - ground_nodes[source].tx_power_dbm + a.gain_dbi
                - ground_nodes[source].antenna_gain_dbi
                + b.gain_dbi
                - ground_nodes[target].antenna_gain_dbi,
        )
    };
    let (usable, unavailable) =
        preflight_observations(&current, &eligible, &canceled, &mut predict)?;
    if canceled() {
        return Err("Solver canceled.".into());
    }
    let gap_of = |o: &Observation| {
        match profiles.borrow().get(&(o.source, o.target)) {
            Some(Err(gap)) => *gap,
            // The profile exists but the model gave no finite signal level.
            _ => CalibrationGap::NoModelResult,
        }
    };
    excluded.extend(unavailable.into_iter().map(|o| {
        let gap = gap_of(&o);
        excluded_link(&o, gap.describe(), gap.preparable())
    }));
    let unavailable = excluded;
    if usable.is_empty() {
        let first = unavailable
            .first()
            .map(|link| {
                format!(
                    " First: {} → {}, excluded because {}.",
                    link.source, link.target, link.reason
                )
            })
            .unwrap_or_default();
        let advice = if unavailable.iter().any(|link| link.preparable) {
            " Prepare the measured paths and try again."
        } else {
            ""
        };
        return Err(SolveFailure {
            message: format!(
                "None of the {} matched measured directions could be used for fitting.{first}{advice}",
                unavailable.len()
            ),
            unavailable,
        });
    }
    // Diagnose how much legacy clutter contributes at the same physical antenna
    // heights and on the same directions. The search still uses the active model.
    let mut terrain_only_baseline_mae_db = None;
    let mut loss_terms = Vec::new();
    if inputs.land_cover_config.enabled && inputs.propagation.uses_legacy_clutter_penalty() {
        let mut bare = inputs.land_cover_config.clone();
        bare.enabled = false;
        let mut error = 0.0;
        let mut count = 0;
        for &o in &usable {
            if canceled() {
                return Err("Solver canceled.".into());
            }
            let original = predict(o.source, current[o.source], o.target, current[o.target]);
            let profiles = profiles.borrow();
            let (Some(original), Some(Ok(profile))) =
                (original, profiles.get(&(o.source, o.target)))
            else {
                continue;
            };
            let predicted = crate::solve_height::calculate_margin_for_pair(
                profile,
                &nodes[o.source],
                &nodes[o.target],
                current[o.source].height_m,
                current[o.target].height_m,
                0.0,
                &bare,
            );
            if predicted.is_finite() {
                error += (predicted - o.rssi_dbm).abs();
                count += 1;
                if inputs.settings.validate_fit {
                    let free_space = original + profile.path_loss_db
                        - crate::engine::link_budget::free_space_path_loss_db(
                            profile.freq_mhz,
                            profile.distance_m,
                        );
                    loss_terms.push(validation::LossTerms {
                        current_rsl_dbm: original,
                        terrain_excess_db: (free_space - predicted).max(0.0),
                        clutter_loss_db: (predicted - original).max(0.0),
                    });
                }
            }
        }
        if count == usable.len() {
            terrain_only_baseline_mae_db = Some(error / count as f64);
        }
    }
    let unspecified_height: Vec<_> = nodes
        .iter()
        .map(|node| {
            inputs.mesh.get_node(node.id).is_some_and(|authored| {
                authored.antenna_height_agl.is_none()
                    && authored.antenna_height_reference.is_none()
                    && authored.system_id.is_none()
            })
        })
        .collect();
    let mut roof_samples = vec![None; nodes.len()];
    if inputs.settings.provisional_roof_m.is_some() {
        let profiles = profiles.borrow();
        for o in &usable {
            if canceled() {
                return Err("Solver canceled.".into());
            }
            let Some(Ok(profile)) = profiles.get(&(o.source, o.target)) else {
                continue;
            };
            for (site, class, height) in [
                (
                    o.source,
                    profile.landcover_classes.first(),
                    profile.clutter_profile.first(),
                ),
                (
                    o.target,
                    profile.landcover_classes.last(),
                    profile.clutter_profile.last(),
                ),
            ] {
                let supports_roof = class
                    .zip(height)
                    .is_some_and(|(&class, &height)| roof_surface(class, height));
                roof_samples[site] = Some(roof_samples[site].unwrap_or(true) && supports_roof);
            }
        }
    }
    let assume_roof = |i, evidence: &SiteEvidence| {
        provisional_roof(
            current[i],
            unspecified_height[i] && roof_samples[i] == Some(true),
            evidence.peers.len(),
            inputs.settings.provisional_roof_m,
        )
    };
    let candidates_with_evidence = |evidence: &[SiteEvidence]| {
        current
            .iter()
            .zip(evidence)
            .enumerate()
            .map(|(i, (&current, evidence))| {
                let roof = assume_roof(i, evidence);
                site_candidates(
                    &grid,
                    roof.unwrap_or(current),
                    evidence,
                    inputs.settings.try_surface_mount && unspecified_height[i],
                    roof.is_some(),
                )
            })
            .collect::<Vec<_>>()
    };
    let candidates_for = |observations: &[Observation]| {
        candidates_with_evidence(&site_evidence(nodes.len(), observations))
    };
    let evidence = site_evidence(nodes.len(), &usable);
    let candidates = candidates_with_evidence(&evidence);
    let assumed_roofs: Vec<_> = evidence
        .iter()
        .enumerate()
        .map(|(i, evidence)| assume_roof(i, evidence).is_some())
        .collect();
    let provisional_roof_sites = assumed_roofs.iter().filter(|&&assumed| assumed).count();
    let result = search(
        &candidates,
        &usable,
        inputs.settings.passes,
        inputs.settings.height_search,
        &canceled,
        &mut predict,
    )?;
    let mut initial_mean_absolute_error_db = result.initial_mean_absolute_error_db;
    if provisional_roof_sites > 0 {
        let mut error = 0.0;
        for o in &usable {
            if canceled() {
                return Err("Solver canceled.".into());
            }
            let predicted = predict(o.source, current[o.source], o.target, current[o.target])
                .filter(|v| v.is_finite())
                .ok_or("The current-settings prediction could not be recovered.")?;
            error += (predicted - o.rssi_dbm).abs();
        }
        initial_mean_absolute_error_db = error / usable.len() as f64;
    }
    let fitted = &result.fitted;
    let validation = inputs.settings.validate_fit.then(|| {
        validation::evaluate(
            validation::Inputs {
                observations: &usable,
                current: &current,
                fitted,
                loss_terms: (loss_terms.len() == usable.len()).then_some(loss_terms.as_slice()),
                settings: inputs.settings,
            },
            candidates_for,
            &canceled,
            &mut predict,
        )
    });
    if canceled() {
        return Err("Solver canceled.".into());
    }
    let mut diagnostics = diagnostics::evaluate(
        &candidates,
        fitted,
        &usable,
        &grid,
        inputs.settings.height_search,
        &canceled,
        &mut predict,
    )?;
    let mut lower_height_sites = 0;
    let mut upper_height_sites = 0;
    for (i, candidate) in fitted.iter().enumerate() {
        if assumed_roofs[i] {
            diagnostics[i].heights = None;
            continue;
        }
        let height_m = candidate.height_m;
        if height_m < current[i].height_m && grid.heights.first() == Some(&height_m) {
            lower_height_sites += 1;
        }
        if height_m > current[i].height_m && grid.heights.last() == Some(&height_m) {
            upper_height_sites += 1;
        }
    }
    let mut sites: Vec<_> = nodes
        .iter()
        .enumerate()
        .filter_map(|(i, n)| {
            let site = &evidence[i];
            (!site.peers.is_empty()).then(|| {
                let candidate = fitted[i];
                let height_changed = candidate.height_m != current[i].height_m
                    || candidate.height_reference != current[i].height_reference;
                ProposedSite {
                    fit: diagnostics[i],
                    id: n.id,
                    name: n.name.clone(),
                    candidate,
                    changed: candidate != current[i],
                    peers: site.peers.len(),
                    incoming: site.incoming.len(),
                    outgoing: site.outgoing.len(),
                    provisional_roof: assumed_roofs[i],
                    height_agreement: validation
                        .as_ref()
                        .and_then(|result| result.as_ref().ok())
                        .filter(|_| height_changed && !assumed_roofs[i])
                        .map(|result| result.height_agreement[i]),
                }
            })
        })
        .collect();
    sites.sort_by_key(|site| !site.changed);
    Ok(Proposal {
        outgoing_only_sites: sites.iter().filter(|site| site.incoming == 0).count(),
        changed_sites: sites.iter().filter(|site| site.changed).count(),
        sites,
        observations: usable.len(),
        screened_observations,
        provisional_roof_sites,
        lower_height_sites,
        upper_height_sites,
        mean_absolute_error_db: result.mean_absolute_error_db,
        passes: result.passes,
        initial_mean_absolute_error_db,
        terrain_only_baseline_mae_db,
        validation,
        unavailable_links: unavailable,
    })
}

mod diagnostics;
mod search;
use search::search;

#[cfg(test)]
mod tests {
    use super::*;

    fn fixed(c: Candidate) -> SiteCandidates {
        SiteCandidates {
            preferred: None,
            peer_count: 1,
            mounts: vec![c],
            powers: vec![c.tx_dbm],
            gains: vec![c.gain_dbi],
        }
    }

    #[test]
    fn provisional_roofs_use_only_eligible_sparse_ground_mounts() {
        use crate::engine::landcover::LandCoverClass;
        let current = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 22.0,
            gain_dbi: 2.0,
        };
        let mast = Some(DEFAULT_PROVISIONAL_ROOF_M);
        assert!(!roof_surface(LandCoverClass::DevelopedOpenSpace as u8, 4.0));
        assert!(!roof_surface(LandCoverClass::EvergreenForest as u8, 20.0));
        assert!(!roof_surface(
            LandCoverClass::DevelopedHighIntensity as u8,
            20.1
        ));
        assert!(roof_surface(
            LandCoverClass::DevelopedHighIntensity as u8,
            20.0
        ));
        assert!(provisional_roof(current, true, 3, mast).is_none());
        assert!(provisional_roof(current, false, 2, mast).is_none());
        assert!(provisional_roof(current, true, 2, None).is_none());
        let expected = Candidate {
            height_m: 1.5,
            height_reference: HeightReference::Surface,
            ..current
        };
        assert_eq!(provisional_roof(current, true, 2, mast), Some(expected));
        assert_eq!(provisional_roof(current, true, 0, mast), None);
        assert!(provisional_roof(expected, true, 2, mast).is_none());
        assert!(
            Settings {
                provisional_roof_m: Some(f64::NAN),
                ..Settings::default()
            }
            .candidates()
            .is_err()
        );
    }

    #[test]
    fn radio_preferences_allow_nonnegative_exceptions_but_strict_ranges_exclude_defaults() {
        let current = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 17.0,
            gain_dbi: -6.0,
        };
        let evidence = site_evidence(
            2,
            &[Observation {
                source: 0,
                target: 1,
                rssi_dbm: -90.0,
            }],
        );
        let mut settings = Settings::default();
        let soft = settings.candidates().unwrap();
        let site = site_candidates(&soft, current, &evidence[0], false, false);
        assert!(site.powers.contains(&17.0));
        assert_eq!(site.gains.first(), Some(&0.0));
        assert_eq!(site.gains.last(), Some(&8.0));
        settings.allow_exceptions = false;
        let strict = settings.candidates().unwrap();
        let site = site_candidates(&strict, current, &evidence[0], false, false);
        assert_eq!(site.gains, strict.gains);
        assert_eq!(site.powers, strict.powers);
        let receiver = site_candidates(&strict, current, &evidence[1], false, false);
        assert_eq!(receiver.powers, [17.0]);
        let result = search(
            &[site, receiver],
            &[Observation {
                source: 0,
                target: 1,
                rssi_dbm: -110.0,
            }],
            4,
            HeightSearch::Custom,
            &|| false,
            |_, a, _, b| Some(a.tx_dbm + a.gain_dbi + b.gain_dbi - 120.0),
        )
        .unwrap();
        assert!(result.fitted.iter().all(|s| s.gain_dbi >= 5.0));
        assert_eq!(result.fitted[0].tx_dbm, 22.0);
        assert_eq!(result.fitted[1].tx_dbm, 17.0);
        settings.gain.min = -0.5;
        assert!(settings.candidates().is_err());
    }

    #[test]
    fn default_fit_offers_fine_power_and_gain_steps_together() {
        let grid = Settings::default().candidates().unwrap();
        assert!(grid.powers.contains(&23.5));
        assert!(grid.gains.contains(&6.5));
    }

    #[test]
    fn mixed_mounts_cover_low_roofs_and_tall_towers() {
        let grid = Settings::default().candidates().unwrap();
        assert_eq!(&grid.heights[..4], &[1.5, 3.0, 4.5, 6.0]);
        assert!(grid.heights.contains(&30.48));
        assert_eq!(grid.heights.last(), Some(&45.72));
    }

    #[test]
    fn tower_height_requires_a_larger_fit_improvement() {
        let roof = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 22.0,
            gain_dbi: 2.0,
        };
        let tower = Candidate {
            height_m: 45.72,
            ..roof
        };
        let mut candidates: Vec<_> = (0..5).map(|_| fixed(roof)).collect();
        candidates[0].mounts.push(tower);
        let observations: Vec<_> = (1..5)
            .map(|target| Observation {
                source: 0,
                target,
                rssi_dbm: -89.0,
            })
            .collect();
        let mut run = |directions: &[Observation], height_search| {
            candidates[0].peer_count = directions.len();
            search(
                &candidates,
                directions,
                4,
                height_search,
                &|| false,
                |_, source, _, _| Some(if source == tower { -89.0 } else { -100.0 }),
            )
            .unwrap()
        };
        assert_eq!(
            run(&observations[..1], HeightSearch::RoofsAndTowers).fitted[0],
            roof
        );
        assert_eq!(
            run(&observations, HeightSearch::RoofsAndTowers).fitted[0],
            tower
        );
        assert_eq!(
            run(&observations[..1], HeightSearch::Custom).fitted[0],
            tower
        );
        assert_eq!(
            HeightSearch::RoofsAndTowers.preference_cost(45.72, 45.72),
            0.0
        );
    }

    #[test]
    fn sparse_sites_fit_only_parameters_that_affect_their_measurements() {
        let grid = Settings::default().candidates().unwrap();
        let current = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 22.2,
            gain_dbi: 2.2,
        };
        let evidence = site_evidence(
            3,
            &[Observation {
                source: 0,
                target: 1,
                rssi_dbm: -90.0,
            }],
        );
        let options = |grid: &Grid, i| site_candidates(grid, current, &evidence[i], true, false);
        let sender = options(&grid, 0);
        assert_eq!(sender.mounts[0], current);
        assert!(
            sender
                .mounts
                .iter()
                .any(|c| c.height_reference == HeightReference::Surface)
        );
        assert!(sender.powers.contains(&22.2) && sender.powers.contains(&23.5));
        assert!(sender.gains.contains(&2.2) && sender.gains.contains(&3.5));
        let receiver = options(&grid, 1);
        assert_eq!(receiver.powers, [22.2]);
        assert_eq!(receiver.mounts, sender.mounts);
        assert_eq!(receiver.gains, sender.gains);
        let absent = options(&grid, 2);
        assert_eq!(absent.mounts, [current]);
        assert_eq!(absent.powers, [22.2]);
        assert_eq!(absent.gains, [2.2]);
        for radio_fit in [RadioFit::Power, RadioFit::Gain, RadioFit::Fixed] {
            let grid = Settings {
                radio_fit,
                ..Settings::default()
            }
            .candidates()
            .unwrap();
            let site = options(&grid, 0);
            assert_eq!(site.powers.len() > 1, radio_fit == RadioFit::Power);
            assert_eq!(site.gains.len() > 1, radio_fit == RadioFit::Gain);
        }
        let pinned = site_candidates(&grid, current, &evidence[0], true, true);
        assert_eq!(pinned.mounts, [current]);
        assert_eq!(pinned.powers, sender.powers);
    }

    #[test]
    fn repeated_support_can_outweigh_the_preference_for_current_radio_settings() {
        let start = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 22.0,
            gain_dbi: 6.0,
        };
        let observations: Vec<_> = (1..=6)
            .map(|source| Observation {
                source,
                target: 0,
                rssi_dbm: -94.0,
            })
            .collect();
        let fit = |readings: &[Observation]| {
            let mut sites: Vec<_> = (0..=6).map(|_| fixed(start)).collect();
            sites[0].gains = (0..=16).map(|i| i as f64 * 0.5).collect();
            search(
                &sites,
                readings,
                4,
                HeightSearch::Custom,
                &|| false,
                |_, _, _, receiver| Some(-96.0 + receiver.gain_dbi),
            )
            .unwrap()
        };
        let sparse = fit(&observations[..1]);
        let supported = fit(&observations);
        assert!(sparse.fitted[0].gain_dbi < start.gain_dbi);
        assert!(sparse.fitted[0].gain_dbi > 2.0);
        assert_eq!(supported.fitted[0].gain_dbi, 2.0);
        assert_eq!(supported.fitted[0].tx_dbm, start.tx_dbm);
        assert_eq!(supported.mean_absolute_error_db, 0.0);
        assert_eq!(
            sparse.mean_absolute_error_db,
            sparse.fitted[0].gain_dbi - 2.0
        );
    }

    #[test]
    fn joint_fit_recovers_height_gain_and_power_from_two_peers() {
        let start = Candidate {
            height_m: 6.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 22.0,
            gain_dbi: 2.0,
        };
        let expected = Candidate {
            height_m: 7.0,
            tx_dbm: 23.5,
            gain_dbi: 3.5,
            ..start
        };
        // The two paths have different sensitivities to height. Incoming
        // readings identify gain, and outgoing readings constrain TX power.
        let signal = |i, a: Candidate, j, b: Candidate| {
            let height = if i == 0 { a.height_m } else { b.height_m };
            Some(a.tx_dbm + a.gain_dbi + b.gain_dbi + (i + j) as f64 * height - 130.0)
        };
        let truth = [expected, start, start];
        let observations = [(0, 1), (1, 0), (0, 2), (2, 0)].map(|(source, target)| Observation {
            source,
            target,
            rssi_dbm: signal(source, truth[source], target, truth[target]).unwrap(),
        });
        let grid = Settings::default().candidates().unwrap();
        let evidence = site_evidence(3, &observations);
        let site = site_candidates(&grid, start, &evidence[0], false, false);
        let result = search(
            &[site, fixed(start), fixed(start)],
            &observations,
            4,
            HeightSearch::RoofsAndTowers,
            &|| false,
            signal,
        )
        .unwrap();
        assert_eq!(result.fitted, truth);
        assert_eq!(result.mean_absolute_error_db, 0.0);
    }

    #[test]
    fn rssi_consistency_screen_uses_headroom_and_active_radio_candidates() {
        use crate::graph::models::NodeProfile;
        let source = NodeProfile {
            lat: 47.5,
            lon: -122.5,
            ..Default::default()
        }
        .resolve(None);
        let target = NodeProfile {
            lat: 47.9,
            lon: -122.5,
            ..Default::default()
        }
        .resolve(None);
        let grid = Settings::default().candidates().unwrap();
        assert!(
            rssi_above_open_air_budget(&source, &target, 910.525, &grid, -33.2).unwrap() > 40.0
        );
        assert!(rssi_above_open_air_budget(&source, &target, 910.525, &grid, -85.0).is_none());
        assert!(rssi_above_open_air_budget(&source, &source, 910.525, &grid, -33.2).is_none());

        let higher_power = Settings {
            radio_fit: RadioFit::Power,
            power: Range {
                min: 50.0,
                max: 50.0,
                step: 1.0,
            },
            ..Settings::default()
        }
        .candidates()
        .unwrap();
        assert!(rssi_above_open_air_budget(&source, &target, 910.525, &grid, -66.0).is_some());
        assert!(
            rssi_above_open_air_budget(&source, &target, 910.525, &higher_power, -66.0).is_none()
        );
    }

    #[test]
    fn starting_preflight_reports_unavailable_links_without_changing_the_fit_set() {
        let a = Candidate {
            height_m: 1.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 0.0,
            gain_dbi: 0.0,
        };
        let observations = vec![
            Observation {
                source: 0,
                target: 1,
                rssi_dbm: -90.0,
            },
            Observation {
                source: 1,
                target: 0,
                rssi_dbm: -100.0,
            },
        ];
        let (included, excluded) =
            preflight_observations(&[a, a], &observations, &|| false, &mut |source, _, _, _| {
                (source == 0).then_some(-90.0)
            })
            .unwrap();
        assert_eq!(included.len(), 1);
        assert_eq!(included[0].source, 0);
        assert_eq!(excluded.len(), 1);
        assert_eq!(excluded[0].source, 1);
        let evidence = site_evidence(3, &included);
        assert_eq!(evidence[0].peers, HashSet::from([1]));
        assert_eq!(evidence[0].outgoing, HashSet::from([1]));
        assert_eq!(evidence[1].peers, HashSet::from([0]));
        assert!(evidence[1].outgoing.is_empty());
        assert!(evidence[2].peers.is_empty());
    }

    #[test]
    fn decimal_range_includes_reachable_endpoint() {
        let values = Range {
            min: 0.1,
            max: 0.3,
            step: 0.1,
        }
        .values(0.0, 1.0)
        .unwrap();
        assert_eq!(values.len(), 3);
        assert!((values[2] - 0.3).abs() < 1e-12);
    }

    #[test]
    fn coupled_network_search_uses_both_directions_and_preserves_a_fixed_peer() {
        let observations = vec![
            Observation {
                source: 0,
                target: 1,
                rssi_dbm: -80.0,
            },
            Observation {
                source: 1,
                target: 0,
                rssi_dbm: -90.0,
            },
        ];
        let start = Candidate {
            height_m: 5.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 10.0,
            gain_dbi: 0.0,
        };
        let mut candidates = [fixed(start), fixed(start)];
        candidates[0].powers.push(20.0);
        let result = search(
            &candidates,
            &observations,
            4,
            HeightSearch::Custom,
            &|| false,
            |_, a, _, b| Some(a.tx_dbm + a.gain_dbi + b.gain_dbi - 100.0),
        )
        .unwrap();
        assert_eq!(result.fitted[0].tx_dbm, 20.0);
        assert_eq!(result.fitted[1], start);
        assert_eq!(result.mean_absolute_error_db, 0.0);
    }

    #[test]
    fn search_rejects_missing_predictions_instead_of_rewarding_them() {
        let c = Candidate {
            height_m: 1.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 0.0,
            gain_dbi: 0.0,
        };
        let observations = vec![Observation {
            source: 0,
            target: 1,
            rssi_dbm: -100.0,
        }];
        assert!(
            search(
                &[fixed(c), fixed(c)],
                &observations,
                2,
                HeightSearch::Custom,
                &|| false,
                |_, _, _, _| None
            )
            .is_err()
        );
    }

    #[test]
    fn ranges_are_bounded_and_search_honors_cancellation() {
        let mut settings = Settings {
            height_search: HeightSearch::Custom,
            ..Settings::default()
        };
        let grid = settings.candidates().unwrap();
        assert_eq!(grid.heights, [3.0, 9.0, 15.0, 21.0, 27.0, 33.0]);
        assert_eq!(grid.gains.len(), 7);
        assert_eq!(grid.gains[0], 5.0);
        assert_eq!(grid.powers.len(), 17);
        settings.height.step = 0.1;
        assert!(settings.candidates().is_err());
        settings.height.step = 0.0;
        assert!(settings.candidates().is_err());
        let c = Candidate {
            height_m: 1.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 0.0,
            gain_dbi: 0.0,
        };
        let observations = vec![Observation {
            source: 0,
            target: 1,
            rssi_dbm: -100.0,
        }];
        let result = search(
            &[fixed(c), fixed(c)],
            &observations,
            1,
            HeightSearch::Custom,
            &|| true,
            |_, _, _, _| Some(-100.0),
        );
        assert!(matches!(result, Err(error) if error.contains("canceled")));
    }

    #[test]
    fn unavailable_trial_does_not_replace_complete_candidate() {
        let a = Candidate {
            height_m: 1.0,
            height_reference: HeightReference::Ground,
            tx_dbm: 0.0,
            gain_dbi: 0.0,
        };
        let b = Candidate { height_m: 2.0, ..a };
        let observations = vec![Observation {
            source: 0,
            target: 1,
            rssi_dbm: -100.0,
        }];
        let result = search(
            &[
                SiteCandidates {
                    mounts: vec![a, b],
                    ..fixed(a)
                },
                fixed(a),
            ],
            &observations,
            2,
            HeightSearch::Custom,
            &|| false,
            |_, src, _, _| (src.height_m == 1.0).then_some(-90.0),
        )
        .unwrap();
        assert_eq!(result.fitted, [a, a]);
        assert_eq!(result.mean_absolute_error_db, 10.0);
    }
}
