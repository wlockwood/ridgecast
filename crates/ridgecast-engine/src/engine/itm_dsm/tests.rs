use super::context::{ResultSourceReport, SurfaceContext, SurfaceContextBudget, SurfaceUse};
use super::corridor::{
    BARE_TERRAIN_PRUNE_MARGIN_DB, CorridorClearance, obstructable_corridor_spans,
    pair_survives_bare_terrain_with_settings,
};
use super::coverage_geometry::{
    bounds_for_rings, coverage_contains, geo_bounds_area, multipart_coverage,
    point_in_ring_inclusive, ring_to_wgs84,
};
use super::node_cache::{
    CachedNodeSurfaceStatus, cached_node_surface_revision, cached_node_surface_status,
    clear_uncovered_surfaces, clear_uncovered_surfaces_memory_only, is_confirmed_uncovered,
    node_surface_revision_with_settings, record_uncovered_surface,
};
use super::overlay::{
    FINGERPRINT_PAYLOAD_READS, FrozenLocalSurface, GeoBounds, ORDERING_PAYLOAD_READS,
    PreparedOverlay, ReusePolicy, SurfaceOrigin, SurfaceProduct, SurfaceSample, order_overlays,
    ordered_overlays,
};
use super::plan::{NetworkPlan, PlannedLink, PrepareProgress, ResolvedSurfaceRequest, SurfacePlan};
use super::preparation::{
    PreparationFailure, cached_node_blob, hybrid_coverage_label, load_or_build,
    load_or_build_planned, load_or_build_planned_once, lookup_public, lookup_public_memory,
    lookup_with_policy, prepare_cancellable_result, prepare_node_blob, restore_cached_node_blob,
};
use super::profile::{
    CanopyDensity, CoarseProfile, HORIZONTAL_ATTENUATION_SCALE, HalfIntervalSamples,
    MAX_PATH_FOLIAGE_DB, MAX_TERMINAL_IMMERSION_DB, PROFILE_OBSTRUCTION_PERCENTILE,
    PROFILE_STRIP_LANES, TERMINAL_PERCENTILE, apply_coarse_obstruction_with,
    class_aware_surface_height, clutter_excess_db, clutter_excess_db_with_canopy,
    clutter_excess_db_with_settings, combine_paths_db, compose_clutter_density,
    compose_clutter_profile, compose_clutter_profile_with_policy, foliage_loss_db,
    interval_obstruction_height, interval_obstruction_height_slice, sample_overlays,
    sample_overlays_with_policy, terminal_immersion_db, terminal_surface_height,
    terminal_surface_height_with_policy,
};
use super::publication::{
    CoverageAttribution, SURFACE_FORMAT, SurfaceManifest, load_surface, publish_surface,
    surface_attribution, write_surface_manifest,
};
use super::requests::{
    MAX_EXPANDED_CONTEXT_M, MISS_CONTEXT_EXPANSION, Site, SurfaceRequestKind, blob_request,
    blob_request_for, expanded_for_miss, link_request_for, reversed_spans, surface_key_for,
    unlabeled_request, unlabeled_request as request,
};
use super::surface_cache::{
    BUILDS, DECODE_LOCK, DECODED_CACHE_AUTOMATIC, DECODED_CACHE_LIMIT_BYTES,
    DECODED_DISPLAY_REVISION, DISK_HITS, INDEX, MAX_CONTEXT_OVERLAYS, SURFACES, SurfaceDescriptor,
    SurfaceIndex, SurfaceMemoryCache, attributed_disk_bytes, cache_status,
    cached_display_overlays_for_bounds_with_settings, cached_request_overlays,
    cached_support_at_with_policy, cached_support_at_with_settings, cached_surface_at,
    cached_surface_at_with_policy, cached_surface_at_with_settings, covering_surface,
    data_revision, decoded_cache_limit, decoded_display_revision, descriptor_covers,
    ensure_surface_index, index_surface, initialize_cache_index_async,
    load_cached_display_overlays_for_bounds_with_settings, load_descriptor, load_descriptor_if,
    set_decoded_cache_automatic,
};
use super::test_fixtures::*;
use super::{ALGORITHM_VERSION, ResidentGraph, SupportRejection, SupportSummary, memory};
use crate::engine::lidar::report::PreparationReport;
use crate::engine::lidar::{
    SurfaceError, SurfaceErrorCode, cache, catalog, geometry, surface as surface_extract,
};
use crate::engine::propagation::{DsmSource, GroundPolicy};
use std::borrow::Cow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

