//! Generating a coverage map, as a job.
//!
//! The run itself lives in [`crate::coverage_run`], shared with the desktop
//! application. This module is the job wrapper: it drains the batch channel,
//! reports phases, and turns a pile of cells into something a caller can act on.
//!
//! # Why the result is summarised
//!
//! A coverage run can produce up to 250,000 cells. Returning them all would be tens
//! of megabytes of JSON that no caller can reason about, so the default answer is
//! a summary: area by band, population reached, and the extent covered. The cells
//! themselves are available on request, and can be written to a GeoJSON file
//! rather than returned inline.

use super::engine::Engine;
use super::jobs::JobContext;
use super::session::{Bounds, Session};
use crate::coverage_bands::{SignalBand, signal_band};
use crate::coverage_run::{
    CoverageRun, CoverageRunPolicy, FULL_COVERAGE_CELL_BUDGET, HEX_AREA_PER_RADIUS_SQUARED,
    MIN_COVERAGE_HEX_RADIUS_M,
};
use crate::engine::population::PopulationManager;
use crate::graph::models::{HeightReference, NodeId, ResolvedNodeProfile};
use crate::jobs::cell_area_km2;
use crate::jobs::{CoverageMergeMode, CoverageMode, CoverageUpdate, HexCell};
use std::sync::mpsc;
use std::time::Duration;

/// A place to compute coverage from that is not a node in the network.
///
/// Comparing candidate sites is a core planning question, and the candidates
/// are usually not nodes yet: a licensee address, a hilltop, somewhere someone
/// pointed at on a map. Requiring them to be added to the network first meant
/// mutating the network being asked about, which risks a save writing an
/// imaginary node into someone's file.
///
/// A place carries no radio of its own, so anything left `None` is taken from
/// the run's receiver, whose values the caller can see and state.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct PlaceTransmitter {
    /// What to call it in results. A candidate's callsign or address reads far
    /// better in a ranking than a coordinate pair.
    pub name: String,
    pub lat: f64,
    pub lon: f64,
    /// Metres above ground. A mast and a handheld are not the same site.
    pub antenna_height_m: Option<f64>,
    pub tx_power_dbm: Option<f64>,
    pub antenna_gain_dbi: Option<f64>,
}

/// A transmitter a coverage run computes from: a node, or a bare place.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub enum CoverageTransmitter {
    /// A node already in the session, which brings its own radio.
    Node(NodeId),
    /// Somewhere that is not a node.
    Place(PlaceTransmitter),
}

impl CoverageTransmitter {
    pub fn place(name: impl Into<String>, lat: f64, lon: f64) -> Self {
        Self::Place(PlaceTransmitter {
            name: name.into(),
            lat,
            lon,
            antenna_height_m: None,
            tx_power_dbm: None,
            antenna_gain_dbi: None,
        })
    }
}

/// How a coverage run should be set up.
#[derive(Clone, Debug)]
pub struct CoverageRequest {
    /// Transmitters to compute. Empty means every enabled node in the session.
    pub transmitters: Vec<CoverageTransmitter>,
    /// Cell size in metres. The dominant cost, along with range.
    pub resolution_m: f64,
    /// Default evaluation radius for nodes without an override, in metres.
    pub range_m: f64,
    /// Angular step for the radial sweep, in degrees.
    pub angular_resolution_deg: f64,
    /// TX coverage asks where this node can be heard; RX asks where it can hear.
    pub mode: CoverageMode,
    pub algorithm: crate::jobs::CoverageAlgorithm,
    /// How overlapping footprints combine.
    pub merge_mode: CoverageMergeMode,
    /// The receiver assumed in every cell.
    pub receiver: ResolvedNodeProfile,
    /// Proceed even when the run needs more decoded terrain than the cache budget
    /// allows. Off by default: the budget exists to stop a run thrashing the
    /// cache or exhausting memory.
    pub accept_terrain_budget: bool,
    /// Return every cell, not just the summary.
    pub include_cells: bool,
    /// Opt in to an exact-resolution headless run with this node-cell budget.
    pub cell_budget: Option<usize>,
    /// Limit unique coverage to this node among the run's comparison transmitters.
    pub unique_target: Option<NodeId>,
    /// The saved project inputs, when replaying a desktop workspace.
    pub(crate) project: Option<ProjectCoverageInputs>,
}

#[derive(Clone, Debug)]
pub(crate) struct ProjectCoverageInputs {
    pub land_cover: crate::engine::landcover::LandCoverConfig,
    pub minimum_margin_db: f64,
    pub unique_target: Option<crate::graph::models::NodeId>,
}

/// Use the already-verified engine copies of the same rasters. A project path
/// is descriptive input, so replay never opens a raster named by the project.
pub(crate) fn replay_land_cover(
    engine: &Engine,
    settings: &crate::engine::landcover::LandCoverConfig,
) -> Result<crate::engine::landcover::LandCoverConfig, String> {
    let registered = engine.land_cover().worldcover_sources();
    let same_rasters = settings.worldcover_sources.len() == registered.len()
        && settings
            .worldcover_sources
            .iter()
            .zip(&registered)
            .all(|(source, registered)| {
                let mut source = source.clone();
                source.name.clone_from(&registered.name);
                source.original_path.clone_from(&registered.original_path);
                source.cached_path.clone_from(&registered.cached_path);
                source == *registered
            });
    if !same_rasters {
        return Err("The project's registered land-cover rasters differ from the current MCP engine. Register the same sources before replaying this workspace.".into());
    }
    let mut settings = settings.clone();
    settings.worldcover_sources = registered;
    Ok(settings)
}

/// The largest area a single run may cover, in square kilometres.
///
/// Cells grow with area over resolution squared, and the run holds them all in
/// memory. This bound is what turns "50 km range at 25 m cells" into an
/// immediate, explained refusal rather than an out-of-memory kill an hour in.
pub const MAX_COVERAGE_AREA_KM2: f64 = 40_000.0;

/// The largest number of cells a single run may produce.
pub const MAX_COVERAGE_CELLS: f64 = FULL_COVERAGE_CELL_BUDGET as f64;

/// Sizing for the coverage request's resolved radios, before overlaps are merged.
#[derive(Clone, Copy, Debug)]
pub struct CoverageWorkload {
    pub node_count: usize,
    pub estimated_cells: f64,
    minimum_range_m: f64,
    maximum_range_m: f64,
}

