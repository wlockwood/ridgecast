//! Compare one transmitter's modeled coverage at different antenna heights.
//! The existing coverage worker supplies each frame through an isolated channel;
//! the project's selected nodes and live coverage are never changed.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender};

use eframe::egui;

use crate::app::coverage_stats::cell_area_km2;
use crate::app::ui::window_layout;
use crate::app::{CoverageUpdate, HexCell, RidgeCastApp};
use crate::engine::population::PopulationTile;
use crate::graph::models::NodeId;
use crate::map::tiles::BaseMap;

mod links;
mod overlay;
mod results;
mod trackers;

pub(crate) use links::ImpactLinks;
use trackers::{CoverageSample, Trackers};

pub(crate) const HEIGHT_GAIN_COLOR: crate::coverage_run::Rgba = (0, 205, 100, 255);
const HEIGHT_LOSS_COLOR: crate::coverage_run::Rgba = (230, 70, 70, 255);
/// Good, fair, marginal and poor, as the GIF legend and GIF links draw them.
const GIF_BAND_COLORS: [[u8; 4]; 4] = [
    [0, 200, 0, 255],
    [200, 200, 0, 255],
    [255, 100, 0, 255],
    [200, 0, 0, 255],
];

/// What the study produces: a gained/lost-cell map for two heights, or an animated GIF.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HeightStudyMode {
    #[default]
    GainMap,
    Gif,
}

/// Antenna height in meters and the cells computed at it. All frames share one hex grid.
type CoverageFrame = (f64, Vec<HexCell>);

/// UI and job state for the height study. Heights run one at a time through the normal coverage
/// worker, each followed by a link solve when links are wanted; `rx`, `link_job`, `result_rx`,
/// `path_rx` and `budget_rx` are the in-flight workers.
pub(crate) struct HeightStudyState {
    pub open: bool,
    pub node_id: Option<NodeId>,
    pub lower_m: f64,
    pub upper_m: f64,
    pub step_m: f64,
    pub mode: HeightStudyMode,
    pub show_impact: bool,
    pub impact_ready: bool,
    /// Gained/lost cells from the last comparison, drawn over the map when `show_impact` is set.
    pub impact_cells: Arc<Vec<HexCell>>,
    pub status: String,
    samples: Vec<CoverageSample>,
    result_assumptions: Option<StudyAssumptions>,
    gif_include_basemap: bool,
    gif_include_legend: bool,
    /// Heights still to run (non-empty means a study is active); `next_height` indexes into it.
    heights: Vec<f64>,
    next_height: usize,
    frames: Vec<CoverageFrame>,
    current_cells: Vec<HexCell>,
    rx: Option<Receiver<CoverageUpdate>>,
    /// Shared with workers: 1 while the study is live, 0 once canceled. A fresh `Arc` is made per
    /// run so a stale worker from an earlier run keeps seeing 0.
    cancel: Arc<AtomicU64>,
    result_rx: Option<Receiver<Result<PostResult, String>>>,
    budget_rx: Option<Receiver<crate::engine::terrain::CoverageCacheEstimate>>,
    budget_warning: Option<crate::engine::terrain::CoverageCacheEstimate>,
    budget_confirmed: bool,
    path_rx: Option<Receiver<Option<std::path::PathBuf>>>,
    pending_gif: Option<(
        Vec<f64>,
        crate::app::coverage_export::ViewportGeometry,
        GifOptions,
    )>,
    gif_path: Option<std::path::PathBuf>,
    geometry: Option<crate::app::coverage_export::ViewportGeometry>,
    gif_options: Option<GifOptions>,
    threshold_db: f64,
    // Node and receiver are snapshotted at start so edits during the study can't mix inputs.
    base_node: Option<crate::graph::models::ResolvedNodeProfile>,
    radio: Option<StudyRadio>,
    snr_palette: [f64; 3],
    /// Coverage settings at start; a change mid-study cancels it for a consistent comparison.
    settings: Option<crate::app::actions::HeightStudySettings>,
    sources: Option<StudySourceIdentity>,
    /// The dialog's checkboxes, and the copy the latest study started with.
    trackers: Trackers,
    run_trackers: Trackers,
    /// The other radios links are solved against, snapshotted like `base_node`.
    link_peers: Vec<crate::graph::models::ResolvedNodeProfile>,
    link_job: Option<links::LinkJob>,
    /// Solved links, one entry per finished frame.
    link_frames: Vec<links::HeightLinks>,
    population_tiles: Vec<Arc<PopulationTile>>,
    /// The coverage run's cell size, which population estimates need.
    grid_resolution_m: Option<f64>,
    /// Caveats about the latest result.
    result_notes: Vec<String>,
    /// The transmitter's links from the last comparison.
    impact_links: Option<ImpactLinks>,
    population_load: trackers::PopulationLoad,
}

#[derive(Clone)]
struct StudyRadio {
    receiver: crate::graph::models::ResolvedNodeProfile,
    ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
}

impl StudyRadio {
    fn capture(
        receiver: crate::graph::models::ResolvedNodeProfile,
        ambient_noise: &crate::engine::ambient_noise::AmbientNoiseConfig,
    ) -> Self {
        Self {
            receiver,
            ambient_noise: ambient_noise.clone(),
        }
    }
}

/// Source configuration is tracked separately from the arrival of cached tiles during prep.
#[derive(Clone, Copy, PartialEq, Eq)]
struct StudySourceIdentity {
    terrain: (usize, u64),
    land_cover: (usize, u64),
}

/// Output of the post-processing worker.
enum PostResult {
    Delta {
        delta: CoverageDelta,
        samples: Vec<CoverageSample>,
        lower_m: f64,
        upper_m: f64,
        impact_links: Option<ImpactLinks>,
        notes: Vec<String>,
    },
    Gif {
        path: std::path::PathBuf,
        samples: Vec<CoverageSample>,
        basemap_note: Option<String>,
        notes: Vec<String>,
    },
}

/// Receiver and threshold a result was computed with, shown beside it so later changes to the
/// Test Node don't misdescribe it.
#[derive(Clone)]
struct StudyAssumptions {
    receiver_name: String,
    receiver_height_m: f64,
    receiver_sensitivity_dbm: f64,
    threshold_db: f64,
}

#[derive(Clone, Copy, Default)]
struct GifOptions {
    units: crate::app::units::UnitSystem,
    include_basemap: bool,
    include_legend: bool,
    base_map: BaseMap,
    offline: bool,
    snr_good: f64,
    snr_fair: f64,
    snr_marginal: f64,
}

impl Default for HeightStudyState {
    fn default() -> Self {
        Self {
            open: false,
            node_id: None,
            lower_m: 5.0,
            upper_m: 30.0,
            step_m: 5.0,
            mode: HeightStudyMode::GainMap,
            show_impact: false,
            impact_ready: false,
            impact_cells: Arc::new(Vec::new()),
            status: String::new(),
            samples: Vec::new(),
            result_assumptions: None,
            gif_include_basemap: false,
            gif_include_legend: true,
            heights: Vec::new(),
            next_height: 0,
            frames: Vec::new(),
            current_cells: Vec::new(),
            rx: None,
            cancel: Arc::new(AtomicU64::new(0)),
            result_rx: None,
            budget_rx: None,
            budget_warning: None,
            budget_confirmed: false,
            path_rx: None,
            pending_gif: None,
            gif_path: None,
            geometry: None,
            gif_options: None,
            threshold_db: 0.0,
            base_node: None,
            radio: None,
            snr_palette: [0.0; 3],
            settings: None,
            sources: None,
            trackers: Trackers::default(),
            run_trackers: Trackers::default(),
            link_peers: Vec::new(),
            link_job: None,
            link_frames: Vec::new(),
            population_tiles: Vec::new(),
            grid_resolution_m: None,
            result_notes: Vec::new(),
            impact_links: None,
            population_load: Default::default(),
        }
    }
}

impl HeightStudyState {
    pub(crate) fn reset_for_document(&mut self) {
        let retired = std::mem::take(self);
        retired.cancel.store(0, Ordering::Relaxed);
        // The old receivers own all replies for that run and dialog. None can publish into the
        // new state, even if a worker races with cancellation and sends before retirement.
        if retired.running() || !retired.impact_cells.is_empty() {
            rayon::spawn(move || drop(retired));
        }
    }

    /// The links the impact map draws in place of the transmitter's network links.
    pub(crate) fn map_links(&self) -> Option<&ImpactLinks> {
        self.impact_links
            .as_ref()
            .filter(|_| self.show_impact && self.trackers.show_links)
    }

    /// True while any stage (coverage, links, post-processing, save dialog, queued heights) is
    /// active.
    fn running(&self) -> bool {
        self.rx.is_some()
            || self.link_job.is_some()
            || self.result_rx.is_some()
            || self.path_rx.is_some()
            || !self.heights.is_empty()
    }

