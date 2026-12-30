//! Searching an area for places worth putting a radio.
//!
//! The Site Finder scores a grid of candidate cells by how much usable coverage
//! a transmitter there would produce, optionally weighted by the population it
//! would reach and by whether the ground is already served. It is the operation
//! behind "where should we put a node", and the slowest thing in this surface:
//! every cell needs a terrain profile in every direction, so a scan over
//! unfamiliar ground downloads heavily before it computes anything.
//!
//! It is therefore always a job. See [`super::jobs`].

use super::engine::Engine;
use super::jobs::JobContext;
use super::session::Bounds;
use crate::engine::site_finder::{
    ExistingCoverageSource, ExistingCoverageThreshold, SiteNoiseModel, SiteSampleMode,
    run_site_finder,
};
use crate::jobs::{SiteFinderResult, SiteFinderUpdate};
use std::sync::mpsc;
use std::time::Duration;

/// How a site scan should be run.
#[derive(Clone)]
pub struct SiteSearch {
    pub placement: crate::engine::site_finder::constraints::PlacementInput,
    pub target_points: Option<crate::engine::site_assumptions::TargetPointsAssumptions>,
    pub radio: crate::engine::site_assumptions::SiteFinderRadioAssumptions,
    /// Frozen session noise settings; an unbound scan uses the legacy defaults.
    pub ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig,
    pub bounds: Bounds,
    /// Spacing between candidate cells, in metres. The dominant cost: halving it
    /// roughly quadruples the work.
    pub resolution_m: f64,
    /// How far from each candidate coverage is evaluated, in metres.
    pub range_m: f64,
    pub frequency_mhz: f64,
    /// Fade-margin thresholds, in dB, that define good, fair and marginal
    /// coverage. A cell's score is built from how much of each it produces.
    pub snr_good_db: f64,
    pub snr_fair_db: f64,
    pub snr_marginal_db: f64,
    /// Where within a cell the candidate transmitter is assumed to stand.
    pub sample_mode: SiteSampleMode,
    /// Whether land-cover clutter obstructs the predictions.
    pub use_land_cover_clutter: bool,
    /// Weight population into the score, so a site covering people ranks above
    /// one covering empty ground.
    pub grade_by_population: bool,
    /// Model each candidate's own noise environment rather than assuming a
    /// quiet receiver.
    pub factor_in_noise: bool,
    /// How much value open water is worth, 0 to 1. Water carries signal well but
    /// nobody lives on it.
    pub water_weight: f64,
    /// Ignore ground the existing network already serves, so sites rank by the
    /// coverage they would *add*.
    pub existing_coverage: Option<ExistingCoverageSource>,
    /// Use the GPU where the propagation model allows it.
    pub use_gpu: bool,
    /// How many results to keep. A scan produces one per cell, which for a wide
    /// area is hundreds of thousands, so the reply is the best few.
    pub keep_best: usize,
}

impl SiteSearch {
    /// Sensible defaults for an area, which a caller then narrows.
    pub fn new(bounds: Bounds, frequency_mhz: f64) -> Self {
        Self {
            placement: Default::default(),
            target_points: None,
            radio: Default::default(),
            ambient_noise: Default::default(),
            bounds,
            resolution_m: 100.0,
            range_m: 8_000.0,
            frequency_mhz,
            snr_good_db: 20.0,
            snr_fair_db: 10.0,
            snr_marginal_db: 0.0,
            sample_mode: SiteSampleMode::HexHighest,
            use_land_cover_clutter: true,
            grade_by_population: false,
            factor_in_noise: false,
            water_weight: 0.0,
            existing_coverage: None,
            use_gpu: false,
            keep_best: 15,
        }
    }