impl CoverageRequest {
    /// Defaults for general coverage planning.
    pub fn new(receiver: ResolvedNodeProfile) -> Self {
        Self {
            transmitters: Vec::new(),
            resolution_m: 100.0,
            range_m: 8_000.0,
            angular_resolution_deg: 1.0,
            mode: CoverageMode::TxCoverage,
            algorithm: crate::jobs::CoverageAlgorithm::RadialSweep,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            receiver,
            accept_terrain_budget: false,
            include_cells: false,
            cell_budget: None,
            unique_target: None,
            project: None,
        }
    }

    /// Replays the saved desktop selection and RF inputs rather than using ad hoc defaults.
    pub fn from_project(session: &Session) -> Result<Self, String> {
        let config = &session.mesh.config;
        let saved = config.coverage_workspace.as_ref().ok_or(
            "This network has no saved desktop coverage workspace. Open and save it in RidgeCast or supply coverage inputs explicitly.",
        )?;
        let mut request = Self::new(saved.test_node.resolve(None));
        let selected: std::collections::HashSet<NodeId> = saved
            .selected_nodes
            .iter()
            .copied()
            .filter(|id| session.mesh.get_node(*id).is_some())
            .collect();
        let mut radios: Vec<NodeId> = selected
            .iter()
            .copied()
            .filter(|id| {
                session.mesh.get_node(*id).is_some_and(|node| {
                    node.enabled
                        && !node.hidden
                        && node.node_type != crate::graph::models::NodeType::Marker
                })
            })
            .collect();
        if radios.is_empty() {
            return Err("The saved coverage workspace has no eligible selected radios. Save a selection in RidgeCast or supply coverage inputs explicitly.".into());
        }
        request.resolution_m = config.coverage_hex_resolution_m;
        request.range_m = config.coverage_range_m;
        request.angular_resolution_deg = saved.angular_resolution_deg.clamp(0.1, 45.0);
        request.mode = saved.mode;
        request.algorithm = saved.algorithm;
        request.merge_mode = match saved.merge_mode {
            CoverageMergeMode::BestUnit | CoverageMergeMode::Redundancy if radios.len() < 2 => {
                CoverageMergeMode::MaxFadeMargin
            }
            CoverageMergeMode::UniqueCoverage if selected.len() != 1 => {
                CoverageMergeMode::MaxFadeMargin
            }
            mode => mode,
        };
        let unique_target = if request.merge_mode == CoverageMergeMode::UniqueCoverage {
            let target = radios[0];
            radios = session
                .mesh
                .nodes()
                .filter(|node| {
                    node.enabled
                        && !node.hidden
                        && node.node_type != crate::graph::models::NodeType::Marker
                })
                .map(|node| node.id)
                .collect();
            Some(target)
        } else {
            None
        };
        // The solver sizes its merged grid around the first radio's latitude.
        // Match the desktop's most-recent selection first and node ID tie-break.
        let recency: std::collections::HashMap<_, _> = saved
            .selection_order
            .iter()
            .enumerate()
            .map(|(index, &id)| (id, index))
            .collect();
        radios.sort_unstable_by_key(|id| (std::cmp::Reverse(recency.get(id)), *id));
        request.transmitters = radios.into_iter().map(CoverageTransmitter::Node).collect();
        request.project = Some(ProjectCoverageInputs {
            land_cover: saved.land_cover.clone(),
            minimum_margin_db: saved.threshold_db.clamp(-20.0, 50.0),
            unique_target,
        });
        Ok(request)
    }

    pub(crate) fn minimum_margin_db(&self, config: &crate::graph::routing::NetworkConfig) -> f64 {
        match self.merge_mode {
            CoverageMergeMode::MaxFadeMargin => self
                .project
                .as_ref()
                .map_or(config.snr_color_marginal, |project| {
                    project.minimum_margin_db
                }),
            CoverageMergeMode::BestUnit
            | CoverageMergeMode::Redundancy
            | CoverageMergeMode::UniqueCoverage => config.best_unit_threshold,
        }
    }

    pub(crate) fn unique_target(&self) -> Option<NodeId> {
        self.unique_target.or_else(|| {
            self.project
                .as_ref()
                .and_then(|project| project.unique_target)
        })
    }

    /// Validates and sizes the run from the same transmitter inputs the worker will use.
    pub fn plan(&self, session: &Session) -> Result<CoverageWorkload, String> {
        let nodes = resolve_transmitters(session, &self.transmitters)?;
        self.validate_nodes(&nodes)
    }