    /// Signals all workers to stop and clears in-flight state. The large buffers are freed on a
    /// separate thread so cancel doesn't stall the UI.
    fn cancel(&mut self) {
        self.cancel.store(0, Ordering::Relaxed);
        let coverage_rx = self.rx.take();
        let result_rx = self.result_rx.take();
        self.budget_rx = None;
        self.budget_warning = None;
        self.budget_confirmed = false;
        self.path_rx = None;
        self.pending_gif = None;
        self.gif_path = None;
        self.gif_options = None;
        self.geometry = None;
        self.heights.clear();
        let frames = std::mem::take(&mut self.frames);
        let current_cells = std::mem::take(&mut self.current_cells);
        retire_large_data(frames, current_cells, coverage_rx, result_rx);
        self.link_job = None;
        self.link_frames.clear();
        self.link_peers.clear();
        self.population_tiles.clear();
        self.base_node = None;
        self.radio = None;
        self.settings = None;
        self.sources = None;
        self.next_height = 0;
        self.status = "Height study canceled.".to_string();
    }
}

/// Drops large coverage buffers and channels on a background thread; freeing millions of cells
/// on the UI thread would hitch the frame.
fn retire_large_data(
    frames: Vec<CoverageFrame>,
    cells: Vec<HexCell>,
    coverage_rx: Option<Receiver<CoverageUpdate>>,
    result_rx: Option<Receiver<Result<PostResult, String>>>,
) {
    if !frames.is_empty() || !cells.is_empty() || coverage_rx.is_some() || result_rx.is_some() {
        std::thread::spawn(move || {
            drop(coverage_rx);
            drop(result_rx);
            drop(frames);
            drop(cells);
        });
    }
}

/// The antenna heights (m) to evaluate, or a user-facing error.
///
/// `GainMap` always compares just `lower` and `upper`; `step` only matters for `Gif`, which
/// includes the upper endpoint even if the step does not divide the span and allows at most 20
/// frames.
fn height_plan(
    lower: f64,
    upper: f64,
    step: f64,
    mode: HeightStudyMode,
    units: crate::app::units::UnitSystem,
) -> Result<Vec<f64>, String> {
    if !lower.is_finite()
        || !upper.is_finite()
        || !step.is_finite()
        || lower < 0.1
        || upper > 1000.0
        || upper <= lower
        || (mode == HeightStudyMode::Gif && step <= 0.0)
    {
        return Err(format!(
            "Enter a lower height of at least {}, a higher height up to {}, and a positive step.",
            units.height(0.1),
            units.height(1000.0)
        ));
    }
    if mode == HeightStudyMode::GainMap {
        return Ok(vec![lower, upper]);
    }
    let interval_count = (upper - lower) / step;
    if !interval_count.is_finite() || interval_count > 19.0 + 1e-9 {
        return Err(
            "A GIF can contain at most 20 heights. Increase the step or narrow the range."
                .to_string(),
        );
    }
    let count = interval_count.ceil() as usize + 1;
    let mut heights = Vec::with_capacity(count);
    for index in 0..count {
        heights.push((lower + index as f64 * step).min(upper));
    }
    if heights.last().is_some_and(|last| *last < upper) {
        heights.push(upper);
    }
    heights.dedup();
    if heights.len() > 20 {
        return Err(
            "A GIF can contain at most 20 heights. Increase the step or narrow the range."
                .to_string(),
        );
    }
    Ok(heights)
}

/// Coverage cells share a grid for all heights in a study. The first vertex is
/// a stable grid key; using its exact bits avoids geographic rounding collisions.
fn cell_key(cell: &HexCell) -> Option<(u64, u64)> {
    cell.polygon
        .first()
        .map(|(lat, lon)| (lat.to_bits(), lon.to_bits()))
}

/// Cells that became covered (`gained`) or uncovered (`lost`) between two heights, pre-colored
/// for display, with counts and areas (km²).
struct CoverageDelta {
    cells: Vec<HexCell>,
    gained_count: usize,
    lost_count: usize,
    gained_area_km2: f64,
    lost_area_km2: f64,
}

/// Compares covered cells (SNR at or above `threshold_db`) between the lower and higher frame.
///
/// A cell whose terrain was unavailable in either frame is excluded from both sides, so missing
/// data never reads as gained or lost coverage.
fn coverage_delta(lower: &[HexCell], higher: &[HexCell], threshold_db: f64) -> CoverageDelta {
    let unknown: HashSet<_> = lower
        .iter()
        .chain(higher)
        .filter(|cell| cell.unavailable_offline)
        .filter_map(cell_key)
        .collect();
    let usable = |cell: &HexCell| {
        !cell.unavailable_offline
            && cell.snr_db >= threshold_db
            && cell_key(cell).is_some_and(|key| !unknown.contains(&key))
    };
    let baseline: HashSet<_> = lower
        .iter()
        .filter(|cell| usable(cell))
        .filter_map(cell_key)
        .collect();
    let raised: HashSet<_> = higher
        .iter()
        .filter(|cell| usable(cell))
        .filter_map(cell_key)
        .collect();
    let mut cells = Vec::new();
    let mut gained_keys = HashSet::new();
    let mut lost_keys = HashSet::new();
    let mut gained_area_km2 = 0.0;
    let mut lost_area_km2 = 0.0;
    for cell in higher.iter().filter(|cell| usable(cell)) {
        if let Some(key) = cell_key(cell)
            && !baseline.contains(&key)
            && gained_keys.insert(key)
        {
            gained_area_km2 += cell_area_km2(cell);
            let mut gained = cell.clone();
            gained.color_rgba = HEIGHT_GAIN_COLOR;
            cells.push(gained);
        }
    }
    for cell in lower.iter().filter(|cell| usable(cell)) {
        if let Some(key) = cell_key(cell)
            && !raised.contains(&key)
            && lost_keys.insert(key)
        {
            lost_area_km2 += cell_area_km2(cell);
            let mut lost = cell.clone();
            lost.color_rgba = HEIGHT_LOSS_COLOR;
            cells.push(lost);
        }
    }
    CoverageDelta {
        cells,
        gained_count: gained_keys.len(),
        lost_count: lost_keys.len(),
        gained_area_km2,
        lost_area_km2,
    }
}

/// Each frame's covered cells, once each, limited to cells with known terrain in every frame so
/// the frames are comparable.
fn covered_cells(frames: &[CoverageFrame], threshold_db: f64) -> Vec<Vec<&HexCell>> {
    let unknown: HashSet<_> = frames
        .iter()
        .flat_map(|(_, cells)| cells.iter())
        .filter(|cell| cell.unavailable_offline)
        .filter_map(cell_key)
        .collect();
    frames
        .iter()
        .map(|(_, cells)| {
            let mut seen = HashSet::new();
            cells
                .iter()
                .filter(|cell| {
                    !cell.unavailable_offline
                        && cell.snr_db >= threshold_db
                        && cell_key(cell).is_some_and(|key| !unknown.contains(&key))
                })
                .filter(|cell| cell_key(cell).is_some_and(|key| seen.insert(key)))
                .collect()
        })
        .collect()
}

/// Covered area at each frame's height. Population and links are filled in separately.
fn coverage_samples(frames: &[CoverageFrame], threshold_db: f64) -> Vec<CoverageSample> {
    frames
        .iter()
        .zip(covered_cells(frames, threshold_db))
        .map(|((height_m, _), cells)| CoverageSample {
            height_m: *height_m,
            area_km2: cells.into_iter().map(cell_area_km2).sum(),
            ..Default::default()
        })
        .collect()
}

/// Radios the study can use, as the transmitter or as the other end of a link.
fn eligible_radio(node: &crate::graph::models::NodeProfile) -> bool {
    node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker
}

/// The study window's frame. Unlike the app's content-hugging popups it resizes both ways,
/// because its charts grow to fill it.
fn study_window<'a>(ctx: &egui::Context, open: &'a mut bool) -> egui::Window<'a> {
    let screen = ctx.content_rect();
    egui::Window::new("Transmitter Height Impact")
        .open(open)
        .default_width(560.0)
        .default_height((screen.height() - 120.0).clamp(240.0, 860.0))
        .min_width(360.0)
        .min_height(220.0)
        .resizable(true)
        .constrain_to(screen)
}

impl RidgeCastApp {
    fn height_study_sources(&self) -> StudySourceIdentity {
        StudySourceIdentity {
            terrain: (
                Arc::as_ptr(&self.terrain_manager) as usize,
                self.terrain_manager.configuration_revision(),
            ),
            land_cover: (
                Arc::as_ptr(&self.land_cover_manager) as usize,
                self.land_cover_manager.worldcover_configuration_revision(),
            ),
        }
    }

    /// Coverage inputs that must stay fixed for the whole study (checked in `poll_height_study`).
    fn height_study_settings(&self) -> crate::app::actions::HeightStudySettings {
        crate::app::actions::HeightStudySettings {
            angular_resolution_deg: self.coverage_angular_resolution_deg,
            hex_resolution_m: self.coverage_hex_resolution_m,
            range_m: self.coverage_range_m,
            frequency_mhz: self.mesh.frequency_mhz,
            algorithm: self.coverage_algorithm,
            land_cover: self.land_cover_config.clone(),
            propagation: crate::engine::propagation::settings(),
            gpu_acceleration: self.use_gpu_acceleration,
        }
    }

    pub(crate) fn open_height_study_gif(&mut self) {
        self.open_height_study();
        if !self.height_study.running() {
            self.height_study.mode = HeightStudyMode::Gif;
        }
    }

