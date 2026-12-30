//! Scratch-only qualification of the same writer, publication, reload and index
//! insertion used for native prepared surfaces. No application cache is changed.
use super::coverage_geometry::{bounds_for_rings, ring_to_wgs84};
use super::preparation::PreparationFailure;
use super::publication::{
    CoverageAttribution, PlaneGeneration, SURFACE_FORMAT, SurfaceManifest, WrittenSurfacePlanes,
    load_surface, publish_surface, write_surface_manifest,
};
use super::surface_cache::{SurfaceIndex, index_surface_into};
use crate::engine::lidar::report::{AcquisitionReport, PreparationReport, SurfaceBuildReport};
use crate::engine::lidar::{SurfaceError, SurfaceErrorCode, geometry, surface as surface_extract};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) struct Publication<'a> {
    pub workspace: &'a Path,
    pub pair: &'a surface_extract::SurfacePair,
    pub frame: geometry::LocalFrame,
    pub ring: &'a [(f64, f64)],
    pub report: SurfaceBuildReport,
    pub cancel: &'a AtomicBool,
}
pub(crate) struct PublishedPlanes {
    pub obstruction: geometry::ObstructionRaster,
    pub ground: geometry::Raster,
    pub density: geometry::DensityRaster,
    pub support: geometry::SupportRaster,
}

/// Writes, publishes and reloads `input.pair` under `input.workspace`, then returns the reloaded
/// planes. Errs with a canceled error if `input.cancel` or the current download task stops.
/// Blocking file I/O: call from a worker. `workspace` must not already contain `staged`.
pub(crate) fn publish_fixture(input: Publication<'_>) -> Result<PublishedPlanes, SurfaceError> {
    publish_fixture_inner(input).map_err(|failure| failure.error)
}

fn publish_fixture_inner(input: Publication<'_>) -> Result<PublishedPlanes, PreparationFailure> {
    let check_cancel = || {
        if input.cancel.load(Ordering::Relaxed)
            || !crate::engine::download_tracker::current_task_active()
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    input.frame.validate()?;
    let rings = vec![input.ring.to_vec()];
    let bounds = bounds_for_rings(&rings, &input.frame)
        .ok_or_else(|| geometry::invalid_geometry("empty benchmark crop"))?;
    let staged = input.workspace.join("staged");
    let published = input.workspace.join("published");
    std::fs::create_dir(&staged).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            error.to_string(),
        )
    })?;
    let mut planes = WrittenSurfacePlanes::default();
    planes.write_pair(
        PlaneGeneration {
            directory: &staged,
            prefix: "benchmark",
            acquisition: 0,
            tile: 0,
        },
        input.pair,
        input.cancel,
    )?;
    let acquisition_id = "benchmark-local-compressed-fixture".to_string();
    let mut preparation_report = PreparationReport::default();
    let surface = &input.pair.dsm;
    preparation_report.push(AcquisitionReport {
        acquisition_id: acquisition_id.clone(),
        nodes: input.report,
        failure: None,
        requested_bounds: [
            surface.min_x,
            surface.min_x + surface.width as f64 * surface.resolution_m,
            surface.max_y - surface.height as f64 * surface.resolution_m,
            surface.max_y,
        ],
    })?;
    let mut manifest = SurfaceManifest {
        format: SURFACE_FORMAT,
        origin_lat: input.frame.origin_lat,
        origin_lon: input.frame.origin_lon,
        bearing_rad: input.frame.bearing_rad,
        resolution_m: surface.resolution_m,
        source_details: Vec::new(),
        product_identity: [0; 32],
        acquisition_ids: vec![acquisition_id],
        lidar_coverage_fraction: Some(1.0),
        catalog_complete: true,
        preparation_report,
        obstruction_files: planes.obstruction_files,
        ground_files: planes.ground_files,
        density_files: planes.density_files,
        support_files: planes.support_files,
        support_summary: planes.support_summary,
        supplied_surfaces: Vec::new(),
        source_order: Vec::new(),
        remote_selection: None,
        dsm_source: None,
        catalog_source_id: None,
        catalog_revision: None,
        coverage_ring: ring_to_wgs84(input.ring, &input.frame),
        coverage_rings: Vec::new(),
        request_kind: None,
        attribution: CoverageAttribution::default(),
        bounds: Some(bounds),
        ordering_digest: None,
        fingerprint: None,
        payload_identity: None,
    };
    manifest.product_identity = manifest.selection_identity();
    write_surface_manifest(&staged, &manifest)?;
    let staged_surface = publish_surface(&staged, &published, input.cancel, &check_cancel)?;
    drop(staged_surface);
    check_cancel()?;
    let _validation = surface_extract::compiler::span(
        surface_extract::compiler::BuildStage::ValidatePublish,
        0,
        1,
    );
    let mut surface =
        surface_extract::runtime::cpu_stage(input.cancel, || Ok(load_surface(&published)))?
            .ok_or_else(|| {
                SurfaceError::new(
                    SurfaceErrorCode::SurfaceIncomplete,
                    "published benchmark surface did not reload",
                )
            })?;
    // Exercise identical descriptor insertion without adding a synthetic entry
    // to the application's index or moving its data revision.
    let mut index = SurfaceIndex::default();
    index_surface_into(&mut index, "benchmark", &published, &surface);
    if index.entries.len() != 1
        || !index.entries[0].source_complete
        || surface.obstruction.len() != 1
        || surface.ground.len() != 1
        || surface.density.len() != 1
        || surface.support.len() != 1
    {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "published benchmark surface or isolated index is incomplete",
        )
        .into());
    }
    Ok(PublishedPlanes {
        obstruction: surface.obstruction.remove(0),
        ground: surface.ground.remove(0),
        density: surface.density.remove(0),
        support: surface.support.remove(0),
    })
}
