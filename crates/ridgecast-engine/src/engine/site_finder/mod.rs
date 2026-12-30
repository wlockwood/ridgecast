//! Candidate-site evaluation and Site Finder score processing.
//!
//! Site scans run outside the UI thread, share cancellation generations with
//! their owner, and stream bounded result chunks back to the application.

pub use super::site_assumptions::{
    EvaluatedSiteOrigin, MAX_TARGET_POINTS, ResolvedSiteTarget, SiteFinderRadioAssumptions,
    SiteOriginReference, SiteScanAssumptions, SiteScanMode, SiteScoringObjective,
    SiteTargetDirection, TargetPointsAssumptions, TargetScoringMode,
};

pub mod constraints;
mod filters;
mod grid;
mod refinement;
mod sampling;
mod scan;
mod scoring;
mod targets;

pub use filters::{ExistingCoverageFilter, ExistingCoverageSource, ExistingCoverageThreshold};
pub(crate) use grid::count_scan_points;
pub use grid::{
    GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG, hex_cell_polygon, hex_ground_x_scale,
    hex_to_latlon_global, latlon_to_hex_global, latlon_to_hex_local, required_terrain_bounds,
    scan_points_for_bounds,
};
pub use refinement::{
    SUBDIVISION_RESOLUTION_RATIO, apply_cluster_suppression, apply_cluster_suppression_cancellable,
    subdivide_hex, top_site_results,
};
pub use sampling::SiteSampleMode;
pub(crate) use sampling::{
    site_origin_probe_points, target_profile_sample_count, water_footprint_bounds,
};
pub use scan::{SiteScanPublication, SiteWaterPublication, run_site_finder};
pub use scoring::{
    BASELINE_NOISE_FLOOR_DBM, DEFAULT_COASTLINE_ATTENUATION, DEFAULT_COASTLINE_FALLOFF_M,
    DEFAULT_WATER_WEIGHT, REFERENCE_NOISE_FIGURE_DB, ReferenceReceiver, SITE_SCORE_MAX,
    SITE_SCORE_MIN, SiteNoiseModel, SiteScoreBreakdown, compute_ray_coastline_distances,
    evaluate_site_score, evaluate_site_score_gpu, evaluate_site_score_gpu_or_cpu,
    evaluate_site_score_gpu_or_cpu_with_options, is_water_sample,
    try_evaluate_site_score_gpu_or_cpu_with_options,
};
pub use targets::{
    required_terrain_bounds_for_targets, score_target_margins, target_margin_contribution,
};

#[cfg(test)]
mod tests;