    /// Opens the window, defaulting to the most recently selected eligible transmitter and a
    /// 25 m range above its current height.
    pub(crate) fn open_height_study(&mut self) {
        if self.height_study.node_id.is_none() {
            let eligible = |id| self.mesh.get_node(id).is_some_and(eligible_radio);
            self.height_study.node_id = self
                .selected_node_recency
                .iter()
                .rev()
                .copied()
                .find(|id| eligible(*id))
                .or_else(|| {
                    self.mesh
                        .nodes()
                        .find(|node| eligible(node.id))
                        .map(|node| node.id)
                });
            if let Some(node) = self
                .height_study
                .node_id
                .and_then(|id| self.mesh.resolve_node(id))
            {
                self.height_study.lower_m = node.antenna_height_agl.clamp(0.1, 975.0);
                self.height_study.upper_m = self.height_study.lower_m + 25.0;
            }
        }
        self.height_study.open = true;
    }

    /// Begins a study: cancels any previous run, snapshots node, receiver and settings, then
    /// starts the first height. `path`/`geometry`/`gif_options` are all `Some` for GIF mode.
    fn start_height_study(
        &mut self,
        ctx: &egui::Context,
        heights: Vec<f64>,
        path: Option<std::path::PathBuf>,
        geometry: Option<crate::app::coverage_export::ViewportGeometry>,
        gif_options: Option<GifOptions>,
    ) {
        let Some(base_node) = self
            .height_study
            .node_id
            .and_then(|id| self.mesh.resolve_node(id))
        else {
            self.height_study.status = "Choose an available transmitter.".to_string();
            return;
        };
        let receiver = self.test_node.resolve(None);
        let palette = gif_options.map_or(
            [
                self.mesh.config.snr_color_good,
                self.mesh.config.snr_color_fair,
                self.mesh.config.snr_color_marginal,
            ],
            |options| [options.snr_good, options.snr_fair, options.snr_marginal],
        );
        let settings = self.height_study_settings();
        let sources = self.height_study_sources();
        let trackers = self.height_study.trackers;
        let link_peers: Vec<_> = if trackers.needs_links() {
            self.mesh
                .nodes()
                .filter(|node| node.id != base_node.id && eligible_radio(node))
                .filter_map(|node| self.mesh.resolve_node(node.id))
                .collect()
        } else {
            Vec::new()
        };
        let population_tiles = if trackers.population {
            self.population_manager.loaded_tiles()
        } else {
            Vec::new()
        };
        let state = &mut self.height_study;
        state.cancel.store(0, Ordering::Relaxed);
        state.cancel = Arc::new(AtomicU64::new(1));
        state.heights = heights;
        state.next_height = 0;
        retire_large_data(
            std::mem::take(&mut state.frames),
            std::mem::take(&mut state.current_cells),
            state.rx.take(),
            state.result_rx.take(),
        );
        let old_impact = std::mem::replace(&mut state.impact_cells, Arc::new(Vec::new()));
        if !old_impact.is_empty() {
            std::thread::spawn(move || drop(old_impact));
        }
        state.gif_path = path;
        state.geometry = geometry;
        state.gif_options = gif_options;
        state.threshold_db = self.global_snr_threshold;
        state.snr_palette = palette;
        state.settings = Some(settings);
        state.sources = Some(sources);
        state.run_trackers = trackers;
        state.link_peers = link_peers;
        state.link_job = None;
        state.link_frames.clear();
        state.population_tiles = population_tiles;
        state.grid_resolution_m = None;
        state.result_notes.clear();
        state.impact_links = None;
        state.samples.clear();
        state.result_assumptions = Some(StudyAssumptions {
            receiver_name: receiver.name.clone(),
            receiver_height_m: receiver.antenna_height_agl,
            receiver_sensitivity_dbm: receiver.rx_sensitivity_dbm,
            threshold_db: state.threshold_db,
        });
        state.budget_rx = None;
        state.budget_warning = None;
        state.budget_confirmed = false;
        state.base_node = Some(base_node);
        state.radio = Some(StudyRadio::capture(
            receiver,
            &self.mesh.config.ambient_noise,
        ));
        state.show_impact = false;
        state.impact_ready = false;
        self.coverage_mesh_cache.reset();
        state.status = "Starting coverage calculations…".to_string();
        self.advance_height_study(ctx);
    }

    /// Solves the transmitter's links with its antenna at `height_m`, against the other radios
    /// captured at start and under the study's settings. The network's own links are untouched.
    fn start_height_study_links(&mut self, ctx: &egui::Context, height_m: f64) {
        let state = &mut self.height_study;
        let (Some(mut node), Some(radio), Some(settings)) = (
            state.base_node.clone(),
            state.radio.as_ref(),
            state.settings.as_ref(),
        ) else {
            state.cancel();
            return;
        };
        node.antenna_height_agl = height_m;
        let target = node.id;
        let mut nodes = vec![node];
        nodes.extend(state.link_peers.iter().cloned());
        let solve = crate::link_solve::LinkSolve {
            // Hypothetical heights are not worth keeping in the persistent link cache.
            cache: None,
            nodes,
            target: Some(target),
            frequency_mhz: settings.frequency_mhz,
            snr_marginal_db: state.threshold_db,
            ambient_noise: radio.ambient_noise.clone(),
            propagation: settings.propagation.clone(),
            land_cover_config: settings.land_cover.clone(),
            terrain: self.terrain_manager.clone(),
            land_cover: self.land_cover_manager.clone(),
            population: self.population_manager.clone(),
            lidar_storage: Default::default(),
            population_data_revision: self.population_manager.data_revision(),
            propagation_status: String::new(),
            cancel: None,
            saved_links: None,
        };
        state.status = format!(
            "Calculating links at {} ({}/{})…",
            self.unit_system.height(height_m),
            state.next_height + 1,
            state.heights.len()
        );
        state.link_job = Some(links::LinkJob::start(
            solve,
            state.cancel.clone(),
            crate::app::repaint_wake(ctx),
        ));
    }

    /// Applies the running link solve's messages and moves on once it finishes.
    fn poll_height_study_links(&mut self, ctx: &egui::Context) {
        let state = &mut self.height_study;
        let Some(job) = &mut state.link_job else {
            return;
        };
        match job.poll() {
            links::LinkPoll::Pending => {
                if let Some((done, total)) = job.progress
                    && let Some(&height) = state.heights.get(state.next_height)
                {
                    state.status = format!(
                        "Calculating links at {} ({}/{}): {done} of {total} directions…",
                        self.unit_system.height(height),
                        state.next_height + 1,
                        state.heights.len()
                    );
                }
            }
            links::LinkPoll::Finished(found) => {
                state.link_job = None;
                state.link_frames.push(found);
                state.next_height += 1;
                self.advance_height_study(ctx);
            }
            links::LinkPoll::Stopped => {
                state.cancel();
                state.status = "Link calculation stopped before completion.".to_string();
            }
        }
    }

    /// Starts the next height's coverage run, or, when all heights are done, hands the frames to
    /// a worker that builds the delta or GIF. Waits while a stage runs or the budget prompt is up.
    fn advance_height_study(&mut self, ctx: &egui::Context) {
        let state = &mut self.height_study;
        if state.rx.is_some()
            || state.link_job.is_some()
            || state.result_rx.is_some()
            || state.budget_warning.is_some()
        {
            return;
        }
        if let Some(&height) = state.heights.get(state.next_height) {
            let Some(mut node) = state.base_node.clone() else {
                state.cancel();
                return;
            };
            node.antenna_height_agl = height;
            let (tx, rx): (SyncSender<CoverageUpdate>, _) = std::sync::mpsc::sync_channel(8);
            let (budget_tx, budget_rx) = std::sync::mpsc::channel();
            state.rx = Some(rx);
            state.budget_rx = Some(budget_rx);
            state.status = format!(
                "Calculating {} ({}/{})…",
                self.unit_system.height(height),
                state.next_height + 1,
                state.heights.len()
            );
            let cancel = state.cancel.clone();
            let budget_confirmed = state.budget_confirmed;
            let snr_threshold_db = state.threshold_db;
            let snr_palette = state.snr_palette;
            let Some(settings) = state.settings.clone() else {
                state.cancel();
                return;
            };
            let Some(StudyRadio {
                receiver,
                ambient_noise,
            }) = state.radio.clone()
            else {
                state.cancel();
                return;
            };
            self.start_height_study_coverage(
                ctx,
                node,
                crate::app::actions::HeightStudyRun {
                    output: tx,
                    cancel,
                    budget: budget_tx,
                    budget_confirmed,
                    receiver,
                    snr_threshold_db,
                    snr_palette,
                    ambient_noise,
                    settings,
                },
            );
        } else if !state.heights.is_empty() {
            let (Some(transmitter), Some(settings)) = (&state.base_node, &state.settings) else {
                state.cancel();
                return;
            };
            let report = ReportInputs {
                transmitter: transmitter.id,
                positions: std::iter::once(transmitter)
                    .chain(&state.link_peers)
                    .map(|node| (node.id, (node.lat, node.lon)))
                    .collect(),
                trackers: state.run_trackers,
                hex_resolution_m: state.grid_resolution_m.unwrap_or(settings.hex_resolution_m),
                link_frames: std::mem::take(&mut state.link_frames),
                population_tiles: std::mem::take(&mut state.population_tiles),
            };
            let frames = std::mem::take(&mut state.frames);
            let path = state.gif_path.take();
            let geometry = state.geometry.take();
            let gif_options = state.gif_options.take();
            let threshold_db = state.threshold_db;
            let cancel = state.cancel.clone();
            let ctx = ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            state.result_rx = Some(rx);
            state.status = "Preparing result…".to_string();
            std::thread::spawn(move || {
                let Report {
                    samples,
                    link_frames,
                    notes,
                    positions,
                    transmitter,
                    trackers,
                } = report.build(&frames, threshold_db, &cancel);
                let result = match (path, geometry, gif_options) {
                    (Some(path), Some(geometry), Some(options)) => {
                        let frame_notes = overlay::frame_notes(
                            &samples,
                            &link_frames,
                            &positions,
                            transmitter,
                            trackers,
                            options.units,
                        );
                        write_gif(
                            &path,
                            geometry,
                            &frames,
                            &frame_notes,
                            options,
                            cancel,
                            &ctx,
                        )
                        .map(|basemap_note| PostResult::Gif {
                            path,
                            samples,
                            basemap_note,
                            notes,
                        })
                    }
                    _ if frames.len() == 2 => {
                        let delta = coverage_delta(&frames[0].1, &frames[1].1, threshold_db);
                        let impact_links = match link_frames.as_slice() {
                            [lower, higher] => {
                                Some(links::compare(transmitter, lower, higher, &positions))
                            }
                            _ => None,
                        };
                        Ok(PostResult::Delta {
                            delta,
                            samples,
                            lower_m: frames[0].0,
                            upper_m: frames[1].0,
                            impact_links,
                            notes,
                        })
                    }
                    _ => Err("Height study ended without both coverage maps.".to_string()),
                };
                let _ = tx.send(result);
                ctx.request_repaint();
            });
            state.heights.clear();
        }
    }

