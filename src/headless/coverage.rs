//! Generating a coverage map, as a job.
//!
//! The run itself lives in [`crate::coverage_run`], shared with the desktop
//! application. This module is the job wrapper: it drains the batch channel,
//! reports phases, and turns a pile of cells into something a caller can act on.
//!
//! # Why the result is summarised
//!
//! A coverage run produces up to 150,000 cells. Returning them all would be tens
//! of megabytes of JSON that no caller can reason about, so the default answer is
//! a summary: area by band, population reached, and the extent covered. The cells
//! themselves are available on request, and can be written to a GeoJSON file
//! rather than returned inline.

use super::engine::Engine;
use super::jobs::JobContext;
use super::session::{Bounds, Session};
use crate::coverage_bands::{SignalBand, signal_band};
use crate::coverage_run::{CoverageRun, CoverageRunPolicy, HEX_AREA_PER_RADIUS_SQUARED};
use crate::graph::models::{HeightReference, NodeId, ResolvedNodeProfile};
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
#[derive(Clone)]
pub struct CoverageRequest {
    /// Transmitters to compute. Empty means every enabled node in the session.
    pub transmitters: Vec<CoverageTransmitter>,
    /// Cell size in metres. The dominant cost, along with range.
    pub resolution_m: f64,
    /// How far from each node to evaluate, in metres.
    pub range_m: f64,
    /// Angular step for the radial sweep, in degrees.
    pub angular_resolution_deg: f64,
    /// TX coverage asks where this node can be heard; RX asks where it can hear.
    pub mode: CoverageMode,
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
}

/// The largest area a single run may cover, in square kilometres.
///
/// Cells grow with area over resolution squared, and the run holds them all in
/// memory. This bound is what turns "50 km range at 25 m cells" into an
/// immediate, explained refusal rather than an out-of-memory kill an hour in.
pub const MAX_COVERAGE_AREA_KM2: f64 = 40_000.0;

/// The largest number of cells a single run may produce.
pub const MAX_COVERAGE_CELLS: f64 = 150_000.0;

impl CoverageRequest {
    /// Defaults matching the application's Planning preset.
    pub fn new(receiver: ResolvedNodeProfile) -> Self {
        Self {
            transmitters: Vec::new(),
            resolution_m: 100.0,
            range_m: 8_000.0,
            angular_resolution_deg: 1.0,
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            receiver,
            accept_terrain_budget: false,
            include_cells: false,
        }
    }

    /// Roughly how many cells this run would produce for `node_count` nodes.
    ///
    /// Overlapping footprints merge, so this is an upper bound; it is used to
    /// refuse a request that could not finish, where over-estimating is the safe
    /// direction.
    pub fn estimated_cells(&self, node_count: usize) -> f64 {
        if self.resolution_m <= 0.0 {
            return f64::INFINITY;
        }
        let disc_area = std::f64::consts::PI * self.range_m * self.range_m;
        let cell_area = HEX_AREA_PER_RADIUS_SQUARED * self.resolution_m * self.resolution_m;
        (disc_area / cell_area) * node_count.max(1) as f64
    }

    /// Rejects requests that are out of range or too large to finish (area and cell caps), with an
    /// error naming the knob to change. `node_count` is the number of transmitters that will run.
    pub fn validate(&self, node_count: usize) -> Result<(), String> {
        if node_count == 0 {
            return Err(
                "no enabled nodes to compute coverage for. Add a node, or enable one.".to_string(),
            );
        }
        if !(10.0..=5_000.0).contains(&self.resolution_m) {
            return Err(format!(
                "resolution_m must lie within 10..5000; got {}",
                self.resolution_m
            ));
        }
        if !(500.0..=500_000.0).contains(&self.range_m) {
            return Err(format!(
                "range_m must lie within 500..500000; got {}",
                self.range_m
            ));
        }
        if !(0.1..=30.0).contains(&self.angular_resolution_deg) {
            return Err(format!(
                "angular_resolution_deg must lie within 0.1..30; got {}",
                self.angular_resolution_deg
            ));
        }

        let area_km2 =
            std::f64::consts::PI * (self.range_m / 1000.0).powi(2) * node_count.max(1) as f64;
        if area_km2 > MAX_COVERAGE_AREA_KM2 {
            return Err(format!(
                "this run covers about {area_km2:.0} km^2 across {node_count} node(s), beyond the \
                 {MAX_COVERAGE_AREA_KM2:.0} km^2 limit. Reduce range_m, or compute fewer nodes at \
                 once."
            ));
        }
        let cells = self.estimated_cells(node_count);
        if cells > MAX_COVERAGE_CELLS {
            return Err(format!(
                "this run would produce about {cells:.0} cells, beyond the \
                 {MAX_COVERAGE_CELLS:.0} limit. Raise resolution_m — doubling it cuts the cell \
                 count to about a quarter — or reduce range_m."
            ));
        }
        Ok(())
    }
}