mod corridor;
mod coverage;
mod display_cache;
mod ground_policy;
mod planning;
mod profile;
mod provider_recovery;
mod publication;
mod residency;
mod worker_settings;

include!("kernel_tests.rs");

fn batch_fixture_plan(
    fixture: &NativeProfileFixture,
    count: usize,
) -> (SurfacePlan, Vec<TestSurfaceCleanup>) {
    let mut plan = fixture.plan.clone();
    let catalog = cache::load_catalog(&cache::catalog_key(&plan.requests[0])).unwrap();
    let request = plan.requests[0].clone();
    plan.resolved = None;
    plan.requests = (0..count)
        .map(|i| {
            let mut request = request.clone();
            request.dsm_resolution_m = 0.9 + i as f64 * 0.025;
            cache::store_catalog(&cache::catalog_key(&expanded_for_miss(&request)), &catalog);
            request
        })
        .collect();
    plan.owners = vec![vec![fixture.source.id]; count];
    let cleanup = plan
        .requests
        .iter()
        .map(|request| TestSurfaceCleanup(surface_key_for(request)))
        .collect();
    (plan, cleanup)
}

fn replace_fixture_with_roof_only(fixture: &NativeProfileFixture) {
    rewrite_fixture_returns(fixture, |point| {
        if point.classification == las::point::Classification::Ground {
            return false;
        }
        point.classification = las::point::Classification::Unclassified;
        point.z = 20.0;
        true
    });
}

fn rewrite_fixture_returns(
    fixture: &NativeProfileFixture,
    mutate: impl Fn(&mut las::Point) -> bool,
) {
    let mut reader = las::Reader::from_path(&fixture.path).unwrap();
    let header = reader.header().clone();
    let points: Vec<_> = reader.points().map(Result::unwrap).collect();
    drop(reader);
    let mut writer = las::Writer::from_path(&fixture.path, header).unwrap();
    for mut point in points {
        if mutate(&mut point) {
            writer.write_point(point).unwrap();
        }
    }
    writer.close().unwrap();
}

struct RestorePropagation(crate::engine::propagation::PropagationSettings);

impl Drop for RestorePropagation {
    fn drop(&mut self) {
        crate::engine::propagation::configure(self.0.clone());
    }
}

fn write_class_tile(fixture: &NativeProfileFixture, class: u8) {
    let lat = fixture.source.lat.floor() as i32;
    let lon = fixture.source.lon.floor() as i32;
    let filename = format!(
        "nlcd_{}{:02}_{}{:03}.tif",
        if lat >= 0 { 'n' } else { 's' },
        lat.abs(),
        if lon >= 0 { 'e' } else { 'w' },
        lon.abs()
    );
    let path = fixture.land_cover.cache_dir().join(filename);
    let mut file = std::fs::File::create(path).unwrap();
    let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
    encoder
        .new_image::<tiff::encoder::colortype::Gray8>(4, 4)
        .unwrap()
        .write_data(&[class; 16])
        .unwrap();
}

/// Builds a 61 m transect so each interior interval gets ~30 real samples,
/// which is what a 30 m ITM step over a 1 m raster actually looks like.
fn transect(heights: Vec<f32>) -> (Arc<PreparedOverlay>, f64) {
    let cells = heights.len();
    let overlay = Arc::new(overlay_of(obstruction_raster(cells, 1, 0.0, 0.0, &heights)));
    let span_lon = ((cells - 1) as f64 / 6_371_008.8_f64).to_degrees();
    (overlay, span_lon)
}