    /// Per-frame pump for the study's channels. Drains at most two coverage updates per frame to
    /// keep the UI responsive, and cancels if coverage settings changed mid-study.
    fn poll_height_study(&mut self, ctx: &egui::Context) {
        if self.height_study.running()
            && self.height_study.path_rx.is_none()
            && self.height_study.sources != Some(self.height_study_sources())
        {
            self.height_study.cancel();
            self.height_study.status =
                "Terrain or land-cover sources changed during the study. Run it again.".into();
            return;
        }
        if self.height_study.running()
            && self.height_study.path_rx.is_none()
            && self
                .height_study
                .settings
                .as_ref()
                .is_some_and(|settings| *settings != self.height_study_settings())
        {
            self.height_study.cancel();
            self.height_study.status =
                "Coverage settings changed during the study. Run it again for a consistent comparison."
                    .to_string();
            return;
        }
        if let Some(rx) = &self.height_study.path_rx {
            match rx.try_recv() {
                Ok(Some(path)) => {
                    self.height_study.path_rx = None;
                    if let Some((heights, geometry, options)) = self.height_study.pending_gif.take()
                    {
                        self.start_height_study(
                            ctx,
                            heights,
                            Some(path),
                            Some(geometry),
                            Some(options),
                        );
                    }
                }
                Ok(None) => {
                    self.height_study.path_rx = None;
                    self.height_study.pending_gif = None;
                    self.height_study.status = "GIF export canceled.".to_string();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.height_study.path_rx = None;
                    self.height_study.pending_gif = None;
                    self.height_study.status = "Could not open the save dialog.".to_string();
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(rx) = &self.height_study.budget_rx {
            match rx.try_recv() {
                Ok(estimate) => {
                    self.height_study.budget_rx = None;
                    self.height_study.budget_warning = Some(estimate);
                    let coverage_rx = self.height_study.rx.take();
                    retire_large_data(Vec::new(), Vec::new(), coverage_rx, None);
                    self.height_study.status =
                        "Terrain storage estimate exceeds the configured budget.".to_string();
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.height_study.budget_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
        let mut finished = false;
        let mut disconnected = false;
        if let Some(rx) = &self.height_study.rx {
            for _ in 0..2 {
                match rx.try_recv() {
                    Ok(mut update) => {
                        if update.grid_resolution_m.is_some() {
                            self.height_study.grid_resolution_m = update.grid_resolution_m;
                        }
                        self.height_study.current_cells.append(&mut update.hexes);
                        if update.is_finished {
                            finished = true;
                            break;
                        }
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) => break,
                    Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                }
            }
        }
        if finished {
            let state = &mut self.height_study;
            let height = state.heights[state.next_height];
            state
                .frames
                .push((height, std::mem::take(&mut state.current_cells)));
            state.rx = None;
            state.budget_rx = None;
            if state.run_trackers.needs_links() {
                self.start_height_study_links(ctx, height);
            } else {
                state.next_height += 1;
                self.advance_height_study(ctx);
            }
        } else if disconnected {
            self.height_study.cancel();
            self.height_study.status =
                "Coverage calculation stopped before completion.".to_string();
        }
        self.poll_height_study_links(ctx);
        if let Some(rx) = &self.height_study.result_rx {
            match rx.try_recv() {
                Ok(Ok(PostResult::Delta {
                    delta,
                    samples,
                    lower_m,
                    upper_m,
                    impact_links,
                    notes,
                })) => {
                    self.height_study.impact_links = impact_links;
                    self.height_study.result_notes = notes;
                    self.height_study.status = format!(
                        "{} vs {}: +{} cells ({}), -{} cells ({}), net {}.",
                        self.unit_system.height(upper_m),
                        self.unit_system.height(lower_m),
                        delta.gained_count,
                        self.unit_system.area(delta.gained_area_km2),
                        delta.lost_count,
                        self.unit_system.area(delta.lost_area_km2),
                        self.unit_system
                            .area(delta.gained_area_km2 - delta.lost_area_km2),
                    );
                    let old_impact = std::mem::replace(
                        &mut self.height_study.impact_cells,
                        Arc::new(delta.cells),
                    );
                    if !old_impact.is_empty() {
                        std::thread::spawn(move || drop(old_impact));
                    }
                    self.height_study.samples = samples;
                    self.height_study.impact_ready = true;
                    self.height_study.show_impact = self
                        .surface_level(crate::app::UiSurface::MapViewport)
                        .allows(crate::app::InterfaceLevel::Advanced)
                        && self
                            .surface_level(crate::app::UiSurface::MenuBar)
                            .is_advanced();
                    if self.height_study.show_impact {
                        self.packet_delivery.hide_probability_overlay();
                        self.coverage_mesh_cache.reset();
                    }
                    self.height_study.result_rx = None;
                }
                Ok(Ok(PostResult::Gif {
                    path,
                    samples,
                    basemap_note,
                    notes,
                })) => {
                    self.height_study.result_notes = notes;
                    self.height_study.status = if let Some(note) = basemap_note {
                        format!("Saved {}. {note}", path.display())
                    } else {
                        format!("Saved {}", path.display())
                    };
                    self.height_study.samples = samples;
                    self.height_study.result_rx = None;
                }
                Ok(Err(error)) => {
                    self.height_study.status = error;
                    self.height_study.result_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                    self.height_study.status = "Result worker stopped unexpectedly.".to_string();
                    self.height_study.result_rx = None;
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {}
            }
        }
    }

    pub(crate) fn show_height_study_window(&mut self, ui: &mut egui::Ui) {
        self.poll_height_study(ui.ctx());
        if !self.height_study.open {
            return;
        }
        let mut open = self.height_study.open;
        let mut start = false;
        let mut cancel = false;
        let mut confirm_budget = false;
        let mut show_impact_changed = false;
        self.height_study.population_load.poll();
        let mut load_population = None;
        study_window(ui.ctx(), &mut open)
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::HeightStudy);
                ui.label("Compare coverage for one transmitter at different antenna heights above its configured reference.");
                let receiver = self.test_node.resolve(None);
                ui.label(format!(
                    "Current Test Node: {} · {} antenna · {:.1} dBm sensitivity",
                    receiver.name, self.unit_system.height(receiver.antenna_height_agl), receiver.rx_sensitivity_dbm
                ))
                .on_hover_text("Receiver settings used for TX coverage at every height. Change the Test Node in Global Coverage Settings before starting a new study.");
                ui.label(format!("Current SNR threshold: {:.1} dB", self.global_snr_threshold))
                    .on_hover_text("A cell counts as covered when its modeled SNR meets this threshold. The current value is used when a new study starts.");
                let running = self.height_study.running();
                let edit_disabled_tip = "Cancel the current height study before changing its inputs.";
                ui.add_enabled_ui(!running, |ui| {
                let selected_name = self.height_study.node_id
                    .and_then(|id| self.mesh.get_node(id))
                    .map_or("Choose a transmitter", |node| node.name.as_str());
                egui::ComboBox::from_label("Transmitter")
                    .selected_text(selected_name)
                    .show_ui(ui, |ui| {
                        for node in self.mesh.nodes().filter(|n| n.enabled && !n.hidden && n.node_type != crate::graph::models::NodeType::Marker) {
                            ui.selectable_value(&mut self.height_study.node_id, Some(node.id), &node.name)
                                .on_hover_text("Study this transmitter at its current location, using its radio settings and coverage range. Its saved antenna height will not change.")
                                .on_disabled_hover_text(edit_disabled_tip);
                        }
                    })
                    .response
                    .on_hover_text("Choose an enabled transmitter. The study changes only its modeled antenna height and uses the configured Test Node as the receiver.")
                    .on_disabled_hover_text(edit_disabled_tip);
                // One slider per row: side by side they force a window too wide to narrow.
                crate::app::units::height_slider(
                    ui,
                    self.unit_system,
                    &mut self.height_study.lower_m,
                    0.1..=1_000.0,
                    "Lower height",
                    0.5,
                    "Baseline antenna height, measured from the transmitter's configured height reference. The saved node is unchanged.",
                )
                .on_disabled_hover_text(edit_disabled_tip);
                crate::app::units::height_slider(
                    ui,
                    self.unit_system,
                    &mut self.height_study.upper_m,
                    0.1..=1_000.0,
                    "Higher height",
                    0.5,
                    "Comparison antenna height measured from the same reference. It must exceed the lower height.",
                )
                .on_disabled_hover_text(edit_disabled_tip);
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.height_study.mode, HeightStudyMode::GainMap, "Height impact map")
                        .on_hover_text("Compare two heights at the current SNR threshold. Green cells gain coverage; red cells lose coverage. The normal coverage layer can be restored afterward.")
                        .on_disabled_hover_text(edit_disabled_tip);
                    ui.selectable_value(&mut self.height_study.mode, HeightStudyMode::Gif, "Animated GIF")
                        .on_hover_text("Save coverage at each height as a labeled GIF of the current viewport. Choose an optional basemap and SNR legend; up to 20 frames and 4 megapixels.")
                        .on_disabled_hover_text(edit_disabled_tip);
                });
                if self.height_study.mode == HeightStudyMode::Gif {
                    ui.horizontal(|ui| {
                        crate::app::units::height_slider(
                            ui,
                            self.unit_system,
                            &mut self.height_study.step_m,
                            0.1..=1_000.0,
                            "Height step",
                            0.5,
                            "Height added between GIF frames. The higher endpoint is always included, even when the step does not divide the range.",
                        )
                        .on_disabled_hover_text(edit_disabled_tip);
                    });
                    let offline = crate::engine::download_tracker::control_state()
                        == crate::engine::download_tracker::DownloadControlState::Offline;
                    let basemap_available = self.map_manager.base_map != BaseMap::None && !offline;
                    ui.add_enabled(
                        basemap_available,
                        egui::Checkbox::new(&mut self.height_study.gif_include_basemap, "Include current basemap"),
                    )
                    .on_hover_text("Fetch the current map's basemap once and place it beneath every GIF frame. Missing tiles use a plain fill.")
                    .on_disabled_hover_text(if running {
                        edit_disabled_tip
                    } else if offline {
                        "Work Offline is on. Turn it off to fetch basemap tiles for a GIF."
                    } else {
                        "Select a basemap other than None to include it in a GIF."
                    });
                    ui.checkbox(&mut self.height_study.gif_include_legend, "Include SNR legend")
                        .on_hover_text("Draw a legend for the current good, fair, marginal, and poor SNR color bands on each frame.")
                        .on_disabled_hover_text(edit_disabled_tip);
                    ui.label("GIF uses the current map viewport and labels each frame's height.");
                } else {
                    ui.label("Green cells gain coverage; red cells lose it at the higher height. Existing map coverage is preserved.");
                }
                let is_gif = self.height_study.mode == HeightStudyMode::Gif;
                let has_population = self.population_manager.has_loaded_data();
                let trackers = &mut self.height_study.trackers;
                ui.horizontal_wrapped(|ui| {
                    ui.label("Trackers:");
                    if is_gif {
                        ui.checkbox(&mut trackers.area_on_frames, "Covered area")
                            .on_hover_text("Stamp the covered area on every GIF frame. The results here chart it either way.")
                            .on_disabled_hover_text(edit_disabled_tip);
                    } else {
                        ui.add_enabled(false, egui::Checkbox::new(&mut true, "Covered area"))
                            .on_disabled_hover_text("Covered area is always reported. Choose Animated GIF to also stamp it on frames.");
                    }
                    ui.add_enabled(
                        has_population,
                        egui::Checkbox::new(&mut trackers.population, "Covered population"),
                    )
                    .on_hover_text("Estimate the people in the covered cells at each height from the loaded WorldPop rasters, in the results and on GIF frames.")
                    .on_disabled_hover_text(if running {
                        edit_disabled_tip
                    } else {
                        "No population raster is loaded. Use Load population data below."
                    });
                    ui.checkbox(&mut trackers.link_count, "Link count")
                        .on_hover_text("Count the other enabled, visible radios this transmitter links with at each height, in the results and on GIF frames. Solving links at every height adds time.")
                        .on_disabled_hover_text(edit_disabled_tip);
                    ui.checkbox(&mut trackers.show_links, "Show links")
                        .on_hover_text(if is_gif {
                            "Draw this transmitter's links on every GIF frame, colored by SNR band. Other radios' links are not drawn. Solving links at every height adds time."
                        } else {
                            "Draw this transmitter's links on the height impact map in place of its usual links: green gained, red lost, white unchanged. Solving links at both heights adds time."
                        })
                        .on_disabled_hover_text(edit_disabled_tip);
                });
                let wants_population = trackers.population;
                // Offer the transmitter's country when no loaded raster reaches it.
                if let Some(node) = self.height_study.node_id.and_then(|id| self.mesh.get_node(id))
                    && (wants_population || !has_population)
                    && !self.population_manager.loaded_raster_bounds().iter().any(|(_, bounds)| {
                        (bounds.south..=bounds.north).contains(&node.lat)
                            && (bounds.west..=bounds.east).contains(&node.lon)
                    })
                    && let Some(country) = crate::engine::population::country_code_for_point(node.lat, node.lon)
                {
                    if self.height_study.population_load.is_loading() {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(format!("Loading {country} population data…"));
                        });
                    } else if ui.button(format!("Load population data ({country})"))
                        .on_hover_text("Load this country's WorldPop raster from the cache, downloading it from the configured population sources if needed. Large countries take a while. Runs in the background.")
                        .on_disabled_hover_text(edit_disabled_tip)
                        .clicked()
                    {
                        load_population = Some(country);
                    }
                }
                if let Some(message) = &self.height_study.population_load.message {
                    ui.label(message);
                }
                });
                let plan = height_plan(self.height_study.lower_m, self.height_study.upper_m, self.height_study.step_m, self.height_study.mode, self.unit_system);
                if let Err(error) = &plan { ui.colored_label(egui::Color32::YELLOW, error); }
                if self.height_study.mode == HeightStudyMode::Gif
                    && let Ok(heights) = &plan
                {
                    ui.label(format!("{} frames", heights.len()));
                }
                if let Some(estimate) = self.height_study.budget_warning {
                    ui.colored_label(egui::Color32::YELLOW, format!(
                        "Terrain needs about {:.2} GiB, above the {:.2} GiB cache budget.",
                        estimate.required_gb(), estimate.budget_gb()
                    ));
                    ui.horizontal(|ui| {
                        if ui.button("Continue anyway")
                            .on_hover_text("Resume terrain downloads for this study even though the estimate exceeds the configured cache budget. Disk use may grow beyond that limit.")
                            .clicked() { confirm_budget = true; }
                        if ui.button("Cancel")
                            .on_hover_text("Stop the paused study. No additional terrain will be fetched for it, and existing coverage remains available.")
                            .clicked() { cancel = true; }
                    });
                } else if running {
                    ui.horizontal(|ui| { ui.spinner(); if ui.button("Cancel").on_hover_text("Stop the current calculations or GIF export. An earlier completed coverage view remains available.").clicked() { cancel = true; } });
                } else if ui.add_enabled(plan.is_ok() && self.height_study.node_id.is_some_and(|id| self.mesh.get_node(id).is_some_and(|node| node.enabled && !node.hidden && node.node_type != crate::graph::models::NodeType::Marker)), egui::Button::new("Calculate"))
                    .on_hover_text("Run coverage in the background. Height impact map compares the two heights; Animated GIF first asks where to save its frames. The transmitter's saved settings are unchanged.")
                    .on_disabled_hover_text(match &plan {
                        Err(error) => format!("Cannot calculate: {error}"),
                        Ok(_) => "Choose an enabled transmitter to calculate coverage.".to_string(),
                    })
                    .clicked() { start = true; }
                if self.height_study.impact_ready {
                    show_impact_changed = ui.checkbox(&mut self.height_study.show_impact, "Show height impact on map")
                        .on_hover_text("Show green gained cells and red lost cells from the last comparison. Turn this off to restore the previous coverage layer; File → Export → Coverage Image exports the visible view.")
                        .changed();
                }
                if self.height_study.map_links().is_some() {
                    ui.label("Map links: green gained · red lost · white unchanged.");
                }
                if !self.height_study.status.is_empty() { ui.label(&self.height_study.status); }
                if !self.height_study.samples.is_empty() {
                    let (checked, ran) = (self.height_study.trackers, self.height_study.run_trackers);
                    if !running
                        && ((checked.population && !ran.population)
                            || (checked.needs_links() && !ran.needs_links()))
                    {
                        ui.label("Calculate again to add the newly checked population or link options.");
                    }
                    if let Some(assumptions) = &self.height_study.result_assumptions {
                        ui.label(format!(
                            "Result used {} ({} antenna, {:.1} dBm sensitivity) and {:.1} dB SNR threshold.",
                            assumptions.receiver_name,
                            self.unit_system.height(assumptions.receiver_height_m),
                            assumptions.receiver_sensitivity_dbm,
                            assumptions.threshold_db,
                        ));
                    }
                    for note in &self.height_study.result_notes {
                        ui.label(note);
                    }
                    // Last, so the charts can take the rest of the window.
                    results::show(ui, &self.height_study.samples, self.unit_system);
                }
            }));
        self.height_study.open = open;
        if let Some(country) = load_population {
            self.height_study
                .population_load
                .start(country, &self.population_manager, ui.ctx());
        }
        if show_impact_changed {
            if self.height_study.show_impact {
                self.packet_delivery.hide_probability_overlay();
            }
            self.coverage_mesh_cache.reset();
        }
        if cancel {
            self.height_study.cancel();
        }
        if confirm_budget {
            self.height_study.budget_warning = None;
            self.height_study.budget_confirmed = true;
            self.advance_height_study(ui.ctx());
        }
        if start {
            let Ok(heights) = height_plan(
                self.height_study.lower_m,
                self.height_study.upper_m,
                self.height_study.step_m,
                self.height_study.mode,
                self.unit_system,
            ) else {
                return;
            };
            if self.height_study.mode == HeightStudyMode::Gif {
                let geometry = self
                    .visible_bounds
                    .ok_or(crate::app::coverage_export::PlanError::NoViewport)
                    .and_then(|bounds| {
                        crate::app::coverage_export::plan_viewport(
                            bounds,
                            self.map_manager.memory.zoom(),
                            1.0,
                        )
                    });
                match geometry {
                    Ok(geometry) if geometry.total_pixels() <= 4_000_000 => {
                        let options = GifOptions {
                            units: self.unit_system,
                            include_basemap: self.height_study.gif_include_basemap,
                            include_legend: self.height_study.gif_include_legend,
                            base_map: self.map_manager.base_map,
                            offline: crate::engine::download_tracker::control_state()
                                == crate::engine::download_tracker::DownloadControlState::Offline,
                            snr_good: self.mesh.config.snr_color_good,
                            snr_fair: self.mesh.config.snr_color_fair,
                            snr_marginal: self.mesh.config.snr_color_marginal,
                        };
                        let (tx, rx) = std::sync::mpsc::channel();
                        self.height_study.path_rx = Some(rx);
                        self.height_study.pending_gif = Some((heights, geometry, options));
                        self.height_study.status = "Choose a GIF destination…".to_string();
                        let ctx = ui.ctx().clone();
                        std::thread::spawn(move || {
                            let path = rfd::FileDialog::new()
                                .add_filter("Animated GIF", &["gif"])
                                .set_file_name("height-coverage.gif")
                                .save_file();
                            let _ = tx.send(path);
                            ctx.request_repaint();
                        });
                    }
                    Ok(_) => {
                        self.height_study.status =
                            "GIF viewport exceeds 4 MP. Make the window smaller or zoom in."
                                .to_string()
                    }
                    Err(error) => self.height_study.status = error.message(),
                }
            } else {
                self.start_height_study(ui.ctx(), heights, None, None, None);
            }
        }
        if self.height_study.running() {
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

/// What the result worker needs, besides coverage frames, to describe each height.
struct ReportInputs {
    transmitter: NodeId,
    /// `(latitude, longitude)` of the transmitter and every link peer.
    positions: HashMap<NodeId, (f64, f64)>,
    trackers: Trackers,
    hex_resolution_m: f64,
    /// Empty when links were not solved.
    link_frames: Vec<links::HeightLinks>,
    population_tiles: Vec<Arc<PopulationTile>>,
}

struct Report {
    samples: Vec<CoverageSample>,
    link_frames: Vec<links::HeightLinks>,
    notes: Vec<String>,
    transmitter: NodeId,
    positions: HashMap<NodeId, (f64, f64)>,
    trackers: Trackers,
}

impl ReportInputs {
    /// Worker only: measures coverage, population and links for every frame.
    fn build(mut self, frames: &[CoverageFrame], threshold_db: f64, cancel: &AtomicU64) -> Report {
        let mut samples = coverage_samples(frames, threshold_db);
        let mut notes = Vec::new();
        if self.trackers.population {
            if !self.population_tiles.is_empty() {
                trackers::add_population(
                    &mut samples,
                    &covered_cells(frames, threshold_db),
                    cancel,
                    trackers::raster_lookup(&self.population_tiles, self.hex_resolution_m),
                );
            }
            if samples.iter().all(|sample| sample.population.is_none()) {
                notes.push(
                    "Population unavailable: no loaded raster reaches the covered cells."
                        .to_string(),
                );
            }
        }
        let excluded = links::exclude_unknown(&mut self.link_frames);
        if excluded > 0 {
            notes.push(format!(
                "Link directions that could not be evaluated, excluded at every height: {excluded}."
            ));
        }
        if self.link_frames.iter().any(|frame| frame.incomplete) {
            notes.push(
                "Some link estimates used missing or substitute terrain or clutter data."
                    .to_string(),
            );
        }
        for (sample, frame) in samples.iter_mut().zip(&self.link_frames) {
            sample.links = Some(frame.total(self.transmitter));
        }
        Report {
            samples,
            link_frames: self.link_frames,
            notes,
            transmitter: self.transmitter,
            positions: self.positions,
            trackers: self.trackers,
        }
    }
}

/// Renders and encodes the GIF on a worker, writing to a temp file beside `path` and renaming on
/// success so a failure or cancel never clobbers an existing destination. `cancel` is live only
/// while it holds 1. Returns an optional note about omitted extras (basemap gaps, legend).
fn write_gif(
    path: &std::path::Path,
    geometry: crate::app::coverage_export::ViewportGeometry,
    frames: &[CoverageFrame],
    frame_notes: &[overlay::FrameNotes],
    options: GifOptions,
    cancel: Arc<AtomicU64>,
    ctx: &egui::Context,
) -> Result<Option<String>, String> {
    use image::codecs::gif::{GifEncoder, Repeat};
    use image::{Delay, Frame, RgbaImage};
    static TEMP_NONCE: AtomicU64 = AtomicU64::new(0);
    let width = geometry.width as usize;
    let height = geometry.height as usize;
    let (background, basemap_note) = if options.include_basemap {
        crate::app::coverage_export::render_gif_basemap(
            geometry,
            options.base_map,
            options.offline,
            cancel.clone(),
            ctx,
        )?
    } else {
        (vec![255u8; width * height * 4], None)
    };
    if cancel.load(Ordering::Relaxed) != 1 {
        return Err("GIF export canceled.".to_string());
    }
    let (temp_path, file) = (0..8)
        .find_map(|_| {
            let mut name = path.file_name()?.to_os_string();
            name.push(format!(
                ".ridgecast-{}-{}.tmp",
                std::process::id(),
                TEMP_NONCE.fetch_add(1, Ordering::Relaxed)
            ));
            let temp_path = path.with_file_name(name);
            match std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(file) => Some(Ok((temp_path, file))),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(error) => Some(Err(format!("Could not create GIF: {error}"))),
            }
        })
        .ok_or("Could not reserve a temporary GIF file")??;
    let mut encoder = GifEncoder::new(file);
    let result = (|| {
        encoder
            .set_repeat(Repeat::Infinite)
            .map_err(|e| e.to_string())?;
        let mut legend_omitted = false;
        let mut tracker_omitted = false;
        let control = crate::export_job::ExportControl {
            flag: cancel.clone(),
        };
        for (index, (height_m, cells)) in frames.iter().enumerate() {
            if cancel.load(Ordering::Relaxed) != 1 {
                return Err("GIF export canceled.".to_string());
            }
            let mut pixels = background.clone();
            let mut projected = Vec::with_capacity(8);
            for cell in cells {
                if cancel.load(Ordering::Relaxed) != 1 {
                    return Err("GIF export canceled.".to_string());
                }
                projected.clear();
                projected.extend(
                    cell.polygon
                        .iter()
                        .map(|&(lat, lon)| geometry.to_pixel(lon, lat)),
                );
                crate::app::coverage_export::fill_polygon_rgba(
                    &mut pixels,
                    width,
                    height,
                    &projected,
                    cell.color_rgba,
                );
            }
            let notes = frame_notes.get(index);
            if let Some(notes) = notes {
                overlay::draw_links(&mut pixels, geometry, notes, options, &control)
                    .map_err(|_| "GIF export canceled.".to_string())?;
            }
            if options.include_legend && !draw_gif_legend(&mut pixels, width, height, options) {
                legend_omitted = true;
            }
            draw_height_label(&mut pixels, width, height, *height_m, options.units);
            if let Some(notes) = notes
                && !overlay::draw_tracker_card(&mut pixels, width, height, &notes.tracker)
            {
                tracker_omitted = true;
            }
            let image = RgbaImage::from_raw(geometry.width, geometry.height, pixels)
                .ok_or("Could not construct GIF frame")?;
            encoder
                .encode_frame(Frame::from_parts(
                    image,
                    0,
                    0,
                    Delay::from_numer_denom_ms(700, 1),
                ))
                .map_err(|e| format!("Could not encode GIF frame: {e}"))?;
        }
        Ok((legend_omitted, tracker_omitted))
    })();
    drop(encoder);
    let (legend_omitted, tracker_omitted) = match result {
        Ok(omitted) => omitted,
        Err(error) => {
            let _ = std::fs::remove_file(&temp_path);
            return Err(error);
        }
    };
    commit_gif(&temp_path, path, &cancel)?;
    let mut notes = Vec::new();
    if let Some(note) = basemap_note {
        notes.push(note);
    }
    if legend_omitted {
        notes.push("The viewport was too small for the SNR legend.".to_string());
    }
    if tracker_omitted {
        notes.push("The viewport was too small for the tracker card.".to_string());
    }
    Ok((!notes.is_empty()).then(|| notes.join(" ")))
}