    fn validate_nodes(&self, nodes: &[ResolvedNodeProfile]) -> Result<CoverageWorkload, String> {
        if nodes.is_empty() {
            return Err(
                "no enabled nodes to compute coverage for. Add a node, or enable one.".to_string(),
            );
        }
        if nodes.len() > 4096 {
            return Err("A coverage run supports up to 4096 transmitters.".into());
        }
        let mut ids = std::collections::HashSet::with_capacity(nodes.len());
        if nodes.iter().any(|node| !ids.insert(node.id)) {
            return Err("The coverage transmitter list contains duplicate node IDs.".into());
        }
        if let Some(target) = self.unique_target()
            && (self.merge_mode != CoverageMergeMode::UniqueCoverage
                || !nodes.iter().any(|node| node.id == target))
        {
            return Err(
                "unique_target must be one of the transmitters in a unique coverage run.".into(),
            );
        }
        if let Some(budget) = self.cell_budget {
            if !(1..=crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS).contains(&budget) {
                return Err(format!(
                    "cell_budget must be between 1 and {}.",
                    crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS
                ));
            }
            if self.include_cells {
                return Err("cell_budget cannot be combined with include_cells; export the retained coverage instead.".into());
            }
        }
        if !(MIN_COVERAGE_HEX_RADIUS_M..=5_000.0).contains(&self.resolution_m) {
            return Err(format!(
                "resolution_m must lie within {MIN_COVERAGE_HEX_RADIUS_M}..5000; got {}",
                self.resolution_m
            ));
        }
        let min_range_m = if self.project.is_some() { 100.0 } else { 500.0 };
        if !(min_range_m..=500_000.0).contains(&self.range_m) {
            return Err(format!(
                "range_m must lie within {min_range_m}..500000; got {}",
                self.range_m
            ));
        }
        let max_step = if self.project.is_some() { 45.0 } else { 30.0 };
        if !(0.1..=max_step).contains(&self.angular_resolution_deg) {
            return Err(format!(
                "angular_resolution_deg must lie within 0.1..{max_step}; got {}",
                self.angular_resolution_deg
            ));
        }

        let node_count = nodes.len();
        let mut area_m2 = 0.0;
        let mut headless_grid_area_m2 = 0.0;
        let mut minimum_range_m = f64::INFINITY;
        let mut maximum_range_m: f64 = 0.0;
        for node in nodes {
            let range_m = node.coverage_range_m.unwrap_or(self.range_m);
            if !range_m.is_finite() || range_m <= 0.0 {
                return Err(format!(
                    "{} has an invalid coverage range of {range_m} m; set a positive, finite range override or use range_m.",
                    node.name
                ));
            }
            minimum_range_m = minimum_range_m.min(range_m);
            maximum_range_m = maximum_range_m.max(range_m);
            area_m2 += std::f64::consts::PI * range_m.powi(2);
            if self.cell_budget.is_some() {
                if range_m > 500_000.0 || node.lat.abs() + range_m / 110_500.0 >= 89.0 {
                    return Err(format!(
                        "{} has a range above 500 km or a footprint reaching 89° latitude, outside the exact headless grid limits.",
                        node.name
                    ));
                }
                // Use the smallest ground cell in the footprint and allow for cells along its edge.
                let scale = crate::coverage_run::headless_ground_x_scale(node.lat, range_m);
                headless_grid_area_m2 += std::f64::consts::PI
                    * (range_m + self.resolution_m * 2.0).powi(2)
                    / scale.min(1.0);
            }
        }
        let area_km2 = area_m2 / 1_000_000.0;
        if self.cell_budget.is_none() && area_km2 > MAX_COVERAGE_AREA_KM2 {
            return Err(format!(
                "this run covers about {area_km2:.0} km^2 across {node_count} node(s), beyond the \
                 {MAX_COVERAGE_AREA_KM2:.0} km^2 limit. Reduce range_m or node range overrides, \
                 or compute fewer nodes at once."
            ));
        }
        // Count requested cells in each footprint before overlaps merge or the solver coarsens.
        let cell_area_m2 = HEX_AREA_PER_RADIUS_SQUARED * self.resolution_m.powi(2);
        let estimated_cells = if self.cell_budget.is_some() {
            headless_grid_area_m2
        } else {
            area_m2
        } / cell_area_m2;
        let cell_limit = self
            .cell_budget
            .map_or(MAX_COVERAGE_CELLS, |limit| limit as f64);
        if estimated_cells > cell_limit {
            return Err(format!(
                "this run requests about {estimated_cells:.0} cells, beyond the \
                 {cell_limit:.0} limit. Raise cell_budget for an exact headless run, increase resolution_m, \
                 or reduce range_m or node range overrides."
            ));
        }
        Ok(CoverageWorkload {
            node_count,
            estimated_cells,
            minimum_range_m,
            maximum_range_m,
        })
    }
}

/// Area and population reached at one signal band.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BandCoverage {
    pub band: &'static str,
    pub cells: u64,
    pub area_km2: f64,
    /// Population estimate over the sampled cells in this band, or `None` if none were sampled.
    pub population: Option<f64>,
    pub population_sampled_cells: u64,
}

/// What a finished coverage run produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageOutcome {
    /// Exact immutable run inputs; retained artifacts consume this instead of live settings.
    #[serde(skip)]
    pub frozen_provenance: Option<super::coverage_archive::CoverageProvenance>,
    pub nodes_computed: usize,
    pub algorithm: crate::jobs::CoverageAlgorithm,
    pub direction: CoverageMode,
    pub merge_mode: CoverageMergeMode,
    pub test_radio: ResolvedNodeProfile,
    pub minimum_margin_db: f64,
    pub resolution_m: f64,
    /// Default radius from the request or saved project.
    pub range_m: f64,
    pub minimum_effective_range_m: f64,
    pub maximum_effective_range_m: f64,
    /// Cells reaching at least the marginal threshold.
    pub covered_cells: u64,
    pub covered_area_km2: f64,
    /// Population estimate over the covered cells with data, or `None` if none were sampled.
    pub covered_population: Option<f64>,
    pub covered_population_sampled_cells: u64,
    /// Breakdown by band, best first.
    pub bands: Vec<BandCoverage>,
    /// The extent of the cells that were evaluated, whatever they came out at.
    ///
    /// Deliberately not the extent of the *covered* cells. Consumers use this to
    /// decide whether a run reached an area at all, and a run that evaluated
    /// ground and found it all dead has still reached it. `None` means nothing
    /// was evaluated.
    pub bounds: Option<Bounds>,
    /// Cells that could not be answered because terrain was missing and
    /// downloads were off. Non-zero means the map has holes that are not
    /// genuinely uncovered ground.
    pub unavailable_cells: u64,
    /// Every cell, only when asked for.
    pub cells: Option<Vec<CoverageCell>>,
    pub assumptions: Vec<String>,
    pub summary: String,
}

#[derive(Default)]
struct BandTally {
    area_km2: f64,
    centers: Vec<(f64, f64)>,
}

/// One coverage cell, in a form a caller can map.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageCell {
    pub lat: f64,
    pub lon: f64,
    /// Fade margin at this cell, in dB.
    pub fade_margin_db: f64,
    pub band: &'static str,
}