    /// Rejects a scan that cannot produce a useful answer, or that would run for
    /// an unreasonable time.
    ///
    /// The cell-count ceiling matters most: a caller that asks for 10 m cells
    /// over a county has asked for weeks of work, and failing immediately with
    /// the number is far better than appearing to hang.
    pub fn validate(&self) -> Result<(), String> {
        self.bounds.validate()?;
        self.radio.validate()?;
        if let Some(targets) = &self.target_points {
            targets.validate()?;
            if self.use_gpu || self.grade_by_population || self.existing_coverage.is_some() {
                return Err("Target points require Full quality CPU evaluation and cannot use population scoring or exclude existing area coverage.".into());
            }
        }
        if let Some(atmospheric) = &self.ambient_noise.atmospheric {
            atmospheric.validate()?;
        }
        if !(10.0..=5_000.0).contains(&self.resolution_m) {
            return Err(format!(
                "resolution_m must lie within 10..5000; got {}",
                self.resolution_m
            ));
        }
        if !(500.0..=100_000.0).contains(&self.range_m) {
            return Err(format!(
                "range_m must lie within 500..100000; got {}",
                self.range_m
            ));
        }
        if self.frequency_mhz <= 0.0 || !self.frequency_mhz.is_finite() {
            return Err("frequency_mhz must be a positive number".to_string());
        }
        if !(self.snr_good_db > self.snr_fair_db && self.snr_fair_db > self.snr_marginal_db) {
            return Err(format!(
                "the coverage thresholds must decrease: good ({}) above fair ({}) above marginal \
                 ({})",
                self.snr_good_db, self.snr_fair_db, self.snr_marginal_db
            ));
        }
        if !(0.0..=1.0).contains(&self.water_weight) {
            return Err(format!(
                "water_weight must lie within 0..1; got {}",
                self.water_weight
            ));
        }

        // screen_centers admits the actual deduplicated inventory and
        // checks the target path budget before preparing any terrain.
        if self.placement.settings().hosts.is_some() {
            return Ok(());
        }
        let cells = self.estimated_cells();
        if cells > MAX_SCAN_CELLS {
            return Err(format!(
                "this scan would evaluate about {cells} candidate cells, beyond the {MAX_SCAN_CELLS} \
                 limit. Narrow the area or raise resolution_m — doubling resolution_m cuts the \
                 work to about a quarter."
            ));
        }
        if let Some(targets) = &self.target_points {
            let directions =
                u64::from(targets.direction.downlink()) + u64::from(targets.direction.uplink());
            let paths = cells
                .saturating_mul(targets.targets.len() as u64)
                .saturating_mul(directions);
            if paths > MAX_SCAN_CELLS {
                return Err(format!(
                    "this scan would evaluate {paths} directional target paths, beyond the \
                     {MAX_SCAN_CELLS} limit. Narrow the area, raise resolution_m, or choose fewer targets."
                ));
            }
        }
        Ok(())
    }

    /// Candidate cells before water, terrain and other eligibility filters.
    pub fn estimated_cells(&self) -> u64 {
        if let Some(count) = self
            .placement
            .estimated_hosts(self.bounds.as_engine_tuple())
        {
            return count;
        }
        crate::engine::site_finder::count_scan_points(
            self.bounds.as_engine_tuple(),
            self.resolution_m,
        )
    }
}

/// Builds an existing-coverage filter from a retained coverage result.
///
/// This is what turns "find a good site" into "find a site that adds something".
/// Without it a scan ranks candidates by the coverage they produce in total, so on
/// a network that already serves a town the winner is a hill over that town — true,
/// and useless.
///
/// `threshold` decides how well-served counts as served. The cutoff comes from the
/// band thresholds of the run that produced the cells, not from the scan's own, so
/// "fair or better" means what it meant when the coverage was computed.
pub fn exclude_existing(
    artifact: &super::artifacts::CoverageArtifact,
    threshold: ExistingCoverageThreshold,
) -> ExistingCoverageSource {
    ExistingCoverageSource {
        points: std::sync::Arc::new(artifact.margin_points()),
        // The filter bins points on this grid, so a coarser value than the run's
        // own would merge distinct cells and over-report what is served.
        resolution_m: artifact.resolution_m.max(10.0),
        cutoff_db: threshold.cutoff_db(artifact.snr_good, artifact.snr_fair, artifact.snr_marginal),
    }
}

/// Parses the "already served at" choice a caller names.
pub fn parse_served_threshold(value: &str) -> Result<ExistingCoverageThreshold, String> {
    match value.trim().to_ascii_lowercase().as_str() {
        "marginal" => Ok(ExistingCoverageThreshold::Marginal),
        "fair" => Ok(ExistingCoverageThreshold::Fair),
        "good" => Ok(ExistingCoverageThreshold::Good),
        other => Err(format!(
            "unknown threshold {other:?}; expected marginal, fair or good"
        )),
    }
}

/// The most candidate cells a single scan may evaluate.
///
/// Chosen so a scan stays within roughly an hour on a normal machine. The
/// desktop application lets a user watch a longer scan and stop it; a headless
/// caller cannot see progress the same way, so the limit is firmer here.
pub const MAX_SCAN_CELLS: u64 = 400_000;

/// One candidate site.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SiteCandidate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_points: Option<crate::jobs::TargetPointsCalculation>,
    pub evaluated_origin: Option<crate::engine::site_assumptions::EvaluatedSiteOrigin>,
    pub rank: usize,
    pub lat: f64,
    pub lon: f64,
    /// Composite score. Comparable only within one scan: it depends on the
    /// thresholds and weights used, so it is not an absolute quality measure.
    pub score: f32,
    /// Cells reaching good, fair and marginal coverage from this site.
    pub cells_good: u32,
    pub cells_fair: u32,
    pub cells_marginal: u32,
    pub cells_none: u32,
    pub cells_unavailable: u32,
    /// Share of the evaluated area reaching at least marginal coverage.
    pub covered_fraction: f64,
    pub resolution_m: f64,
}