/// Atomically moves the finished temp file over `path`; removes it on cancel or failure.
fn commit_gif(
    temp_path: &std::path::Path,
    path: &std::path::Path,
    cancel: &AtomicU64,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) != 1 {
        let _ = std::fs::remove_file(temp_path);
        return Err("GIF export canceled.".to_string());
    }
    std::fs::rename(temp_path, path).map_err(|error| {
        let _ = std::fs::remove_file(temp_path);
        format!("Could not save GIF to {}: {error}", path.display())
    })
}

/// Draw a compact SNR color key in the bottom-right of a GIF frame.
fn draw_gif_legend(pixels: &mut [u8], width: usize, height: usize, options: GifOptions) -> bool {
    let labels = [
        format!("GOOD >= {:.1}", options.snr_good),
        format!("FAIR >= {:.1}", options.snr_fair),
        format!("MARG > {:.1}", options.snr_marginal),
        format!("POOR <= {:.1}", options.snr_marginal),
    ];
    let card_width = labels.iter().map(|label| label.len()).max().unwrap_or(0) * 8 + 37;
    let card_height = 83;
    if width < card_width + 12 || height < card_height + 12 || pixels.len() != width * height * 4 {
        return false;
    }
    let x0 = width - card_width - 6;
    let y0 = height - card_height - 6;
    for y in y0..y0 + card_height {
        for x in x0..x0 + card_width {
            let offset = (y * width + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(
                if x == x0 || x == x0 + card_width - 1 || y == y0 || y == y0 + card_height - 1 {
                    &[0, 0, 0, 255]
                } else {
                    &[255, 255, 255, 255]
                },
            );
        }
    }
    draw_small_text(pixels, width, height, x0 + 8, y0 + 5, "SNR dB");
    for (index, (label, color)) in labels.iter().zip(GIF_BAND_COLORS).enumerate() {
        let y = y0 + 20 + index * 14;
        for row in y..y + 10 {
            for col in x0 + 8..x0 + 20 {
                let offset = (row * width + col) * 4;
                pixels[offset..offset + 4].copy_from_slice(&color);
            }
        }
        draw_small_text(pixels, width, height, x0 + 26, y, label);
    }
    true
}

/// Draws `text` in the 3x5 bitmap font (see `small_glyph`) at 2x scale, 8 px per character.
/// Characters without a glyph are skipped.
fn draw_small_text(pixels: &mut [u8], width: usize, height: usize, x: usize, y: usize, text: &str) {
    for (index, ch) in text.chars().enumerate() {
        let Some(rows) = small_glyph(ch) else {
            continue;
        };
        for (row, bits) in rows.into_iter().enumerate() {
            for col in 0..3 {
                if bits & (1 << (2 - col)) == 0 {
                    continue;
                }
                for dy in 0..2 {
                    for dx in 0..2 {
                        let px = x + index * 8 + col * 2 + dx;
                        let py = y + row * 2 + dy;
                        if px < width && py < height {
                            let offset = (py * width + px) * 4;
                            pixels[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]);
                        }
                    }
                }
            }
        }
    }
}