/// Runs a coverage calculation to completion.
///
/// Blocks until the run finishes or is cancelled, so call it from inside a job, never the caller's
/// interactive thread. Fails on a terrain-budget overrun, cancellation (`"cancelled"`), or
/// terrain settings changing mid-run. Returns the summary and the raw
/// cells, because several later operations — exporting, ranking sites by coverage
/// added, the coverage-index analyses — need the cells rather than the summary, and
/// recomputing minutes of work for each would be absurd. A caller that does not
/// want them can drop them.
pub fn run_coverage(
    engine: &Engine,
    session: &Session,
    request: &CoverageRequest,
    context: &JobContext,
) -> Result<(CoverageOutcome, Vec<HexCell>), String> {
    let nodes = resolve_transmitters(session, &request.transmitters)?;
    let workload = request.validate_nodes(&nodes)?;

    let config = &session.mesh.config;
    let (snr_good, snr_fair, snr_marginal) = (
        config.snr_color_good,
        config.snr_color_fair,
        config.snr_color_marginal,
    );

    let (sender, receiver) = mpsc::sync_channel::<CoverageUpdate>(4);
    let budget_exceeded = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
    let reported = budget_exceeded.clone();
    // Seqlock-style counter: odd while terrain settings are mid-update. It is re-read after the
    // run so a result computed across a settings change is discarded rather than retained.
    let terrain_revision = engine.terrain().configuration_revision();
    if !terrain_revision.is_multiple_of(2) {
        return Err("Terrain source settings are changing; retry coverage once the settings update finishes.".into());
    }
    let land_cover_config = if let Some(project) = &request.project {
        replay_land_cover(engine, &project.land_cover)?
    } else {
        engine.land_cover_config()
    };
    let engine_model_before = request
        .project
        .as_ref()
        .map(|_| super::coverage_archive::model_fingerprint(engine))
        .transpose()?;
    let propagation = engine.propagation();
    let mut provenance = super::coverage_archive::CoverageProvenance::from_models(
        session,
        request,
        &propagation,
        &engine.terrain().config(),
        &land_cover_config,
    )?;

    // Expand the implicit all-radio request once, in actual solver order.
    if provenance.transmitters.is_empty() {
        provenance.transmitters = nodes
            .iter()
            .map(|node| CoverageTransmitter::Node(node.id))
            .collect();
    }
    provenance.map_sites = Some(
        nodes
            .iter()
            .map(|node| crate::coverage_map::MapSite {
                id: Some(node.id),
                name: node.name.clone(),
                lat: node.lat,
                lon: node.lon,
            })
            .collect(),
    );
    let worker_cancel = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(context.version()));
    let run = CoverageRun {
        shared_surface_context: Default::default(),
        nodes: nodes.clone(),
        is_preview: false,
        target_nodes: request
            .unique_target()
            .map(|target| std::collections::HashSet::from([target])),
        policy: if let Some(cell_budget) = request.cell_budget {
            CoverageRunPolicy::Headless {
                cell_budget,
                accept_terrain_budget: request.accept_terrain_budget,
            }
        } else if request.accept_terrain_budget {
            CoverageRunPolicy::BudgetConfirmed
        } else {
            CoverageRunPolicy::Normal
        },
        test_node: request.receiver.clone(),
        mode: request.mode,
        merge_mode: request.merge_mode,
        algorithm: request.algorithm,
        frequency_mhz: session.mesh.frequency_mhz,
        snr_threshold: request.minimum_margin_db(config),
        best_unit_threshold: config.best_unit_threshold,
        snr_good,
        snr_fair,
        snr_marginal,
        smooth_coverage_colors: config.smooth_coverage_colors,
        hex_resolution_m: request.resolution_m,
        range_m: request.range_m,
        angular_resolution_deg: request.angular_resolution_deg,
        visible_bounds: None,
        best_unit_palette: crate::coverage_run::BEST_UNIT_PALETTE.to_vec(),
        land_cover_config,
        propagation,
        ambient_noise: config.ambient_noise.clone(),
        terrain: engine.terrain().clone(),
        land_cover: engine.land_cover().clone(),
        cache: std::sync::Arc::new(std::sync::Mutex::new(
            crate::engine::coverage_cache::CoverageCache::new(engine.cache_root()),
        )),
        gpu: engine.gpu().cloned(),
        // Deliberately off even when a GPU is passed. `CoverageRun` only lets the GPU solve
        // interactive previews (`is_preview`); full runs like this one, which feed the
        // cache and archives, always use the CPU path. Setting this would merely force the
        // radial-sweep algorithm and change results for no speedup.
        use_gpu_acceleration: false,
        lidar_storage: Default::default(),
        cancel_flag: worker_cancel.clone(),
        version: context.version(),
        is_height_study: false,
        study_budget: None,
        on_missing_terrain: None,
        on_budget_exceeded: Some(Box::new(move |estimate, _nodes| {
            if let Ok(mut held) = reported.lock() {
                *held = Some(format!(
                    "this run needs about {:.1} GB of decoded terrain against a {:.1} GB cache \
                     budget.{} Pass accept_terrain_budget: true to proceed anyway.",
                    estimate.required_gb(),
                    estimate.budget_gb(),
                    estimate
                        .fitted_radius_m
                        .map(|radius| format!(" A range_m of about {radius:.0} would fit."))
                        .unwrap_or_default()
                ));
            }
        })),
    };

    context.set_phase("preparing terrain");
    let worker = std::thread::Builder::new()
        .name("ridgecast-coverage".to_string())
        .spawn(move || run.run(sender, crate::jobs::Wake::noop()))
        .map_err(|error| format!("could not start the coverage thread: {error}"))?;

    let mut cells: Vec<HexCell> = Vec::new();
    let mut finished = false;
    let mut run_outcome = None;
    let mut grid_resolution_m = request.resolution_m;
    let mut exceeded = false;
    loop {
        if context.is_cancelled() {
            worker_cancel.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            break;
        }
        // The timeout exists only so cancellation is noticed while the run is silent.
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(update) => {
                if let Some(resolution) = update.grid_resolution_m {
                    grid_resolution_m = resolution;
                }
                if request
                    .cell_budget
                    .is_some_and(|limit| cells.len().saturating_add(update.hexes.len()) > limit)
                {
                    exceeded = true;
                    worker_cancel.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    break;
                }
                cells.extend(update.hexes);
                if update.total_units > 0 {
                    context.set_progress(
                        update.processed_units as u64,
                        Some(update.total_units as u64),
                    );
                }
                if let Some(phase) = update.phases.last() {
                    context.set_phase(format!("{:?}", phase.phase));
                }
                if update.is_finished {
                    run_outcome = update.outcome;
                    finished = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Drop first: the channel is bounded, so a worker blocked on `send` after a cancel only
    // unblocks (and lets `join` return) once the receiving end is gone.
    drop(receiver);
    let _ = worker.join();

    if exceeded {
        return Err("The actual coverage exceeded the requested cell_budget. Increase the budget or use a coarser hex radius.".into());
    }
    if let Ok(held) = budget_exceeded.lock()
        && let Some(message) = held.as_ref()
    {
        return Err(message.clone());
    }
    if context.is_cancelled() {
        return Err("cancelled".to_string());
    }
    if !finished || run_outcome.is_none() {
        return Err("The coverage run did not finish. Partial coverage cannot be retained.".into());
    }
    provenance.outcome = run_outcome;

    let mut outcome = summarize(
        engine.population(),
        request,
        workload,
        &cells,
        grid_resolution_m,
        [snr_good, snr_fair, snr_marginal],
        request.minimum_margin_db(config),
    );
    if let Some(usage) = run_outcome
        && (usage.modeled_obstruction_paths > 0
            || usage.modeled_obstruction_missing_paths > 0
            || usage.glo_surface_suppressed_paths > 0)
    {
        outcome.assumptions.push(format!("Modeled global obstruction used on {} profile evaluations; unavailable on {}; extra clutter suppressed above GLO terrain on {}.", usage.modeled_obstruction_paths, usage.modeled_obstruction_missing_paths, usage.glo_surface_suppressed_paths));
    }
    if engine.terrain().configuration_revision() != terrain_revision {
        return Err("Terrain settings changed during coverage calculation; the obsolete result was not retained.".into());
    }
    if let Some(fingerprint) = engine_model_before
        && fingerprint != super::coverage_archive::model_fingerprint(engine)?
    {
        return Err(
            "The MCP engine configuration changed during project coverage replay. Retry the run."
                .into(),
        );
    }
    outcome.frozen_provenance = Some(provenance.finish_run(engine, session, outcome.bounds)?);
    Ok((outcome, cells))
}

/// Freeze the exact inputs used for these cells before exporting or retaining them.
pub fn run_artifact(
    engine: &Engine,
    snapshot: &Session,
    request: &CoverageRequest,
    context: &JobContext,
) -> Result<(CoverageOutcome, super::CoverageArtifact), String> {
    let (mut outcome, cells) = run_coverage(engine, snapshot, request, context)?;
    let bounds = outcome.bounds;
    let provenance = outcome
        .frozen_provenance
        .take()
        .ok_or("Coverage run did not retain its frozen input provenance")?;
    let artifact = super::CoverageArtifact {
        id: super::CoverageId::placeholder(),
        session_id: snapshot.id.clone(),
        cells,
        resolution_m: outcome.resolution_m,
        range_m: request.range_m,
        snr_good: snapshot.mesh.config.snr_color_good,
        snr_fair: snapshot.mesh.config.snr_color_fair,
        snr_marginal: snapshot.mesh.config.snr_color_marginal,
        merge_mode: request.merge_mode,
        node_ids: provenance
            .transmitters
            .iter()
            .filter_map(|transmitter| match transmitter {
                CoverageTransmitter::Node(id) => Some(*id),
                CoverageTransmitter::Place(_) => None,
            })
            .collect(),
        created_unix: crate::timestamp::now_unix_seconds(),
        bounds,
        provenance: Some(provenance),
    };

    Ok((outcome, artifact))
}

/// Turns each requested transmitter into a profile the run can use. An empty request means every
/// enabled node in the session.
///
/// A node brings its own radio. A place has none, so it takes the one a newly
/// added node would get, and then whatever the caller overrode.
///
/// Deliberately not the run's receiver, which was the obvious template and the
/// wrong one: the receiver is a handheld test set, so a candidate site given
/// its radio predicted roughly a third of the population that the same site
/// predicted once added as a node. The point of comparing candidates is that
/// the numbers are comparable, both with each other and with the nodes already
/// in the network, so a place defaults to what a node defaults to.
fn resolve_transmitters(
    session: &Session,
    requested: &[CoverageTransmitter],
) -> Result<Vec<ResolvedNodeProfile>, String> {
    let template = crate::graph::models::NodeProfile::default().resolve(None);
    if requested.is_empty() {
        return Ok(session
            .mesh
            .nodes()
            .filter(|node| node.enabled && node.node_type != crate::graph::models::NodeType::Marker)
            .filter_map(|node| session.mesh.resolve_node(node.id))
            .collect());
    }

    // Synthetic IDs start above every real one. Best-unit coverage attributes
    // each cell to the transmitter that serves it by ID, so a place reusing a
    // live node's ID would credit its coverage to that node.
    let mut next_synthetic = session
        .mesh
        .nodes()
        .map(|node| node.id)
        .max()
        .unwrap_or(0)
        .saturating_add(1);

    let mut nodes = Vec::with_capacity(requested.len());
    for transmitter in requested {
        match transmitter {
            CoverageTransmitter::Node(id) => nodes.push(
                session
                    .mesh
                    .resolve_node(*id)
                    .ok_or_else(|| format!("no node has ID {id}"))?,
            ),
            CoverageTransmitter::Place(place) => {
                if !(place.lat.is_finite() && place.lon.is_finite()) {
                    return Err(format!(
                        "the transmitter {:?} has a non-finite coordinate",
                        place.name
                    ));
                }
                if !(-90.0..=90.0).contains(&place.lat) || !(-180.0..=180.0).contains(&place.lon) {
                    return Err(format!(
                        "the transmitter {:?} sits at {}, {}, which is off the globe",
                        place.name, place.lat, place.lon
                    ));
                }
                let mut profile = template.clone();
                profile.id = next_synthetic;
                next_synthetic = next_synthetic.saturating_add(1);
                profile.name = place.name.clone();
                profile.lat = place.lat;
                profile.lon = place.lon;
                if let Some(height) = place.antenna_height_m {
                    profile.antenna_height_agl = height;
                    profile.antenna_height_reference = HeightReference::Ground;
                }
                if let Some(power) = place.tx_power_dbm {
                    profile.tx_power_dbm = power;
                }
                if let Some(gain) = place.antenna_gain_dbi {
                    profile.antenna_gain_dbi = gain;
                }
                nodes.push(profile);
            }
        }
    }
    Ok(nodes)
}

/// Turns raw cells into a summary a caller can act on.
fn summarize(
    population: &PopulationManager,
    request: &CoverageRequest,
    workload: CoverageWorkload,
    cells: &[HexCell],
    grid_resolution_m: f64,
    [snr_good, snr_fair, snr_marginal]: [f64; 3],
    minimum_margin_db: f64,
) -> CoverageOutcome {
    let mut by_band = std::collections::HashMap::<_, BandTally>::new();
    let mut unavailable_cells = 0u64;
    let mut min_lat = f64::INFINITY;
    let mut max_lat = f64::NEG_INFINITY;
    let mut min_lon = f64::INFINITY;
    let mut max_lon = f64::NEG_INFINITY;
    let mut reported = Vec::new();

    for cell in cells {
        if cell.unavailable_offline {
            unavailable_cells += 1;
            continue;
        }
        let (lat, lon) = cell.center();
        min_lat = min_lat.min(lat);
        max_lat = max_lat.max(lat);
        min_lon = min_lon.min(lon);
        max_lon = max_lon.max(lon);
        if request.merge_mode == CoverageMergeMode::UniqueCoverage && cell.color_rgba.3 == 0 {
            continue;
        }

        let band = signal_band(cell.snr_db, snr_good, snr_fair, snr_marginal);
        let entry = by_band.entry(band.label()).or_default();
        entry.area_km2 += cell_area_km2(cell);
        entry.centers.push((lat, lon));

        if request.include_cells {
            reported.push(CoverageCell {
                lat,
                lon,
                fade_margin_db: cell.snr_db,
                band: band.label(),
            });
        }
    }

    // Use one raster snapshot across all bands and retain the number of usable samples.
    let tiles = population.loaded_tiles();
    let bands: Vec<BandCoverage> = SignalBand::ALL
        .iter()
        .map(|band| {
            let tally = by_band.remove(band.label()).unwrap_or_default();
            let samples = PopulationManager::coverage_hex_populations(
                &tiles,
                &tally.centers,
                grid_resolution_m,
            );
            let (population_sampled_cells, total) = samples
                .into_iter()
                .flatten()
                .fold((0, 0.0), |(count, total), value| (count + 1, total + value));
            BandCoverage {
                band: band.label(),
                cells: tally.centers.len() as u64,
                area_km2: tally.area_km2,
                population: (population_sampled_cells > 0).then_some(total),
                population_sampled_cells,
            }
        })
        .collect();

    // "Covered" excludes Poor: a cell below the marginal floor is not served.
    let evaluated_cells = cells.len().saturating_sub(unavailable_cells as usize);

    let covered: Vec<&BandCoverage> = bands
        .iter()
        .filter(|band| band.band != SignalBand::Poor.label())
        .collect();
    let covered_cells: u64 = covered.iter().map(|band| band.cells).sum();
    let covered_area_km2: f64 = covered.iter().map(|band| band.area_km2).sum();
    let covered_population_sampled_cells: u64 = covered
        .iter()
        .map(|band| band.population_sampled_cells)
        .sum();
    let covered_population = (covered_population_sampled_cells > 0)
        .then(|| covered.iter().filter_map(|band| band.population).sum());
    let node_count = workload.node_count;

    let summary = if covered_cells == 0 {
        format!(
            "No cell reached usable coverage from {node_count} node(s) at {grid_resolution_m:.0} m resolution."
        )
    } else {
        let people = match covered_population {
            Some(population) if covered_population_sampled_cells == covered_cells => {
                format!(", reaching about {population:.0} people")
            }
            Some(population) => format!(
                ", reaching about {population:.0} people in the {covered_population_sampled_cells} of {covered_cells} covered cells with population data"
            ),
            None => String::new(),
        };
        format!(
            "{node_count} node(s) cover {covered_area_km2:.1} km^2{people}{}.",
            if unavailable_cells > 0 {
                format!(
                    ". {unavailable_cells} cell(s) could not be answered because terrain was \
                     missing. These cells are unevaluated, rather than necessarily \
                     uncovered ground"
                )
            } else {
                String::new()
            }
        )
    };

    let range = if workload.minimum_range_m == workload.maximum_range_m {
        format!("{:.1} km", workload.maximum_range_m / 1000.0)
    } else {
        format!(
            "{:.1}–{:.1} km",
            workload.minimum_range_m / 1000.0,
            workload.maximum_range_m / 1000.0
        )
    };
    let test_role = match request.mode {
        CoverageMode::TxCoverage => "Downlink test receiver",
        CoverageMode::RxCoverage => "Uplink test transmitter",
        CoverageMode::TwoWayCoverage => "Two-way test radio",
    };

    CoverageOutcome {
        frozen_provenance: None,
        nodes_computed: node_count,
        algorithm: request.algorithm,
        direction: request.mode,
        merge_mode: request.merge_mode,
        test_radio: request.receiver.clone(),
        minimum_margin_db,
        resolution_m: grid_resolution_m,
        range_m: request.range_m,
        minimum_effective_range_m: workload.minimum_range_m,
        maximum_effective_range_m: workload.maximum_range_m,
        covered_cells,
        covered_area_km2,
        covered_population,
        covered_population_sampled_cells,
        bands,
        // Gated on having evaluated anything, not on having covered anything: a
        // run that evaluated an area and found it all unserved has still been
        // there, and reporting no extent would make it look unvisited.
        bounds: (evaluated_cells > 0).then_some(Bounds {
            min_lat,
            min_lon,
            max_lat,
            max_lon,
        }),
        unavailable_cells,
        cells: request.include_cells.then_some(reported),
        assumptions: vec![
            format!("{grid_resolution_m:.0} m cells and effective radio ranges of {range}"),
            format!(
                "coverage counted as good above {snr_good:.0} dB, fair above {snr_fair:.0} dB and \
                 marginal above {snr_marginal:.0} dB of fade margin; anything at or below \
                 {snr_marginal:.0} dB is not counted as covered"
            ),
            format!(
                "{test_role} uses {:.0} dBi antenna gain at {:.1} m {}",
                request.receiver.antenna_gain_dbi,
                request.receiver.antenna_height_agl,
                request.receiver.antenna_height_reference.suffix()
            ),
            "areas sum the ground area of whole hexagons in each band".to_string(),
        ],
        summary,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receiver() -> ResolvedNodeProfile {
        crate::coverage_workspace::default_test_node().resolve(None)
    }

    fn session_with_two_nodes() -> Session {
        use crate::graph::models::NodeProfile;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        for (id, name) in [(1u32, "Alpha"), (7u32, "Bravo")] {
            mesh.add_node(NodeProfile {
                id,
                name: name.to_string(),
                lat: 47.4,
                lon: -122.0,
                ..NodeProfile::default()
            });
        }
        Session {
            id: crate::headless::SessionId::from_client_string("s-1"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh,
            solve_generation: 0,
        }
    }

    fn coverage_cell(lat: f64, lon: f64, margin_db: f64) -> HexCell {
        let (q, r) = crate::engine::site_finder::latlon_to_hex_global(lat, lon, 1_000.0);
        HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(q, r, 1_000.0).to_vec(),
            color_rgba: (0, 255, 0, 255),
            snr_db: margin_db,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn coverage_area_uses_the_actual_hex_width_at_each_latitude() {
        let cache = tempfile::tempdir().unwrap();
        let population = PopulationManager::new(Some(cache.path().into()));
        let request = CoverageRequest::new(receiver());
        let workload = request.plan(&session_with_two_nodes()).unwrap();
        let cells = [
            coverage_cell(0.0, 0.5, 25.0),
            coverage_cell(70.0, 1.0, 15.0),
        ];
        let outcome = summarize(
            &population,
            &request,
            workload,
            &cells,
            1_000.0,
            [20.0, 10.0, 0.0],
            0.0,
        );

        // A 1 km-radius hex has a nominal area of about 2.60 km². The global
        // grid is wider at the equator and narrower at 70° N than at 45°.
        assert!((3.67..3.68).contains(&outcome.bands[0].area_km2));
        assert!((1.25..1.26).contains(&outcome.bands[1].area_km2));
        assert_eq!(outcome.covered_cells, 2);
        assert_eq!(outcome.covered_population, None);
        assert_eq!(outcome.covered_population_sampled_cells, 0);
        assert!(outcome.bands.iter().all(|band| band.population.is_none()));
    }

    #[test]
    fn coverage_population_distinguishes_zero_from_nodata_in_a_partial_band() {
        use tiff::{encoder::TiffEncoder, encoder::colortype::Gray32Float, tags::Tag};

        let cache = tempfile::tempdir().unwrap();
        let raster = cache.path().join("tst_ppp_2020_UNadj_constrained.tif");
        let mut encoder = TiffEncoder::new(std::fs::File::create(raster).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(2, 1).unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[1.0, 1.0, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0][..])
            .unwrap();
        image.write_data(&[0.0, -9999.0]).unwrap();
        drop(encoder);
        let population = PopulationManager::new(Some(cache.path().into()));
        assert!(population.load_cached_country("TST"));
        let request = CoverageRequest::new(receiver());
        let workload = request.plan(&session_with_two_nodes()).unwrap();
        let cells = [coverage_cell(0.5, 0.5, 25.0), coverage_cell(0.5, 1.5, 25.0)];
        let outcome = summarize(
            &population,
            &request,
            workload,
            &cells,
            1_000.0,
            [20.0, 10.0, 0.0],
            0.0,
        );

        assert_eq!(outcome.covered_population, Some(0.0));
        assert_eq!(outcome.covered_population_sampled_cells, 1);
        assert_eq!(outcome.bands[0].population, Some(0.0));
        assert_eq!(outcome.bands[0].population_sampled_cells, 1);
        assert!(outcome.summary.contains("1 of 2 covered cells"));
    }

    #[test]
    fn a_place_can_transmit_without_being_added_to_the_network() {
        let session = session_with_two_nodes();
        let resolved = resolve_transmitters(
            &session,
            &[CoverageTransmitter::place(
                "Ballard Test Site",
                47.669,
                -122.384,
            )],
        )
        .unwrap();
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].name, "Ballard Test Site");
        assert!((resolved[0].lat - 47.669).abs() < 1e-9);
        // The network itself is untouched: that is the whole point of the
        // feature, since the alternative was adding a node to someone's file.
        assert_eq!(session.mesh.nodes().count(), 2);
    }

    #[test]
    fn a_places_synthetic_id_never_collides_with_a_real_node() {
        // Best-unit coverage attributes a cell to whichever transmitter serves
        // it, by ID. A place reusing node 7's ID would credit Bravo with the
        // candidate's coverage, which is the kind of wrong that reads as right.
        let session = session_with_two_nodes();
        let resolved = resolve_transmitters(
            &session,
            &[
                CoverageTransmitter::Node(7),
                CoverageTransmitter::place("First", 47.30, -122.10),
                CoverageTransmitter::place("Second", 47.31, -122.11),
            ],
        )
        .unwrap();
        let ids: Vec<u32> = resolved.iter().map(|node| node.id).collect();
        assert_eq!(ids[0], 7);
        assert!(ids[1] > 7 && ids[2] > 7, "synthetic ids were {ids:?}");
        assert_ne!(ids[1], ids[2], "two places shared an id");
    }

    #[test]
    fn a_place_defaults_to_a_nodes_radio_and_keeps_its_own_overrides() {
        let session = session_with_two_nodes();
        let node_default = crate::graph::models::NodeProfile::default().resolve(None);
        let resolved = resolve_transmitters(
            &session,
            &[CoverageTransmitter::Place(PlaceTransmitter {
                name: "Mast".to_string(),
                lat: 47.30,
                lon: -122.10,
                antenna_height_m: Some(30.0),
                tx_power_dbm: None,
                antenna_gain_dbi: Some(9.0),
            })],
        )
        .unwrap();
        assert_eq!(resolved[0].antenna_height_agl, 30.0);
        assert_eq!(resolved[0].antenna_gain_dbi, 9.0);
        // Not overridden, so it must match what a newly added node would get.
        // Defaulting to the receiver instead made candidate sites look about a
        // third as good as the same site added as a node.
        assert_eq!(resolved[0].tx_power_dbm, node_default.tx_power_dbm);
        assert_ne!(
            node_default.antenna_gain_dbi,
            receiver().antenna_gain_dbi,
            "if these ever match, this test stops proving anything"
        );
    }

    #[test]
    fn a_place_off_the_globe_is_refused_by_name() {
        let session = session_with_two_nodes();
        let error = resolve_transmitters(
            &session,
            &[CoverageTransmitter::place("Nowhere", 91.0, -122.0)],
        )
        .unwrap_err();
        assert!(error.contains("Nowhere"), "{error}");
        assert!(error.contains("off the globe"), "{error}");
    }

    #[test]
    fn a_reasonable_request_validates() {
        let session = session_with_two_nodes();
        CoverageRequest::new(receiver()).plan(&session).unwrap();
    }

    #[test]
    fn project_replay_uses_the_saved_selection_and_raw_calculation_inputs() {
        let mut session = session_with_two_nodes();
        let mut saved = crate::coverage_workspace::CoverageWorkspace {
            selected_nodes: vec![7, 7, 999],
            algorithm: crate::jobs::CoverageAlgorithm::VertexGrid,
            mode: CoverageMode::TwoWayCoverage,
            threshold_db: 7.0,
            angular_resolution_deg: 3.5,
            ..Default::default()
        };
        saved.test_node.antenna_height_agl = Some(4.5);
        saved.land_cover.enabled = false;
        session.mesh.config.coverage_workspace = Some(saved);
        session.mesh.config.coverage_range_m = 3000.0;
        session.mesh.config.coverage_hex_resolution_m = 75.0;
        let replay = CoverageRequest::from_project(&session).unwrap();
        let nodes = resolve_transmitters(&session, &replay.transmitters).unwrap();
        assert_eq!(nodes.iter().map(|node| node.id).collect::<Vec<_>>(), [7]);
        assert_eq!(replay.algorithm, crate::jobs::CoverageAlgorithm::VertexGrid);
        assert_eq!(replay.mode, CoverageMode::TwoWayCoverage);
        assert_eq!(replay.receiver.antenna_height_agl, 4.5);
        assert_eq!(replay.range_m, 3000.0);
        assert_eq!(replay.resolution_m, 75.0);
        assert_eq!(replay.angular_resolution_deg, 3.5);
        let inputs = replay.project.unwrap();
        assert_eq!(inputs.minimum_margin_db, 7.0);
        assert!(!inputs.land_cover.enabled);

        let workspace = session.mesh.config.coverage_workspace.as_mut().unwrap();
        workspace.selected_nodes = vec![7];
        workspace.merge_mode = CoverageMergeMode::UniqueCoverage;
        let unique = CoverageRequest::from_project(&session).unwrap();
        let mut computed_ids: Vec<_> = resolve_transmitters(&session, &unique.transmitters)
            .unwrap()
            .iter()
            .map(|node| node.id)
            .collect();
        computed_ids.sort_unstable();
        assert_eq!(computed_ids, [1, 7]);
        assert_eq!(unique.project.unwrap().unique_target, Some(7));

        session
            .mesh
            .config
            .coverage_workspace
            .as_mut()
            .unwrap()
            .selected_nodes
            .clear();
        assert!(CoverageRequest::from_project(&session).is_err());
    }

    #[test]
    fn unique_replay_counts_the_range_override_of_a_comparison_radio() {
        let mut session = session_with_two_nodes();
        let mut comparison = session.mesh.get_node(1).unwrap().clone();
        comparison.coverage_range_m = Some(100_000.0);
        session.mesh.update_node(1, comparison);
        session.mesh.config.coverage_range_m = 1_000.0;
        session.mesh.config.coverage_hex_resolution_m = 100.0;
        session.mesh.config.coverage_workspace =
            Some(crate::coverage_workspace::CoverageWorkspace {
                selected_nodes: vec![7],
                merge_mode: CoverageMergeMode::UniqueCoverage,
                ..Default::default()
            });
        let replay = CoverageRequest::from_project(&session).unwrap();
        let error = replay.plan(&session).unwrap_err();
        assert!(error.contains("cells"), "{error}");
    }

    #[test]
    fn replay_uses_desktop_selection_recency_for_solver_order() {
        let mut session = session_with_two_nodes();
        session.mesh.config.coverage_workspace =
            Some(crate::coverage_workspace::CoverageWorkspace {
                selected_nodes: vec![1, 7],
                selection_order: vec![1, 7],
                ..Default::default()
            });
        let replay = CoverageRequest::from_project(&session).unwrap();
        let resolved = resolve_transmitters(&session, &replay.transmitters).unwrap();
        assert_eq!(
            resolved.iter().map(|node| node.id).collect::<Vec<_>>(),
            [7, 1]
        );
    }

    #[test]
    fn a_small_radio_override_can_fit_when_the_project_default_would_not() {
        let mut session = session_with_two_nodes();
        let mut radio = session.mesh.get_node(7).unwrap().clone();
        radio.coverage_range_m = Some(1_000.0);
        session.mesh.update_node(7, radio);
        session.mesh.config.coverage_range_m = 120_000.0;
        session.mesh.config.coverage_hex_resolution_m = 100.0;
        session.mesh.config.coverage_workspace =
            Some(crate::coverage_workspace::CoverageWorkspace {
                selected_nodes: vec![7],
                ..Default::default()
            });
        let replay = CoverageRequest::from_project(&session).unwrap();
        let workload = replay.plan(&session).unwrap();
        assert_eq!(workload.node_count, 1);
        assert_eq!(workload.estimated_cells.round(), 121.0);
        assert_eq!(workload.minimum_range_m, 1_000.0);
        assert_eq!(workload.maximum_range_m, 1_000.0);
    }

    #[test]
    fn a_run_with_no_nodes_says_so_rather_than_returning_an_empty_map() {
        let mut session = session_with_two_nodes();
        session.mesh = crate::graph::routing::MeshNetwork::new();
        let error = CoverageRequest::new(receiver()).plan(&session).unwrap_err();
        assert!(error.contains("no enabled nodes"), "{error}");
    }

    #[test]
    fn a_fine_grid_over_a_long_range_is_refused_with_the_arithmetic() {
        let session = session_with_two_nodes();
        let mut request = CoverageRequest::new(receiver());
        request.resolution_m = 25.0;
        request.range_m = 50_000.0;
        let error = request.plan(&session).unwrap_err();
        assert!(error.contains("cells") || error.contains("km^2"), "{error}");
        assert!(
            error.contains("resolution_m") || error.contains("range_m"),
            "{error}"
        );
    }

    #[test]
    fn headless_plan_admits_large_ranges_at_exact_detail() {
        let session = session_with_two_nodes();
        let mut request = CoverageRequest::new(receiver());
        request.transmitters = vec![CoverageTransmitter::place("Large footprint", 47.3, -122.1)];
        request.range_m = 120_000.0;
        request.resolution_m = 100.0;
        assert!(request.plan(&session).is_err());
        request.cell_budget = Some(crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS);
        let workload = request.plan(&session).unwrap();
        assert!(workload.estimated_cells > 1_000_000.0);
        request.resolution_m = 50.0;
        assert!(request.plan(&session).unwrap_err().contains("cells"));
    }

    #[test]
    fn too_many_nodes_at_once_is_refused_on_area() {
        let session = session_with_two_nodes();
        let mut request = CoverageRequest::new(receiver());
        request.range_m = 40_000.0;
        request.transmitters = (1..=40)
            .map(|index| CoverageTransmitter::place(format!("Test {index}"), 47.3, -122.1))
            .collect();
        let error = request.plan(&session).unwrap_err();
        assert!(error.contains("km^2"), "{error}");
    }

    #[test]
    fn out_of_range_settings_are_refused() {
        let session = session_with_two_nodes();
        let mut fine = CoverageRequest::new(receiver());
        fine.resolution_m = 0.5;
        assert!(fine.plan(&session).is_err());

        let mut far = CoverageRequest::new(receiver());
        far.range_m = 900_000.0;
        assert!(far.plan(&session).is_err());

        let mut sweep = CoverageRequest::new(receiver());
        sweep.angular_resolution_deg = 90.0;
        assert!(sweep.plan(&session).is_err());
    }

    #[test]
    fn doubling_the_resolution_quarters_the_cell_estimate() {
        let session = session_with_two_nodes();
        let coarse = CoverageRequest::new(receiver());
        let mut fine = coarse.clone();
        fine.resolution_m = coarse.resolution_m / 2.0;
        let ratio = fine.plan(&session).unwrap().estimated_cells
            / coarse.plan(&session).unwrap().estimated_cells;
        assert!((3.9..4.1).contains(&ratio), "ratio was {ratio}");
    }

    #[test]
    fn the_cell_estimate_scales_with_the_node_count() {
        let session = session_with_two_nodes();
        let mut request = CoverageRequest::new(receiver());
        let two = request.plan(&session).unwrap().estimated_cells;
        request.transmitters = vec![CoverageTransmitter::Node(7)];
        let one = request.plan(&session).unwrap().estimated_cells;
        assert!((two / one - 2.0).abs() < 1e-9, "{one} vs {two}");
    }

    #[test]
    fn zero_resolution_is_refused_before_estimating_cells() {
        let session = session_with_two_nodes();
        let mut request = CoverageRequest::new(receiver());
        request.resolution_m = 0.0;
        let error = request.plan(&session).unwrap_err();
        assert!(error.contains("resolution_m"), "{error}");
    }
}