/// Heights survive storage to within one quantisation step.
fn assert_near(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() <= geometry::OBSTRUCTION_STEP_M,
        "expected about {expected} m, got {actual} m"
    );
}

/// Flat ground at 100 m with a uniform clutter layer, NLCD 23 throughout.
fn foliage(clutter_m: f64, tx_agl: f64, rx_agl: f64, points: usize, span_m: f64) -> f64 {
    let terrain = vec![100.0; points];
    let clutter = vec![clutter_m; points];
    let classes = vec![23_u8; points];
    foliage_loss_db(
        &terrain,
        &clutter,
        &classes,
        CanopyDensity::UNMEASURED,
        tx_agl,
        rx_agl,
        span_m / (points - 1) as f64,
        &crate::engine::landcover::LandCoverConfig::default(),
    )
}

/// [`foliage`] with a measured canopy density supplied for every step.
fn foliage_at_density(clutter_m: f64, density: u8, tx_agl: f64, rx_agl: f64) -> f64 {
    let points = 21usize;
    let terrain = vec![100.0; points];
    let clutter = vec![clutter_m; points];
    let classes = vec![23_u8; points];
    let measured = vec![density; points];
    let measured = CanopyDensity::new(&measured);
    foliage_loss_db(
        &terrain,
        &clutter,
        &classes,
        measured,
        tx_agl,
        rx_agl,
        600.0 / (points - 1) as f64,
        &crate::engine::landcover::LandCoverConfig::default(),
    )
}

/// Total loss for a 600 m link over flat ground under a uniform canopy.
fn link_under_canopy(clutter_m: f64, class: u8, tx_agl: f64, rx_agl: f64) -> f64 {
    let (freq, dist, points) = (911.0_f64, 600.0_f64, 21usize);
    let step = dist / (points - 1) as f64;
    let ground = vec![120.0_f64; points];
    let clutter = vec![clutter_m; points];
    let classes = vec![class; points];
    let config = crate::engine::landcover::LandCoverConfig::default();
    let bare = crate::engine::itm::ffi::calculate_path_loss(freq, tx_agl, rx_agl, step, &ground)
        .path_loss_db;
    bare + clutter_excess_db(
        bare,
        &ground,
        &clutter,
        &classes,
        CanopyDensity::UNMEASURED,
        tx_agl,
        rx_agl,
        step,
        freq,
        &config,
    )
}

fn admission_context(overlays: Vec<Arc<PreparedOverlay>>) -> SurfaceContext {
    SurfaceContext {
        plan: SurfacePlan {
            settings: Default::default(),
            footprint_inputs_complete: true,
            incomplete_footprint_sites: Vec::new(),
            requests: Vec::new(),
            links: Vec::new(),
            owners: Vec::new(),
            download_generation: 0,
            resolved: None,
            input_error: None,
        },
        overlays,
        cache_misses: 0,
        preparation_failures: Vec::new(),
        acquisition_requested: false,
        offline: true,
        downloads_canceled: false,
        resource_limited: false,
        missing_requests: false,
        unconfirmed_missing_requests: false,
    }
}

/// A flat bare-earth profile at 120 m, `points` long over `span_m`.
fn flat_profile(points: usize) -> Vec<f64> {
    vec![120.0; points]
}

/// `pair_survives_bare_terrain` against default settings. The tests below must not
/// read the process-global model, which other tests change while they run.
fn pair_survives_with_default_settings(
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    bare_profile: &[f64],
    budget_db: f64,
    threshold_db: f64,
) -> bool {
    pair_survives_bare_terrain_with_settings(
        &crate::engine::propagation::PropagationSettings::default(),
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        bare_profile,
        budget_db,
        threshold_db,
    )
}