/// 3x5 glyph rows, one per `u8`; bit 2 is the leftmost pixel.
fn small_glyph(ch: char) -> Option<[u8; 5]> {
    Some(match ch {
        '0' | 'O' => [7, 5, 5, 5, 7],
        '1' => [2, 6, 2, 2, 7],
        '2' => [7, 1, 7, 4, 7],
        '3' => [7, 1, 7, 1, 7],
        '4' => [5, 5, 7, 1, 1],
        '5' => [7, 4, 7, 1, 7],
        '6' => [7, 4, 7, 5, 7],
        '7' => [7, 1, 1, 1, 1],
        '8' => [7, 5, 7, 5, 7],
        '9' => [7, 5, 7, 1, 7],
        'A' => [2, 5, 7, 5, 5],
        'B' => [6, 5, 6, 5, 6],
        'd' => [1, 1, 7, 5, 7],
        'D' => [6, 5, 5, 5, 6],
        'E' => [7, 4, 6, 4, 7],
        'F' => [7, 4, 6, 4, 4],
        'G' => [7, 4, 5, 5, 7],
        'I' => [7, 2, 2, 2, 7],
        'K' => [5, 5, 6, 5, 5],
        'L' => [4, 4, 4, 4, 7],
        'M' => [5, 7, 7, 5, 5],
        'N' => [5, 7, 7, 7, 5],
        'P' => [6, 5, 6, 4, 4],
        'R' => [6, 5, 6, 5, 5],
        'S' => [7, 4, 7, 1, 7],
        'T' => [7, 2, 2, 2, 2],
        'W' => [5, 5, 7, 7, 5],
        'Y' => [5, 5, 2, 2, 2],
        ',' => [0, 0, 0, 2, 4],
        '>' => [4, 2, 1, 2, 4],
        '<' => [1, 2, 4, 2, 1],
        '=' => [0, 7, 0, 7, 0],
        '-' => [0, 0, 7, 0, 0],
        '.' => [0, 0, 0, 0, 2],
        ' ' => [0, 0, 0, 0, 0],
        _ => return None,
    })
}