/// What a finished scan produced.
#[derive(Clone, Debug, serde::Serialize)]
pub struct SiteSearchOutcome {
    pub scan_assumptions: Option<crate::engine::site_assumptions::SiteScanAssumptions>,
    pub bounds: Bounds,
    /// How many distinct places the scan scored, before the list was cut to
    /// `keep_best`.
    pub distinct_candidates: usize,
    pub resolution_m: f64,
    pub range_m: f64,
    pub frequency_mhz: f64,
    pub cells_evaluated: usize,
    /// Best candidates, highest score first.
    pub candidates: Vec<SiteCandidate>,
    /// The assumptions the scan ran under, so the ranking is never read without
    /// them.
    pub assumptions: Vec<String>,
    /// Set when the scan was stopped early; the candidates are from the part
    /// that completed.
    pub stopped_early: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_reason: Option<SiteSearchFailure>,
    pub summary: String,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct SiteSearchFailure {
    pub phase: String,
    pub message: String,
}

/// Runs a site scan to completion, streaming progress into `context`.
///
/// Called from inside a job: this blocks until the scan finishes or is
/// cancelled.
pub fn run_search(
    engine: &Engine,
    search: &SiteSearch,
    context: &JobContext,
) -> Result<SiteSearchOutcome, String> {
    run_search_saving(engine, search, context, None)
}

/// As [`run_search`], also writing every scored cell to `results_path` in the desktop's Site
/// Finder results format, which [`crate::site_export::load_results_json`] reads back.
pub fn run_search_saving(
    engine: &Engine,
    search: &SiteSearch,
    context: &JobContext,
    results_path: Option<&std::path::Path>,
) -> Result<SiteSearchOutcome, String> {
    search.validate()?;
    let propagation = engine.propagation();
    let land_cover = engine.land_cover_config_forced_on();
    let ambient_noise = search.ambient_noise.clone();

    let noise_model = if search.factor_in_noise {
        Some(SiteNoiseModel::new(
            engine.land_cover().clone(),
            Some(engine.population().clone()),
            ambient_noise.clone(),
            Default::default(),
        ))
    } else {
        None
    };
    let population = search
        .grade_by_population
        .then(|| engine.population().clone());
    let gpu = search.use_gpu.then(|| engine.gpu().cloned()).flatten();

    let (sender, receiver) = mpsc::channel::<SiteFinderUpdate>();
    let bounds = search.bounds;
    let water_bounds = crate::engine::site_finder::water_footprint_bounds(
        crate::engine::terrain::RasterBounds {
            west: bounds.min_lon,
            south: bounds.min_lat,
            east: bounds.max_lon,
            north: bounds.max_lat,
        },
        search.resolution_m,
    );
    context.set_phase("reading cached regional water");
    let water = crate::water_vector::WaterVectorSnapshot::from_cached_bounds(
        engine.cache_root(),
        water_bounds,
        || context.is_cancelled(),
    );
    if context.is_cancelled() {
        return Err("cancelled".into());
    }
    context.set_phase("preparing terrain");

    // `run_site_finder` spawns its own thread and streams back over the channel,
    // so this returns immediately and the draining loop below does the waiting.
    run_site_finder(
        search.bounds.as_engine_tuple(),
        // The worker selects the in-bounds host points or generates the grid.
        None,
        search.resolution_m,
        search.range_m,
        search.frequency_mhz,
        search.snr_good_db,
        search.snr_fair_db,
        search.snr_marginal_db,
        engine.terrain().clone(),
        gpu,
        sender,
        context.cancel_flag(),
        context.version(),
        search.existing_coverage.clone(),
        engine.land_cover().clone(),
        // Forced on: clutter heights read as zero from a disabled config, and
        // whether clutter applies is the separate flag below.
        land_cover.clone(),
        search.use_land_cover_clutter,
        search.sample_mode,
        population,
        noise_model,
        search.water_weight,
        // Coastline attenuation is off (and so its falloff distance, 5 km, is inert).
        false,
        5_000.0,
        context.wake(),
        // No shared execution pool: the scan uses its own threads.
        None,
        search.radio.clone(),
        propagation.clone(),
        Some(crate::engine::site_assumptions::SiteScanAssumptions {
            version: 1,
            radio: search.radio.clone(),
            propagation,
            land_cover,
            ambient_noise,
            terrain_sources: serde_json::to_value(engine.terrain().config())
                .unwrap_or(serde_json::Value::Null),
            population_sources: engine.population().sources(),
            bounds: search.bounds.as_engine_tuple(),
            frequency_mhz: search.frequency_mhz,
            range_m: search.range_m,
            resolution_m: search.resolution_m,
            thresholds_db: [
                search.snr_good_db,
                search.snr_fair_db,
                search.snr_marginal_db,
            ],
            sampling: search.sample_mode,
            use_land_cover_clutter: search.use_land_cover_clutter,
            grade_by_population: search.grade_by_population,
            target_points: search.target_points.clone(),
            factor_in_noise: search.factor_in_noise,
            exclude_fully_water: true,
            placement: None, water_source_identity: None,
            water_weight: search.water_weight,
            coastline_attenuation: false,
            coastline_falloff_m: 5000.0,
            backend: if search.use_gpu { "gpu" } else { "cpu" }.into(),
            coverage_exclusion: None,
            coverage_cutoff_db: None,
            cluster_jealousy: 0.0,
            cluster_radius: 0,
            refinement_depth: 0,
            data_availability: "Available configured terrain and land-cover sources; virtual sampled origins, not surveyed elevations.".into(),
        }),
        Some(crate::engine::site_finder::SiteScanPublication::headless_with_cached_water(water).with_placement(search.placement.clone())),
    );

    collect_search_results(search, context, receiver, results_path)
}

/// Drains scan updates on the job thread until the scan finishes, fails, or is cancelled.
///
/// A scan that fails or is cancelled after producing results still yields an outcome (with
/// `failure_reason` or `stopped_early` set); only an empty result is an `Err`. The 500 ms
/// receive timeout bounds how long a cancellation goes unnoticed while the scan is quiet.
fn collect_search_results(
    search: &SiteSearch,
    context: &JobContext,
    receiver: mpsc::Receiver<SiteFinderUpdate>,
    results_path: Option<&std::path::Path>,
) -> Result<SiteSearchOutcome, String> {
    let mut results: Vec<SiteFinderResult> = Vec::new();
    let mut cells_evaluated = 0usize;
    let mut finished = false;
    let mut scan_assumptions = None;
    let mut failure_reason = None;
    loop {
        match receiver.recv_timeout(Duration::from_millis(500)) {
            Ok(update) => {
                if !update.results.is_empty() && !update.is_finished {
                    results.extend(update.results.iter().cloned());
                }
                // Intermediate updates carry only new results (appended above); the final
                // update carries the authoritative list, which replaces the accumulation.
                if update.evaluated_cells > 0 {
                    cells_evaluated = update.evaluated_cells;
                    context.set_progress(
                        update.evaluated_cells as u64,
                        (update.total_cells > 0).then_some(update.total_cells as u64),
                    );
                }
                if update.assumptions.is_some() {
                    scan_assumptions = update.assumptions.clone();
                }
                if update.is_finished
                    && (update.snapshot.is_some()
                        || !update.results.is_empty()
                        || !matches!(update.phase, Some(crate::jobs::SiteFinderPhase::Failed(_))))
                {
                    // Consume the terminal partials before examining failure.
                    results = update
                        .snapshot
                        .as_ref()
                        .map_or_else(|| update.results.clone(), |snapshot| snapshot.to_vec());
                }
                match update.phase {
                    Some(crate::jobs::SiteFinderPhase::LocatingCandidates) => {
                        context.set_phase("locating eligible candidates");
                    }
                    Some(crate::jobs::SiteFinderPhase::WaitingForTerrain(estimate)) => {
                        context.set_phase(format!(
                            "downloading terrain: {}",
                            estimate.site_finder_message()
                        ));
                    }
                    Some(crate::jobs::SiteFinderPhase::Evaluating(_)) => {
                        context.set_phase("evaluating candidate sites");
                    }
                    Some(crate::jobs::SiteFinderPhase::Failed(error)) => {
                        if results.is_empty() {
                            return Err(error);
                        }
                        failure_reason = Some(SiteSearchFailure {
                            phase: "site_finder".into(),
                            message: error,
                        });
                        break;
                    }
                    None => {}
                }
                if update.is_finished {
                    scan_assumptions = update.assumptions.or(scan_assumptions);
                    finished = true;
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if context.is_cancelled() {
                    break;
                }
            }
            // The scan thread dropped its sender: it either finished without a
            // final message or gave up after cancellation.
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    let stopped_early = !finished || context.is_cancelled();
    if stopped_early && search.placement.settings().active() {
        return Err("Constrained scan stopped before completion. No placements published.".into());
    }
    if stopped_early && results.is_empty() {
        return Err(if context.is_cancelled() {
            "cancelled".to_string()
        } else {
            "the scan produced no candidates before stopping; the area may have no terrain data"
                .to_string()
        });
    }

    let saved_assumptions = results_path.and(scan_assumptions.clone());
    let mut outcome = build_search_outcome(
        search,
        &results,
        cells_evaluated,
        scan_assumptions,
        stopped_early,
    );
    if let Some(path) = results_path {
        crate::site_export::SiteFinderExport {
            schema_version: Default::default(),
            extensions: Default::default(),
            version: 2,
            resolution_m: search.resolution_m,
            results: std::sync::Arc::new(results.into()),
            overlay_results: Default::default(),
            assumptions: saved_assumptions,
            display_suppression: None,
        }
        // A canceled scan still saves the part it completed.
        .save_cancellable(path, &crate::export_job::ExportControl::default())?;
    }
    outcome.failure_reason = failure_reason;
    Ok(outcome)
}

/// Ranks and trims the raw results into the caller-facing outcome.
///
/// `covered_fraction` counts good, fair and marginal cells over all cells including
/// unavailable ones, so offline gaps lower it rather than being ignored.
fn build_search_outcome(
    search: &SiteSearch,
    results: &[SiteFinderResult],
    cells_evaluated: usize,
    scan_assumptions: Option<crate::engine::site_assumptions::SiteScanAssumptions>,
    stopped_early: bool,
) -> SiteSearchOutcome {
    let (distinct_candidates, results) = select_candidates(results, search.keep_best);
    let candidates: Vec<SiteCandidate> = results
        .iter()
        .enumerate()
        .map(|(index, result)| {
            let total = (result.count_good
                + result.count_fair
                + result.count_marg
                + result.count_none
                + result.count_unavailable)
                .max(1) as f64;
            let covered = (result.count_good + result.count_fair + result.count_marg) as f64;
            SiteCandidate {
                target_points: result.target_points.clone(),
                evaluated_origin: result.evaluated_origin,
                rank: index + 1,
                lat: result.lat,
                lon: result.lon,
                score: result.score,
                cells_good: result.count_good,
                cells_fair: result.count_fair,
                cells_marginal: result.count_marg,
                cells_none: result.count_none,
                cells_unavailable: result.count_unavailable,
                covered_fraction: covered / total,
                resolution_m: result.resolution_m,
            }
        })
        .collect();

    let mut summary = match candidates.first() {
        Some(best) if search.target_points.is_some() => format!(
            "Best candidate is {:.5}, {:.5}, with usable margins to {:.0}% of targets{}.",
            best.lat,
            best.lon,
            best.covered_fraction * 100.0,
            if stopped_early {
                " (from a scan that stopped early)"
            } else {
                ""
            },
        ),
        Some(best) => format!(
            "Best candidate is {:.5}, {:.5}, reaching usable coverage over {:.0}% of the area \
             evaluated around it{}.",
            best.lat,
            best.lon,
            best.covered_fraction * 100.0,
            if stopped_early {
                " (from a scan that stopped early)"
            } else {
                ""
            }
        ),
        None => "The scan finished without finding any candidate worth reporting.".to_string(),
    };

    let mut assumptions = describe_assumptions(search);
    if let Some(report) = scan_assumptions.as_ref().and_then(|s| s.placement.as_ref()) {
        summary.push(' ');
        summary.push_str(&report.summary());
        if report.settings.hosts.is_some() {
            assumptions.push(format!("{} passed placement screening", report.accepted));
        }
    }
    SiteSearchOutcome {
        scan_assumptions,
        bounds: search.bounds,
        distinct_candidates,
        resolution_m: search.resolution_m,
        range_m: search.range_m,
        frequency_mhz: search.frequency_mhz,
        cells_evaluated,
        candidates,
        assumptions,
        stopped_early,
        failure_reason: None,
        summary,
    }
}

/// Refinement can report a place repeatedly. Keep its highest score, with the
/// earliest arrival winning an exact total-order tie, then rank only the reply.
fn select_candidates(
    results: &[SiteFinderResult],
    keep_best: usize,
) -> (usize, Vec<&SiteFinderResult>) {
    let mut best_by_place: std::collections::HashMap<(i64, i64), usize> =
        std::collections::HashMap::new();
    for (arrival, result) in results.iter().enumerate() {
        #[cfg(test)]
        selection_tests::record_row();
        // Places are keyed on coordinates rounded to 1e-6 degrees (about 0.1 m), preserving
        // the existing rounding and saturating float-to-integer cast.
        let key = (
            (result.lat * 1e6).round() as i64,
            (result.lon * 1e6).round() as i64,
        );
        best_by_place
            .entry(key)
            .and_modify(|best| {
                #[cfg(test)]
                selection_tests::record_comparison();
                if result.score.total_cmp(&results[*best].score).is_gt() {
                    *best = arrival;
                }
            })
            .or_insert(arrival);
    }
    let distinct_candidates = best_by_place.len();
    let mut selected: Vec<_> = best_by_place.into_values().collect();
    // Arrival ordinal makes this a strict total order even for equal scores,
    // so HashMap iteration and unstable selection cannot change stable-sort ties.
    let compare = |left: &usize, right: &usize| {
        #[cfg(test)]
        selection_tests::record_comparison();
        results[*right]
            .score
            .total_cmp(&results[*left].score)
            .then_with(|| left.cmp(right))
    };
    // Always keep at least one and never more than 200, whatever the caller asked for.
    // Partition first so only the survivors pay for the full sort.
    let keep = keep_best.clamp(1, 200);
    if selected.len() > keep {
        #[cfg(test)]
        selection_tests::record_partition(selected.len());
        selected.select_nth_unstable_by(keep, compare);
        selected.truncate(keep);
    }
    #[cfg(test)]
    selection_tests::record_sort(selected.len());
    selected.sort_unstable_by(compare);
    (
        distinct_candidates,
        selected.into_iter().map(|index| &results[index]).collect(),
    )
}

/// States what the ranking assumed, so a caller cannot report a winner without
/// the conditions that made it one.
fn describe_assumptions(search: &SiteSearch) -> Vec<String> {
    let hosts = search.placement.settings().hosts.is_some();
    let workload = if let Some(targets) = &search.target_points {
        let spacing = if hosts {
            String::new()
        } else {
            format!(", with {:.0} m spacing", search.resolution_m)
        };
        format!(
            "{} direct paths to {} targets per candidate{spacing} at {:.3} MHz",
            targets.direction.label(),
            targets.targets.len(),
            search.frequency_mhz
        )
    } else if hosts {
        format!(
            "each candidate evaluated out to {:.1} km at {:.3} MHz",
            search.range_m / 1000.0,
            search.frequency_mhz
        )
    } else {
        format!(
            "candidate sites spaced {:.0} m apart, each evaluated out to {:.1} km at {:.3} MHz",
            search.resolution_m,
            search.range_m / 1000.0,
            search.frequency_mhz
        )
    };
    let mut assumptions = vec![
        workload,
        format!(
            "coverage counted as good above {:.0} dB, fair above {:.0} dB, marginal above {:.0} dB \
             of fade margin",
            search.snr_good_db, search.snr_fair_db, search.snr_marginal_db
        ),
        format!(
            "candidate radio placed at the {}",
            search.sample_mode.label()
        ),
    ];
    if hosts {
        assumptions.push("candidate locations from exact willing host points inside the search bounds, refinement disabled".into());
    }
    assumptions.push(if search.use_land_cover_clutter {
        "land-cover clutter obstructs the predictions".to_string()
    } else {
        "land-cover clutter ignored, so predictions are optimistic in forest and built-up areas"
            .to_string()
    });
    if search.grade_by_population {
        assumptions.push("scores weighted by the population each site would reach".to_string());
    }
    if search.factor_in_noise {
        assumptions.push("each site's own noise environment modelled".to_string());
    }
    if search.existing_coverage.is_some() {
        assumptions.push(
            "ground the existing network already serves was excluded, so scores reflect coverage \
             added rather than total coverage"
                .to_string(),
        );
    }
    if search.target_points.is_none() && search.water_weight > 0.0 {
        assumptions.push(format!(
            "open water counted at {:.0}% of the value of land",
            search.water_weight * 100.0
        ));
    }
    assumptions
}

#[cfg(test)]
#[path = "sites_selection_tests.rs"]
mod selection_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn search() -> SiteSearch {
        SiteSearch::new(Bounds::around(47.669, -122.384, 4_000.0), 915.0)
    }

    #[test]
    fn a_reasonable_search_validates() {
        search().validate().unwrap();
    }

    #[test]
    fn an_absurdly_fine_scan_is_refused_with_the_cell_count_and_advice() {
        let mut wide = SiteSearch::new(Bounds::around(47.669, -122.384, 100_000.0), 915.0);
        wide.resolution_m = 10.0;
        let error = wide.validate().unwrap_err();
        assert!(error.contains("candidate cells"), "{error}");
        assert!(error.contains("resolution_m"), "{error}");
    }

    #[test]
    fn an_out_of_range_resolution_is_refused() {
        let mut too_fine = search();
        too_fine.resolution_m = 1.0;
        assert!(too_fine.validate().is_err());

        let mut too_coarse = search();
        too_coarse.resolution_m = 50_000.0;
        assert!(too_coarse.validate().is_err());
    }

    #[test]
    fn thresholds_that_do_not_decrease_are_refused() {
        let mut inverted = search();
        inverted.snr_good_db = 0.0;
        inverted.snr_marginal_db = 20.0;
        let error = inverted.validate().unwrap_err();
        assert!(error.contains("decrease"), "{error}");
    }

    #[test]
    fn an_out_of_range_water_weight_is_refused() {
        let mut search = search();
        search.water_weight = 3.0;
        assert!(search.validate().is_err());
    }

    #[test]
    fn the_estimate_matches_candidate_grid_at_high_latitude() {
        let mut search = search();
        search.bounds = Bounds {
            min_lat: 79.5,
            max_lat: 80.5,
            min_lon: 0.0,
            max_lon: 1.0,
        };
        search.resolution_m = 75.0;
        assert_eq!(search.estimated_cells(), 599_334);
        assert!(search.validate().is_err());
    }

    #[test]
    fn two_way_admission_budgets_every_direction_to_every_target() {
        use crate::engine::site_assumptions::{
            ResolvedSiteTarget, SiteTargetDirection, TargetPointsAssumptions, TargetScoringMode,
        };
        let mut search = search();
        search.resolution_m = 65.0;
        search.target_points = Some(TargetPointsAssumptions {
            mode: TargetScoringMode::Balanced,
            direction: SiteTargetDirection::Downlink,
            min_fade_margin_db: None,
            targets: (0..64)
                .map(|index| {
                    ResolvedSiteTarget::point(
                        format!("Point {index}"),
                        47.62,
                        -122.0 + f64::from(index) / 1000.0,
                        &search.radio.receiver,
                    )
                })
                .collect(),
        });
        assert!(search.validate().is_ok());
        search.target_points.as_mut().unwrap().direction = SiteTargetDirection::TwoWay;
        assert!(
            search
                .validate()
                .unwrap_err()
                .contains("directional target paths")
        );
    }

    #[test]
    fn halving_the_resolution_roughly_quadruples_the_cell_count() {
        let coarse = search();
        let mut fine = coarse.clone();
        fine.resolution_m = coarse.resolution_m / 2.0;
        let ratio = fine.estimated_cells() as f64 / coarse.estimated_cells() as f64;
        assert!((3.5..4.5).contains(&ratio), "ratio was {ratio}");
    }

    #[test]
    fn placement_fix2_host_json_reports_accepted_points_without_grid_spacing() {
        use crate::engine::site_assumptions::{
            ResolvedSiteTarget, SiteTargetDirection, TargetPointsAssumptions, TargetScoringMode,
            test_snapshot,
        };
        use crate::engine::site_finder::constraints::*;
        use crate::vector_layers::{VectorFeature, VectorGeometry, VectorOverlay};

        let mut search = search();
        let (lat, lon) = (47.669, -122.384);
        search.placement = PlacementInput::capture(
            &PlacementSettings {
                hosts: Some("hosts".into()),
                ..Default::default()
            },
            &[VectorOverlay {
                id: "hosts".into(),
                features: std::sync::Arc::new(vec![VectorFeature {
                    name: None,
                    geometry: VectorGeometry::Point { lat, lon },
                }]),
                ..Default::default()
            }],
        )
        .unwrap();
        let rules = PlacementRules::compile(&search.placement, &|| false).unwrap();
        let mut report = PlacementReport::new(&search.placement, &rules);
        assert!(report.record(rules.evaluate(&SiteFacts::new(lat, lon, 6.))));
        let targets = TargetPointsAssumptions {
            mode: TargetScoringMode::Balanced,
            direction: SiteTargetDirection::Downlink,
            min_fade_margin_db: None,
            targets: vec![ResolvedSiteTarget::point(
                "Target".into(),
                lat + 0.01,
                lon,
                &search.radio.receiver,
            )],
        };
        for mode in [None, Some(targets)] {
            let mut snapshot = test_snapshot();
            snapshot.placement = Some(report.clone());
            snapshot.target_points = mode.clone();
            search.target_points = mode;
            let outcome = build_search_outcome(&search, &[], 1, Some(snapshot), false);
            let json = serde_json::to_value(outcome).unwrap();
            let notes = json["assumptions"].to_string();
            assert!(notes.contains("exact willing host points"), "{notes}");
            assert!(notes.contains("1 passed placement screening"), "{notes}");
            assert!(notes.contains("refinement disabled"), "{notes}");
            assert!(
                !notes.contains("spaced") && !notes.contains("spacing"),
                "{notes}"
            );
            assert!(notes.contains(search.sample_mode.label()), "{notes}");
        }
    }

    #[test]
    fn the_assumptions_always_state_the_thresholds_and_the_clutter_choice() {
        let described = describe_assumptions(&search());
        assert!(described.iter().any(|line| line.contains("fade margin")));
        assert!(described.iter().any(|line| line.contains("clutter")));
    }

    #[test]
    fn ignoring_clutter_is_called_out_as_optimistic() {
        let mut search = search();
        search.use_land_cover_clutter = false;
        let described = describe_assumptions(&search);
        assert!(
            described.iter().any(|line| line.contains("optimistic")),
            "{described:?}"
        );
    }

    #[test]
    fn excluding_served_ground_is_stated_because_it_changes_what_the_score_means() {
        let mut search = search();
        search.existing_coverage = Some(ExistingCoverageSource {
            points: std::sync::Arc::new(vec![(47.669, -122.384, 12.0)]),
            resolution_m: 100.0,
            cutoff_db: 10.0,
        });
        let described = describe_assumptions(&search);
        assert!(
            described.iter().any(|line| line.contains("added")),
            "{described:?}"
        );
    }

    #[test]
    fn an_inverted_area_is_refused_before_anything_downloads() {
        let mut search = search();
        search.bounds = Bounds {
            min_lat: 48.0,
            min_lon: -122.0,
            max_lat: 47.0,
            max_lon: -121.0,
        };
        assert!(search.validate().is_err());
    }

    #[test]
    fn the_same_place_reported_twice_appears_once() {
        // The scan streams in chunks and can re-report a refined cell, so the
        // accumulator must collapse duplicates rather than rank one place twice.
        let results = vec![
            SiteFinderResult {
                explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                    calculation: None,
                    target_points: None,
                    diversity: None,
                    evaluated_origin: None,
                }),
                lat: 47.669,
                lon: -122.384,
                score: 4624.4,
                base_score: 4624.4,
                count_good: 4160,
                count_fair: 2860,
                count_marg: 3593,
                count_none: 12067,
                count_unavailable: 0,
                resolution_m: 400.0,
            },
            SiteFinderResult {
                explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                    calculation: None,
                    target_points: None,
                    diversity: None,
                    evaluated_origin: None,
                }),
                lat: 47.669,
                lon: -122.384,
                score: 4624.4,
                base_score: 4624.4,
                count_good: 4160,
                count_fair: 2860,
                count_marg: 3593,
                count_none: 12067,
                count_unavailable: 0,
                resolution_m: 400.0,
            },
            SiteFinderResult {
                explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
                    calculation: None,
                    target_points: None,
                    diversity: None,
                    evaluated_origin: None,
                }),
                lat: 47.657,
                lon: -122.347,
                score: 4743.9,
                base_score: 4743.9,
                count_good: 4124,
                count_fair: 3045,
                count_marg: 3694,
                count_none: 11817,
                count_unavailable: 0,
                resolution_m: 400.0,
            },
        ];
        let (distinct, results) = select_candidates(&results, 15);
        assert_eq!(distinct, 2);
        assert_eq!(results.len(), 2);
        // The better score survives at the top.
        assert!((results[0].score - 4743.9).abs() < 0.01);
    }

    #[test]
    fn a_served_threshold_maps_onto_the_runs_own_band_cutoffs() {
        let mut artifact = coverage_artifact();
        artifact.snr_good = 22.0;
        artifact.snr_fair = 11.0;
        artifact.snr_marginal = 1.0;

        // The cutoff comes from the coverage run's thresholds, so "fair or better"
        // means what it meant when the coverage was computed.
        assert_eq!(
            exclude_existing(&artifact, ExistingCoverageThreshold::Fair).cutoff_db,
            11.0
        );
        assert_eq!(
            exclude_existing(&artifact, ExistingCoverageThreshold::Good).cutoff_db,
            22.0
        );
        assert_eq!(
            exclude_existing(&artifact, ExistingCoverageThreshold::Marginal).cutoff_db,
            1.0
        );
    }

    #[test]
    fn the_filter_bins_on_the_runs_own_resolution() {
        let mut artifact = coverage_artifact();
        artifact.resolution_m = 250.0;
        // A coarser grid than the run's own would merge distinct cells and
        // over-report what is already served.
        assert_eq!(
            exclude_existing(&artifact, ExistingCoverageThreshold::Fair).resolution_m,
            250.0
        );
    }

    #[test]
    fn an_absurdly_fine_run_still_yields_a_usable_grid() {
        let mut artifact = coverage_artifact();
        artifact.resolution_m = 0.0;
        assert!(exclude_existing(&artifact, ExistingCoverageThreshold::Fair).resolution_m >= 10.0);
    }

    #[test]
    fn only_cells_with_a_prediction_reach_the_filter() {
        let mut artifact = coverage_artifact();
        artifact.cells.push(crate::jobs::HexCell {
            polygon: vec![(47.5, -122.0), (47.5, -122.0)],
            color_rgba: (0, 0, 0, 0),
            snr_db: 0.0,
            unavailable_offline: true,
            best_unit: None,
        });
        let source = exclude_existing(&artifact, ExistingCoverageThreshold::Fair);
        // The unavailable cell is absent: it is not evidence of coverage.
        assert_eq!(source.points.len(), 2);
    }

    #[test]
    fn every_threshold_name_parses_and_an_invented_one_does_not() {
        for (name, expected) in [
            ("marginal", ExistingCoverageThreshold::Marginal),
            ("Fair", ExistingCoverageThreshold::Fair),
            ("GOOD", ExistingCoverageThreshold::Good),
        ] {
            assert_eq!(parse_served_threshold(name).unwrap(), expected);
        }
        assert!(parse_served_threshold("excellent").is_err());
    }

    /// A coverage result with two served cells, for the filter tests above.
    fn coverage_artifact() -> crate::headless::artifacts::CoverageArtifact {
        let cell = |lat: f64, lon: f64, snr_db: f64| crate::jobs::HexCell {
            polygon: vec![(lat, lon), (lat, lon)],
            color_rgba: (0, 0, 0, 0),
            snr_db,
            unavailable_offline: false,
            best_unit: None,
        };
        crate::headless::artifacts::CoverageArtifact {
            id: crate::headless::CoverageId::placeholder(),
            session_id: serde_json::from_value(serde_json::Value::String("s-1".to_string()))
                .unwrap(),
            cells: vec![cell(47.669, -122.384, 25.0), cell(47.657, -122.347, 12.0)],
            resolution_m: 100.0,
            range_m: 8_000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: 0.0,
            merge_mode: crate::jobs::CoverageMergeMode::BestUnit,
            node_ids: vec![1],
            created_unix: 0,
            bounds: None,
            provenance: None,
        }
    }
}
