//! LiDAR-derived obstruction overlays for ITM terrain profiles.
//!
//! The expensive work is done once per bounded node footprint or eligible
//! unordered link and retained in the shared surface cache. Profile evaluation
//! is then only coordinate interpolation and two raster reads per sample.
//!
//! RidgeCast's DEM remains authoritative for bare-earth elevation. LiDAR is
//! reduced to a normalized surface height (`max(DSM - DTM, 0)`) before being
//! added to that DEM. This avoids both vertical-datum seams and double-counting
//! the ground elevation contained in a DSM.
//!
//! Threading: preparation (`SurfacePlan::resolve`/`prepare`, `prepare_*`, `restore_*`) blocks on
//! disk, network and CPU/GPU work and runs on workers only. The `cached_*` samplers and
//! `cache_status` are memory-only and safe for the UI thread. The clutter model that consumes
//! these surfaces is explained in docs/concepts/clutter-and-lidar.md.

pub(crate) mod benchmark;
mod build_coordinator;
mod context;
mod corridor;
mod coverage_geometry;
mod display;
#[cfg(test)]
mod live_plan;
mod memory;
mod node_cache;
mod overlay;
mod plan;
mod preparation;
#[cfg(test)]
mod preparation_progress_labels;
mod prepare_eta;
mod profile;
mod publication;
mod remote;
mod requests;
mod support;
mod surface_cache;
#[cfg(any(test, feature = "test-support"))]
mod test_fixtures;
#[cfg(test)]
mod tests;

use crate::engine::lidar::{geometry, report::PreparationReport};
pub(crate) use context::SurfaceContextBudget;
pub use context::{ResultSourceReport, SurfaceContext, SurfaceStatus, SurfaceUse};
pub use corridor::{
    CorridorClearance, MAX_DENSE_URBAN_SURFACE_CLUTTER_M, MAX_SURFACE_CLUTTER_M,
    obstructable_corridor_spans, pair_survives_bare_terrain,
    pair_survives_bare_terrain_with_settings,
};
#[cfg(test)]
use coverage_geometry::multipart_coverage;
pub(crate) use memory::ResidentGraph;
#[cfg(test)]
pub(crate) use node_cache::clear_uncovered_surfaces_memory_only;
pub(crate) use node_cache::warm_cached_surface_index;
pub use node_cache::{
    CachedNodeSurfaceStatus, cached_node_surface_revision, cached_node_surface_status,
    clear_uncovered_surfaces, node_surface_revision, node_surface_revision_with_settings,
};
use overlay::FrozenLocalSurface;
pub use overlay::{GeoBounds, MeasuredSurface, PreparedOverlay, SurfaceOrigin, SurfaceSample};
pub use plan::{NetworkPlan, PlannedLink, PrepareProgress, SurfacePlan, plan_network};
pub use preparation::{
    cached_link, cached_node_blob, prepare_link, prepare_node_blob, restore_cached_link,
    restore_cached_node_blob,
};
pub use profile::{
    CanopyDensity, MAX_PATH_FOLIAGE_DB, clutter_excess_db, clutter_excess_db_with_canopy,
    clutter_excess_db_with_settings, compose_clutter_density, compose_clutter_profile,
    compose_clutter_profile_with_policy, foliage_loss_db,
};
pub(crate) use profile::{
    CoarseObstructionUse, CoarseProfile, apply_coarse_obstruction_fallback,
    compose_clutter_profile_with_coverage,
};
#[cfg(test)]
use publication::{
    CoverageAttribution, SURFACE_FORMAT, SurfaceManifest, load_surface, publish_surface,
    write_surface_manifest,
};
pub use requests::Site;
use std::sync::Arc;
pub use support::{SupportDiagnostic, SupportRejection, SupportSummary};
pub use surface_cache::{
    DsmCacheStatus, ReuseCounters, cache_status, cached_display_overlays_for_bounds_with_settings,
    cached_overlays_for_bounds, cached_overlays_for_bounds_with_settings,
    cached_support_at_with_policy, cached_support_at_with_settings, cached_surface_at,
    cached_surface_at_with_policy, cached_surface_at_with_settings, data_revision,
    decoded_cache_limit, decoded_display_revision, initialize_cache_index,
    initialize_cache_index_async, load_cached_display_overlays_for_bounds_with_settings,
    reuse_counters, set_decoded_cache_limit,
};
pub(crate) use surface_cache::{set_decoded_cache_automatic, set_last_event};
#[cfg(any(test, feature = "test-support"))]
pub use test_fixtures::{
    install_test_disk_only_display_fixture, install_test_display_blob_overlay,
    install_test_ordered_display_overlay, install_test_thin_link_overlay,
};

/// Identifies the cached DSM/DTM rasters on disk. Bump only when the *stored*
/// surface changes; the rasters are expensive to rebuild.
pub const ALGORITHM_VERSION: u32 = 8;

/// Identifies how those rasters are turned into a clutter profile and loss.
///
/// Kept separate from [`ALGORITHM_VERSION`] because the two invalidate very
/// different things. Changing how a profile summarises an interval changes
/// every propagation result while leaving the surfaces themselves perfectly
/// good, so this belongs in the coverage cache key and not in the surface path.
pub const COMPOSITION_VERSION: u32 = 10;

/// Keep discarded payloads alive until the caller releases its short ledger
/// lock, so freeing large rasters cannot hold up another context publication.
pub(crate) struct SurfaceContextAdmission {
    bytes: u64,
    added: Vec<memory::Allocation>,
    _overlays: Vec<Arc<PreparedOverlay>>,
    _reports: Vec<PreparationReport>,
}