/// Small bitmap caption so exported frames identify their antenna height.
fn draw_height_label(
    pixels: &mut [u8],
    width: usize,
    height: usize,
    meters: f64,
    units: crate::app::units::UnitSystem,
) {
    let label = units.height(meters);
    let glyphs: [&[u8; 15]; 17] = [
        b"111101101101111",
        b"010110010010111",
        b"111001111100111",
        b"111001111001111",
        b"101101111001001",
        b"111100111001111",
        b"111100111101111",
        b"111001001001001",
        b"111101111101111",
        b"111101111001111",
        b"000000000000010",
        b"000000000000000",
        b"000110111101101",
        b"011010111010010", // f
        b"010111010010011", // t
        b"001010010010001", // (
        b"100010010010100", // )
    ];
    if width < 70 || height < 24 {
        return;
    }
    let box_width = (label.len() * 8 + 12).min(width);
    for y in 4..23.min(height) {
        for x in 4..(box_width + 4).min(width) {
            let offset = (y * width + x) * 4;
            pixels[offset..offset + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    for (index, ch) in label.chars().enumerate() {
        let glyph = match ch {
            '0'..='9' => Some(glyphs[(ch as u8 - b'0') as usize]),
            '.' => Some(glyphs[10]),
            ' ' => Some(glyphs[11]),
            'm' => Some(glyphs[12]),
            'f' => Some(glyphs[13]),
            't' => Some(glyphs[14]),
            '(' => Some(glyphs[15]),
            ')' => Some(glyphs[16]),
            _ => None,
        };
        let Some(glyph) = glyph else {
            continue;
        };
        for row in 0..5 {
            for col in 0..3 {
                if glyph[row * 3 + col] != b'1' {
                    continue;
                }
                for dy in 0..2 {
                    for dx in 0..2 {
                        let x = 10 + index * 8 + col * 2 + dx;
                        let y = 8 + row * 2 + dy;
                        if x < width && y < height {
                            let offset = (y * width + x) * 4;
                            pixels[offset..offset + 4].copy_from_slice(&[0, 0, 0, 255]);
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn height_samples_keep_the_original_noise_settings_after_a_config_edit() {
        let mut noise = crate::engine::ambient_noise::AmbientNoiseConfig::default();
        let radio = crate::graph::models::NodeProfile::default().resolve(None);
        let input = StudyRadio::capture(radio, &noise);
        let lower_sample = input.clone();
        noise.local_radius_m += 50.0;
        let upper_sample = input.clone();
        assert_eq!(lower_sample.ambient_noise, upper_sample.ambient_noise);
        assert_ne!(upper_sample.ambient_noise, noise);
    }

    #[test]
    fn document_replacement_cancels_and_detaches_the_study() {
        let (path_tx, path_rx) = std::sync::mpsc::channel();
        path_tx.send(Some("retired.gif".into())).unwrap();
        let cancel = Arc::new(AtomicU64::new(1));
        let mut study = HeightStudyState {
            open: true,
            node_id: Some(7),
            show_impact: true,
            impact_ready: true,
            impact_cells: Arc::new(vec![cell(0.0, 4.0)]),
            cancel: cancel.clone(),
            path_rx: Some(path_rx),
            ..Default::default()
        };

        study.reset_for_document();

        assert_eq!(cancel.load(Ordering::Relaxed), 0);
        assert!(!study.running());
        assert!(study.node_id.is_none());
        assert!(study.impact_cells.is_empty());
        assert!(!study.show_impact && !study.impact_ready && !study.open);
    }

    fn cell(lon: f64, snr_db: f64) -> HexCell {
        HexCell {
            polygon: vec![(0.0, lon), (1.0, lon), (1.0, lon + 1.0)],
            color_rgba: (0, 0, 0, 150),
            snr_db,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn height_delta_counts_gains_and_losses_without_double_counting_shared_cells() {
        let lower = vec![cell(0.0, 5.0), cell(2.0, 5.0), cell(4.0, -2.0)];
        let higher = vec![cell(0.0, 7.0), cell(2.0, -1.0), cell(4.0, 3.0)];
        let delta = coverage_delta(&lower, &higher, 0.0);
        assert_eq!((delta.gained_count, delta.lost_count), (1, 1));
        assert_eq!(delta.cells.len(), 2);
        assert!(delta.gained_area_km2 > 0.0);
        assert!((delta.gained_area_km2 - delta.lost_area_km2).abs() < 0.001);
        assert!(
            delta
                .cells
                .iter()
                .any(|cell| cell.color_rgba == (0, 205, 100, 255))
        );
        assert!(
            delta
                .cells
                .iter()
                .any(|cell| cell.color_rgba == (230, 70, 70, 255))
        );
    }

    #[test]
    fn height_delta_excludes_cells_unknown_at_either_height() {
        let mut lower_unknown = cell(0.0, -5.0);
        lower_unknown.unavailable_offline = true;
        let mut higher_unknown = cell(2.0, -5.0);
        higher_unknown.unavailable_offline = true;
        let delta = coverage_delta(
            &[lower_unknown, cell(2.0, 5.0)],
            &[cell(0.0, 5.0), higher_unknown],
            0.0,
        );
        assert_eq!((delta.gained_count, delta.lost_count), (0, 0));
        assert!(delta.cells.is_empty());
    }

    #[test]
    fn height_samples_report_covered_area_at_each_height() {
        let frames = vec![
            (5.0, vec![cell(0.0, 5.0)]),
            (10.0, vec![cell(0.0, 5.0), cell(2.0, 5.0)]),
            (15.0, vec![cell(0.0, -5.0)]),
        ];
        let samples = coverage_samples(&frames, 0.0);
        assert_eq!(
            samples
                .iter()
                .map(|sample| sample.height_m)
                .collect::<Vec<_>>(),
            vec![5.0, 10.0, 15.0]
        );
        assert!(samples[0].area_km2 > 0.0);
        assert!((samples[1].area_km2 - samples[0].area_km2 * 2.0).abs() < 1.0);
        assert_eq!(samples[2].area_km2, 0.0);
    }

    #[test]
    fn height_samples_use_same_known_terrain_across_frames() {
        let mut unknown = cell(0.0, 0.0);
        unknown.unavailable_offline = true;
        let frames = vec![
            (5.0, vec![cell(0.0, 5.0), cell(2.0, 5.0)]),
            (10.0, vec![unknown, cell(2.0, 5.0)]),
        ];
        let samples = coverage_samples(&frames, 0.0);
        assert!((samples[0].area_km2 - samples[1].area_km2).abs() < 0.001);
    }

    #[test]
    fn gif_heights_include_upper_endpoint_and_limit_frames() {
        let units = crate::app::units::UnitSystem::Metric;
        assert_eq!(
            height_plan(5.0, 16.0, 5.0, HeightStudyMode::Gif, units).unwrap(),
            vec![5.0, 10.0, 15.0, 16.0]
        );
        assert!(height_plan(1.0, 100.0, 1.0, HeightStudyMode::Gif, units).is_err());
        assert!(height_plan(1.0, 2.0, f64::MIN_POSITIVE, HeightStudyMode::Gif, units).is_err());
        assert_eq!(
            height_plan(0.1, 0.4, 0.1, HeightStudyMode::Gif, units)
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn height_range_error_leads_with_the_selected_units() {
        use crate::app::units::UnitSystem;
        let metric =
            height_plan(0.0, 10.0, 1.0, HeightStudyMode::Gif, UnitSystem::Metric).unwrap_err();
        let customary = height_plan(
            0.0,
            10.0,
            1.0,
            HeightStudyMode::Gif,
            UnitSystem::UsCustomary,
        )
        .unwrap_err();
        assert!(metric.contains("at least 0.1 m (0.3 ft)"), "{metric}");
        assert!(customary.contains("at least 0.3 ft (0.1 m)"), "{customary}");
    }

    #[test]
    fn gif_export_contains_labeled_frames() {
        use image::AnimationDecoder;
        let path =
            std::env::temp_dir().join(format!("ridgecast-height-study-{}.gif", std::process::id()));
        let geometry = crate::app::coverage_export::ViewportGeometry {
            world_size: 256.0,
            x0: 0.0,
            y0: 0.0,
            width: 90,
            height: 30,
        };
        write_gif(
            &path,
            geometry,
            &[(5.0, Vec::new()), (10.0, Vec::new())],
            &[],
            GifOptions::default(),
            Arc::new(AtomicU64::new(1)),
            &egui::Context::default(),
        )
        .unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).unwrap();
        let frames = decoder.into_frames().collect_frames().unwrap();
        assert_eq!(frames.len(), 2);
        assert_ne!(
            frames[0].buffer().get_pixel(10, 8),
            frames[1].buffer().get_pixel(10, 8)
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gif_legend_draws_all_four_snr_bands() {
        use image::AnimationDecoder;
        let path = std::env::temp_dir().join(format!(
            "ridgecast-height-study-legend-{}.gif",
            std::process::id()
        ));
        let geometry = crate::app::coverage_export::ViewportGeometry {
            world_size: 256.0,
            x0: 0.0,
            y0: 0.0,
            width: 256,
            height: 128,
        };
        let options = GifOptions {
            units: crate::app::units::UnitSystem::Metric,
            include_basemap: false,
            include_legend: true,
            base_map: BaseMap::None,
            offline: true,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: 0.0,
        };
        write_gif(
            &path,
            geometry,
            &[(5.0, Vec::new())],
            &[],
            options,
            Arc::new(AtomicU64::new(1)),
            &egui::Context::default(),
        )
        .unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let decoder = image::codecs::gif::GifDecoder::new(std::io::BufReader::new(file)).unwrap();
        let frames = decoder.into_frames().collect_frames().unwrap();
        let colors: HashSet<_> = frames[0].buffer().pixels().map(|pixel| pixel.0).collect();
        for color in [
            [0, 200, 0, 255],
            [200, 200, 0, 255],
            [255, 100, 0, 255],
            [200, 0, 0, 255],
        ] {
            assert!(
                colors.contains(&color),
                "missing SNR legend color {color:?}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn canceled_gif_export_preserves_existing_destination() {
        let path = std::env::temp_dir().join(format!(
            "ridgecast-height-study-preserve-{}.gif",
            std::process::id()
        ));
        std::fs::write(&path, b"existing GIF").unwrap();
        let geometry = crate::app::coverage_export::ViewportGeometry {
            world_size: 256.0,
            x0: 0.0,
            y0: 0.0,
            width: 90,
            height: 30,
        };
        assert!(
            write_gif(
                &path,
                geometry,
                &[(5.0, Vec::new())],
                &[],
                GifOptions::default(),
                Arc::new(AtomicU64::new(0)),
                &egui::Context::default(),
            )
            .is_err()
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"existing GIF");
        write_gif(
            &path,
            geometry,
            &[(5.0, Vec::new())],
            &[],
            GifOptions::default(),
            Arc::new(AtomicU64::new(1)),
            &egui::Context::default(),
        )
        .unwrap();
        assert!(std::fs::read(&path).unwrap().starts_with(b"GIF"));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn cancel_before_commit_keeps_existing_gif() {
        let directory = std::env::temp_dir();
        let name = format!("ridgecast-height-study-commit-{}", std::process::id());
        let path = directory.join(format!("{name}.gif"));
        let temp_path = directory.join(format!("{name}.tmp"));
        std::fs::write(&path, b"old GIF").unwrap();
        std::fs::write(&temp_path, b"new GIF").unwrap();
        assert!(commit_gif(&temp_path, &path, &AtomicU64::new(0)).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), b"old GIF");
        assert!(!temp_path.exists());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn gain_area_uses_cell_polygon() {
        let square = HexCell {
            polygon: vec![(0.0, 0.0), (0.0, 0.01), (0.01, 0.01), (0.01, 0.0)],
            color_rgba: (0, 0, 0, 0),
            snr_db: 1.0,
            unavailable_offline: false,
            best_unit: None,
        };
        assert!((cell_area_km2(&square) - 1.239).abs() < 0.01);
    }
}