/// Area and population reached at one signal band.
#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct BandCoverage {
    pub band: &'static str,
    pub cells: u64,
    pub area_km2: f64,
    /// People living in those cells, when population data covers the area.
    pub population: Option<f64>,
}

/// What a finished coverage run produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageOutcome {
    /// Exact immutable run inputs; retained artifacts consume this instead of live settings.
    #[serde(skip)]
    pub frozen_provenance: Option<super::coverage_archive::CoverageProvenance>,
    pub nodes_computed: usize,
    pub resolution_m: f64,
    pub range_m: f64,
    /// Cells reaching at least the marginal threshold.
    pub covered_cells: u64,
    pub covered_area_km2: f64,
    /// Total population in covered cells, when population data was available.
    pub covered_population: Option<f64>,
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

/// Cell count and centre points per band, accumulated while walking the cells.
/// The centres are kept so population can be summed per band afterwards.
type BandTally = std::collections::HashMap<&'static str, (u64, Vec<(f64, f64)>)>;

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
    request.validate(nodes.len())?;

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
    let land_cover_config = engine.land_cover_config();
    let propagation = engine.propagation();
    let provenance = super::coverage_archive::CoverageProvenance::from_models(
        session,
        request,
        &propagation,
        &engine.terrain().config(),
        &land_cover_config,
    )?;

    let run = CoverageRun {
        shared_surface_context: Default::default(),
        nodes: nodes.clone(),
        is_preview: false,
        target_nodes: None,
        policy: if request.accept_terrain_budget {
            CoverageRunPolicy::BudgetConfirmed
        } else {
            CoverageRunPolicy::Normal
        },
        test_node: request.receiver.clone(),
        mode: request.mode,
        merge_mode: request.merge_mode,
        algorithm: crate::jobs::CoverageAlgorithm::RadialSweep,
        frequency_mhz: session.mesh.frequency_mhz,
        snr_threshold: snr_marginal,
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
        cancel_flag: context.cancel_flag(),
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
    loop {
        // The timeout exists only so cancellation is noticed while the run is silent.
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(update) => {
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
                    finished = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if context.is_cancelled() {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    // Drop first: the channel is bounded, so a worker blocked on `send` after a cancel only
    // unblocks (and lets `join` return) once the receiving end is gone.
    drop(receiver);
    let _ = worker.join();

    if let Ok(held) = budget_exceeded.lock()
        && let Some(message) = held.as_ref()
    {
        return Err(message.clone());
    }
    if context.is_cancelled() {
        return Err("cancelled".to_string());
    }
    if !finished && cells.is_empty() {
        return Err(
            "the coverage run produced nothing; terrain for this area may be unavailable"
                .to_string(),
        );
    }

    let mut outcome = summarize(
        engine,
        request,
        &nodes,
        &cells,
        snr_good,
        snr_fair,
        snr_marginal,
    );
    if engine.terrain().configuration_revision() != terrain_revision {
        return Err("Terrain settings changed during coverage calculation; the obsolete result was not retained.".into());
    }
    outcome.frozen_provenance = Some(provenance.finish_run(engine, outcome.bounds)?);
    Ok((outcome, cells))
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
            .filter(|node| node.enabled)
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
    engine: &Engine,
    request: &CoverageRequest,
    nodes: &[ResolvedNodeProfile],
    cells: &[HexCell],
    snr_good: f64,
    snr_fair: f64,
    snr_marginal: f64,
) -> CoverageOutcome {
    // A hexagonal cell of "radius" r covers 2.598 r^2, not r^2; using the square
    // figure would overstate every area by a third.
    let cell_area_km2 = HEX_AREA_PER_RADIUS_SQUARED * (request.resolution_m / 1000.0).powi(2);

    let mut by_band: BandTally = std::collections::HashMap::new();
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

        let band = signal_band(cell.snr_db, snr_good, snr_fair, snr_marginal);
        let entry = by_band.entry(band.label()).or_default();
        entry.0 += 1;
        entry.1.push((lat, lon));

        if request.include_cells {
            reported.push(CoverageCell {
                lat,
                lon,
                fade_margin_db: cell.snr_db,
                band: band.label(),
            });
        }
    }

    // Population is summed per band from the cell centres, scaled to the cell
    // size so a coarse grid does not under-count.
    let bands: Vec<BandCoverage> = SignalBand::ALL
        .iter()
        .map(|band| {
            let (count, centers) = by_band.remove(band.label()).unwrap_or_default();
            BandCoverage {
                band: band.label(),
                cells: count,
                area_km2: count as f64 * cell_area_km2,
                population: (!centers.is_empty()).then(|| {
                    engine
                        .population()
                        .sum_population_from_centers_with_resolution(&centers, request.resolution_m)
                }),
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
    let covered_population: Option<f64> = covered
        .iter()
        .filter_map(|band| band.population)
        .fold(None, |total, value| Some(total.unwrap_or(0.0) + value));

    let summary = if covered_cells == 0 {
        format!(
            "No cell reached usable coverage from {} node(s) at {:.0} m resolution.",
            nodes.len(),
            request.resolution_m
        )
    } else {
        let people = covered_population
            .map(|population| format!(", reaching about {population:.0} people"))
            .unwrap_or_default();
        format!(
            "{} node(s) cover {covered_area_km2:.1} km^2{people}{}.",
            nodes.len(),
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

    CoverageOutcome {
        frozen_provenance: None,
        nodes_computed: nodes.len(),
        resolution_m: request.resolution_m,
        range_m: request.range_m,
        covered_cells,
        covered_area_km2,
        covered_population,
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
            format!(
                "{:.0} m cells evaluated out to {:.1} km from each node",
                request.resolution_m,
                request.range_m / 1000.0
            ),
            format!(
                "coverage counted as good above {snr_good:.0} dB, fair above {snr_fair:.0} dB and \
                 marginal above {snr_marginal:.0} dB of fade margin; anything at or below \
                 {snr_marginal:.0} dB is not counted as covered"
            ),
            format!(
                "receiver assumed to be {:.0} dBm, {:.0} dBi at {:.1} m {}",
                request.receiver.tx_power_dbm,
                request.receiver.antenna_gain_dbi,
                request.receiver.antenna_height_agl,
                request.receiver.antenna_height_reference.suffix()
            ),
            "areas are hexagonal cell counts multiplied by cell area, so they overstate a ragged \
             edge by up to one cell all round"
                .to_string(),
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
        CoverageRequest::new(receiver()).validate(1).unwrap();
    }

    #[test]
    fn a_run_with_no_nodes_says_so_rather_than_returning_an_empty_map() {
        let error = CoverageRequest::new(receiver()).validate(0).unwrap_err();
        assert!(error.contains("no enabled nodes"), "{error}");
    }

    #[test]
    fn a_fine_grid_over_a_long_range_is_refused_with_the_arithmetic() {
        let mut request = CoverageRequest::new(receiver());
        request.resolution_m = 25.0;
        request.range_m = 50_000.0;
        let error = request.validate(1).unwrap_err();
        assert!(error.contains("cells") || error.contains("km^2"), "{error}");
        assert!(
            error.contains("resolution_m") || error.contains("range_m"),
            "{error}"
        );
    }

    #[test]
    fn too_many_nodes_at_once_is_refused_on_area() {
        let mut request = CoverageRequest::new(receiver());
        request.range_m = 40_000.0;
        let error = request.validate(40).unwrap_err();
        assert!(error.contains("km^2"), "{error}");
    }

    #[test]
    fn out_of_range_settings_are_refused() {
        let mut fine = CoverageRequest::new(receiver());
        fine.resolution_m = 1.0;
        assert!(fine.validate(1).is_err());

        let mut far = CoverageRequest::new(receiver());
        far.range_m = 900_000.0;
        assert!(far.validate(1).is_err());

        let mut sweep = CoverageRequest::new(receiver());
        sweep.angular_resolution_deg = 90.0;
        assert!(sweep.validate(1).is_err());
    }

    #[test]
    fn doubling_the_resolution_quarters_the_cell_estimate() {
        let coarse = CoverageRequest::new(receiver());
        let mut fine = coarse.clone();
        fine.resolution_m = coarse.resolution_m / 2.0;
        let ratio = fine.estimated_cells(1) / coarse.estimated_cells(1);
        assert!((3.9..4.1).contains(&ratio), "ratio was {ratio}");
    }

    #[test]
    fn the_cell_estimate_scales_with_the_node_count() {
        let request = CoverageRequest::new(receiver());
        let one = request.estimated_cells(1);
        let four = request.estimated_cells(4);
        assert!((four / one - 4.0).abs() < 1e-9, "{one} vs {four}");
    }

    #[test]
    fn a_zero_resolution_cannot_slip_through_as_a_finite_estimate() {
        let mut request = CoverageRequest::new(receiver());
        request.resolution_m = 0.0;
        assert!(request.estimated_cells(1).is_infinite());
        assert!(request.validate(1).is_err());
    }
}
