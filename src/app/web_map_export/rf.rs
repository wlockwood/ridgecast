//! Full RF calculation for the radios included in a web map.

use std::sync::{Arc, Mutex, mpsc};

use crate::app::{RidgeCastApp, coverage_report::CoverageReportSource};
use crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
use crate::coverage_run::{CoverageRun, CoverageRunPolicy, Rgba};
use crate::engine::coverage_cache::CoverageCache;
use crate::export_job::ExportControl;
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};
use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageUpdate, Wake};

use super::model::{CoverageInput, WebMapCapture};
use super::{WebMapExportError, failed};

#[derive(Clone, PartialEq)]
pub(super) struct WebCoverageSettings {
    mode: CoverageMode,
    algorithm: CoverageAlgorithm,
    test_radio: NodeProfile,
    hex_resolution_m: f64,
    range_m: f64,
    angular_resolution_deg: f64,
    threshold_db: f64,
    best_unit_threshold_db: f64,
    band_thresholds: [f64; 3],
    smooth_colors: bool,
    palette: Vec<Rgba>,
}

impl WebCoverageSettings {
    /// The owner palette, owner cutoff and smooth color ramp are not shared.
    pub(super) fn same_aggregate_settings(&self, other: &Self) -> bool {
        self.mode == other.mode
            && self.algorithm == other.algorithm
            && self.test_radio.resolve(None) == other.test_radio.resolve(None)
            && self.hex_resolution_m == other.hex_resolution_m
            && self.range_m == other.range_m
            && self.angular_resolution_deg == other.angular_resolution_deg
            && self.threshold_db == other.threshold_db
            && self.band_thresholds == other.band_thresholds
    }

    pub(super) fn from_app(app: &RidgeCastApp) -> Self {
        let config = &app.mesh.config;
        Self {
            mode: app.coverage_settings.mode,
            algorithm: app.coverage_settings.algorithm,
            test_radio: app.coverage_settings.test_node.clone(),
            hex_resolution_m: app.coverage_settings.hex_resolution_m,
            range_m: app.coverage_settings.range_m,
            angular_resolution_deg: app.coverage_settings.angular_resolution_deg,
            threshold_db: app.global_snr_threshold,
            best_unit_threshold_db: config.best_unit_threshold,
            band_thresholds: [
                config.snr_color_good,
                config.snr_color_fair,
                config.snr_color_marginal,
            ],
            smooth_colors: config.smooth_coverage_colors,
            palette: app.active_best_unit_palette(),
        }
    }
}

pub(super) fn calculate(
    capture: &WebMapCapture,
    settings: &WebCoverageSettings,
    cache: &Arc<Mutex<CoverageCache>>,
    nodes: Vec<ResolvedNodeProfile>,
    control: &ExportControl,
) -> Result<CoverageInput, WebMapExportError> {
    control
        .check()
        .map_err(|message| failed(control, message))?;
    let (budget_tx, budget_rx) = mpsc::channel();
    let [snr_good, snr_fair, snr_marginal] = settings.band_thresholds;
    let mut run = CoverageRun {
        shared_surface_context: Default::default(),
        nodes,
        is_preview: false,
        target_nodes: None,
        policy: CoverageRunPolicy::Normal,
        test_node: settings.test_radio.resolve(None),
        mode: settings.mode,
        merge_mode: CoverageMergeMode::BestUnit,
        algorithm: settings.algorithm,
        frequency_mhz: capture.frequency_mhz(),
        snr_threshold: settings.threshold_db,
        best_unit_threshold: settings.best_unit_threshold_db,
        snr_good,
        snr_fair,
        snr_marginal,
        smooth_coverage_colors: settings.smooth_colors,
        hex_resolution_m: settings.hex_resolution_m,
        range_m: settings.range_m,
        angular_resolution_deg: settings.angular_resolution_deg,
        visible_bounds: None,
        best_unit_palette: settings.palette.clone(),
        land_cover_config: capture.land_cover_settings().clone(),
        propagation: capture.propagation_settings().clone(),
        ambient_noise: capture.ambient_noise_settings().clone(),
        terrain: Arc::clone(&capture.terrain),
        land_cover: Arc::clone(&capture.land_cover),
        cache: Arc::clone(cache),
        gpu: None,
        use_gpu_acceleration: false,
        lidar_storage: Default::default(),
        cancel_flag: Arc::clone(&control.flag),
        version: 1,
        is_height_study: false,
        study_budget: None,
        on_budget_exceeded: Some(Box::new(move |estimate, _| {
            let _ = budget_tx.send(*estimate);
        })),
        on_missing_terrain: None,
    };
    let mut source = CoverageReportSource::from_run(
        &run,
        capture.includes_all_visible_sites(),
        settings.test_radio != crate::coverage_workspace::default_coverage_test_node(),
    );
    // Keep margins down to either display cutoff. The individual layers use
    // their own site's margin, including cells where another site wins.
    run.best_unit_threshold = settings.best_unit_threshold_db.min(settings.threshold_db);
    let single_owner_color = (run.nodes.len() == 1).then(|| {
        let (r, g, b, _) = settings.palette[0];
        (r, g, b, STANDARD_COVERAGE_ALPHA)
    });
    let (tx, rx) = mpsc::sync_channel::<CoverageUpdate>(8);
    std::thread::spawn(move || run.run(tx, Wake::noop()));
    let mut cells = Vec::new();
    let mut visible_cells = 0;
    for mut update in rx {
        control
            .check()
            .map_err(|message| failed(control, message))?;
        if let Some(resolution) = update.grid_resolution_m {
            source.grid_resolution_m = resolution;
        }
        for cell in &mut update.hexes {
            if cell.unavailable_offline || cell.color_rgba.3 == 0 {
                continue;
            }
            if cell.snr_db < settings.best_unit_threshold_db {
                cell.color_rgba.3 = 0;
                continue;
            }
            if let Some(color) = single_owner_color {
                cell.color_rgba = color;
            }
            visible_cells += 1;
        }
        if cells.is_empty() {
            cells = update.hexes;
        } else {
            cells.append(&mut update.hexes);
        }
        if update.is_finished
            && let Some(mut outcome) = update.outcome
        {
            outcome.visible_cells = visible_cells;
            source.outcome = outcome;
            return Ok(CoverageInput {
                metadata: source.run_metadata(),
                cells,
                fade_threshold_db: settings.threshold_db,
            });
        }
    }
    let message = match budget_rx.try_recv() {
        Ok(estimate) => format!(
            "Preparing coverage needs an estimated {:.1} GiB of decoded terrain. Your cache budget is {:.1} GiB. Reduce the coverage range, share fewer sites, or turn off Include RF coverage.",
            estimate.required_gb(),
            estimate.budget_gb(),
        ),
        Err(_) => "Coverage preparation stopped before returning a complete result. Reopen the export to try again, or turn off Include RF coverage.".into(),
    };
    Err(failed(control, message))
}
