//! Freezes provider-supplied numeric rasters without registering global inputs.
use super::FrozenLocalSurface;
use crate::engine::{
    lidar::{
        SurfaceError, SurfaceErrorCode, SurfaceResult, cache,
        geometry::RequestGeometry,
        remote::{ReadContext, RemoteAsset, rasters},
    },
    local_raster::{LocalRaster, LocalRasterSource, RasterRole, RasterSnapshot},
    terrain::{RasterBounds, TerrainTile},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Cursor, Read},
    path::PathBuf,
    sync::Arc,
};
use tiff::{
    decoder::{Decoder, DecodingResult, Limits},
    tags::Tag,
};

const MAX_CELLS: usize = 4_000_000;
const MAX_BYTES: usize = 32 * 1024 * 1024;

/// Exact immutable prepared crop references; a relative-height product has no
/// ground entry. Native return support and density are deliberately absent.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct SuppliedManifest {
    pub(super) height: LocalRasterSource,
    pub(super) ground: Option<LocalRasterSource>,
    pub(super) identity: String,
}
pub(super) struct BuiltSupplied {
    pub(super) surfaces: Vec<FrozenLocalSurface>,
    pub(super) manifests: Vec<SuppliedManifest>,
}
fn invalid(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, detail)
}
fn too_large(detail: impl AsRef<str>) -> SurfaceError {
    SurfaceError::new(SurfaceErrorCode::SurfaceTooLarge, detail)
}
pub(super) fn build_supplied_planned(
    plan: &rasters::FrozenRasterPlan,
    asset: &RemoteAsset,
    area: &RequestGeometry,
    resolution: f64,
    ctx: &ReadContext,
) -> SurfaceResult<BuiltSupplied> {
    let crops = rasters::build_planned(plan, asset, area, resolution, ctx)?;
    freeze_crops(crops, ctx)
}
fn freeze_crops(
    crops: Vec<rasters::SuppliedCrop>,
    ctx: &ReadContext,
) -> SurfaceResult<BuiltSupplied> {
    let mut surfaces = Vec::new();
    let mut manifests = Vec::new();
    for crop in crops {
        ctx.check()?;
        if !crop.height.tile.has_any_valid_data() {
            continue;
        }
        manifests.push(SuppliedManifest {
            height: crop.height.source.clone(),
            ground: crop.ground.as_ref().map(|g| g.source.clone()),
            identity: crop.identity,
        });
        surfaces.push(FrozenLocalSurface {
            priority: surfaces.len(),
            pair: None,
            height: RasterSnapshot::new(crop.height),
            ground: crop.ground.map(RasterSnapshot::new),
            leases: crop.leases,
        });
    }
    ctx.check()?;
    if surfaces.is_empty() {
        return Err(SurfaceError::new(
            SurfaceErrorCode::NoAcquisitionCoverage,
            "provider numeric rasters contain no valid height samples in the requested area",
        ));
    }
    Ok(BuiltSupplied {
        surfaces,
        manifests,
    })
}

/// Worker-only cache restore. Paths are resolved exclusively beneath the
/// configured numeric surface cache, independent of authored manifest paths.
/// Every crop is content-checked before decoding, including in Work Offline.
pub(super) fn load_supplied(
    manifests: &[SuppliedManifest],
    ctx: &ReadContext,
) -> SurfaceResult<Vec<FrozenLocalSurface>> {
    ctx.check()?;
    if manifests.is_empty() {
        return Ok(Vec::new());
    }
    if manifests.len() > 4096 {
        return Err(too_large("too many cached numeric surface crops"));
    }
    let mut cells = 0usize;
    for manifest in manifests {
        if manifest.identity.is_empty() || manifest.identity.len() > 64 * 1024 {
            return Err(invalid(
                "cached numeric surface has no bounded source identity",
            ));
        }
        for source in std::iter::once(&manifest.height).chain(manifest.ground.as_ref()) {
            let count = source
                .width
                .checked_mul(source.height)
                .filter(|n| *n > 0 && *n <= MAX_CELLS)
                .ok_or_else(|| too_large("cached numeric crop exceeds the cell limit"))?;
            cells = cells
                .checked_add(count)
                .ok_or_else(|| too_large("cached numeric surface cell count overflow"))?;
        }
    }
    if cells > 2 * MAX_CELLS {
        return Err(too_large(
            "cached numeric surface exceeds the combined cell limit",
        ));
    }
    crate::engine::lidar::surface::memory::admit_bytes(cells as u64 * 4 + 128 * 1024 * 1024)?;
    // Protect the complete crop set before any metadata check or read. A
    // maintenance sweep cannot retire a later crop while an earlier one loads.
    let leases = manifests
        .iter()
        .map(|manifest| {
            std::iter::once(&manifest.height)
                .chain(manifest.ground.as_ref())
                .map(|source| {
                    Ok(Arc::new(crate::engine::disk_cache::CacheLease::acquire(
                        crop_path(source)?,
                    )))
                })
                .collect::<SurfaceResult<Vec<_>>>()
        })
        .collect::<SurfaceResult<Vec<_>>>()?;
    let mut surfaces = Vec::with_capacity(manifests.len());
    for (priority, (manifest, leases)) in manifests.iter().zip(leases).enumerate() {
        let height = load_crop(
            &manifest.height,
            RasterRole::ObstructionHeight,
            ctx,
            &leases[0],
        )?;
        let ground = manifest
            .ground
            .as_ref()
            .map(|source| load_crop(source, RasterRole::SurfaceDtm, ctx, &leases[1]))
            .transpose()?;
        if let Some(ground) = &ground
            && (height.source.bounds != ground.source.bounds
                || height.source.width != ground.source.width
                || height.source.height != ground.source.height
                || height.source.vertical_datum != ground.source.vertical_datum)
        {
            return Err(invalid(
                "cached provider height and ground grids or vertical references differ",
            ));
        }
        surfaces.push(FrozenLocalSurface {
            priority,
            pair: None,
            height: RasterSnapshot::new(height),
            ground: ground.map(RasterSnapshot::new),
            leases,
        });
        ctx.check()?;
    }
    Ok(surfaces)
}
fn crop_path(source: &LocalRasterSource) -> SurfaceResult<PathBuf> {
    if source.sha256.len() != 64
        || !source
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid(
            "cached numeric surface has an invalid content hash",
        ));
    }
    let directory = cache::Store::Surfaces
        .path()
        .ok_or_else(|| invalid("LiDAR surface cache is not configured"))?
        .join("numeric");
    Ok(directory.join(format!("{}.tif", source.sha256)))
}
fn validate_crop_path(path: &std::path::Path) -> SurfaceResult<()> {
    let directory = path
        .parent()
        .ok_or_else(|| invalid("numeric surface cache directory is missing"))?;
    let canonical_directory = directory
        .canonicalize()
        .map_err(|_| invalid("numeric surface cache directory is missing"))?;
    let canonical = path
        .canonicalize()
        .map_err(|_| invalid("cached numeric surface is missing"))?;
    if canonical.parent() != Some(canonical_directory.as_path()) {
        return Err(invalid(
            "cached numeric surface escapes its managed directory",
        ));
    }
    Ok(())
}
fn load_crop(
    source: &LocalRasterSource,
    role: RasterRole,
    ctx: &ReadContext,
    lease: &crate::engine::disk_cache::CacheLease,
) -> SurfaceResult<LocalRaster> {
    ctx.check()?;
    if source.role != role
        || source.vertical_units != "metres"
        || source.vertical_datum.trim().is_empty()
        || source.vertical_datum.len() > 400
        || source.vertical_offset_m != 0.
        || !source.enabled
    {
        return Err(invalid(
            "cached numeric source metadata has incompatible units, datum, role or offset",
        ));
    }
    let path = crop_path(source)?;
    if path != lease.path() {
        return Err(invalid(
            "cached numeric surface lease belongs to a different cache root",
        ));
    }
    validate_crop_path(&path)?;
    let mut file = crate::offline_verification::open_source(&path)
        .map_err(|_| invalid("cached numeric surface is unavailable"))?;
    let length = file
        .metadata()
        .map_err(|_| invalid("could not inspect cached numeric surface"))?
        .len();
    if length > MAX_BYTES as u64 {
        return Err(too_large(
            "cached numeric TIFF exceeds the encoded byte limit",
        ));
    }
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(length as usize)
        .map_err(|_| too_large("could not allocate cached numeric TIFF"))?;
    let mut chunk = [0u8; 64 * 1024];
    loop {
        ctx.check()?;
        let count = file
            .read(&mut chunk)
            .map_err(|_| invalid("could not read cached numeric surface"))?;
        if count == 0 {
            break;
        }
        if bytes.len().saturating_add(count) > MAX_BYTES {
            return Err(too_large("cached numeric TIFF grew beyond its byte limit"));
        }
        bytes.extend_from_slice(&chunk[..count]);
    }
    if format!("{:x}", Sha256::digest(&bytes)) != source.sha256 {
        return Err(invalid(
            "cached numeric surface content was replaced or corrupted",
        ));
    }
    ctx.check()?;
    let mut limits = Limits::default();
    limits.decoding_buffer_size = MAX_BYTES;
    limits.intermediate_buffer_size = MAX_BYTES;
    let err = |_| invalid("cached numeric surface is not a valid prepared Float32 GeoTIFF");
    let mut decoder = Decoder::new(Cursor::new(bytes))
        .map_err(err)?
        .with_limits(limits);
    let (width, height) = decoder.dimensions().map_err(err)?;
    if width as usize != source.width || height as usize != source.height {
        return Err(invalid("cached numeric surface dimensions changed"));
    }
    let keys = decoder
        .get_tag_u16_vec(Tag::GeoKeyDirectoryTag)
        .map_err(err)?;
    if keys.len() < 4 || keys[0] != 1 || keys.len() != 4 + usize::from(keys[3]) * 4 {
        return Err(invalid("cached numeric TIFF has invalid GeoKeys"));
    }
    let key = |id| {
        keys[4..]
            .as_chunks::<4>()
            .0
            .iter()
            .find(|v| v[0] == id && v[1] == 0 && v[2] == 1)
            .map(|v| v[3])
    };
    if key(1024) != Some(2)
        || key(2048) != Some(4326)
        || key(3072).is_some()
        || key(1025) != Some(1)
        || key(4099) != Some(9001)
    {
        return Err(invalid(
            "cached numeric surface is not WGS84 PixelIsArea in metres",
        ));
    }
    let scale = decoder
        .get_tag_f64_vec(Tag::ModelPixelScaleTag)
        .map_err(err)?;
    let tie = decoder
        .get_tag_f64_vec(Tag::ModelTiepointTag)
        .map_err(err)?;
    if scale.len() != 3
        || tie.len() != 6
        || scale.iter().chain(&tie).any(|v| !v.is_finite())
        || scale[0] <= 0.
        || scale[1] <= 0.
        || tie[0] != 0.
        || tie[1] != 0.
    {
        return Err(invalid("cached numeric surface georeferencing changed"));
    }
    let bounds = RasterBounds {
        west: tie[3],
        east: tie[3] + scale[0] * f64::from(width),
        north: tie[4],
        south: tie[4] - scale[1] * f64::from(height),
    };
    if bounds.west < -180.
        || bounds.east > 180.
        || bounds.south < -90.
        || bounds.north > 90.
        || bounds.west >= bounds.east
        || bounds.south >= bounds.north
    {
        return Err(invalid(
            "cached numeric surface lies outside geographic bounds",
        ));
    }
    for (stored, actual) in [
        (source.bounds.west, bounds.west),
        (source.bounds.east, bounds.east),
        (source.bounds.north, bounds.north),
        (source.bounds.south, bounds.south),
    ] {
        if !stored.is_finite() || (stored - actual).abs() > 1e-10 {
            return Err(invalid("cached numeric surface bounds changed"));
        }
    }
    ctx.check()?;
    let DecodingResult::F32(mut pixels) = decoder.read_image().map_err(err)? else {
        return Err(invalid(
            "cached numeric surface no longer contains Float32 pixels",
        ));
    };
    if pixels.len() != source.width * source.height {
        return Err(invalid("cached numeric surface has an invalid pixel count"));
    }
    for chunk in pixels.chunks_mut(4096) {
        ctx.check()?;
        for value in chunk {
            if !value.is_finite() {
                *value = f32::NAN;
            }
        }
    }
    crate::engine::disk_cache::touch(&path);
    let mut source = source.clone();
    source.cached_path = path.clone();
    source.original_path = path;
    Ok(LocalRaster {
        tile: Arc::new(TerrainTile::from_dense(
            source.bounds,
            source.width,
            source.height,
            pixels,
        )),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn context() -> ReadContext {
        ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: RasterBounds {
                west: -1.,
                east: 1.,
                south: 0.,
                north: 1.,
            },
        }
    }
    fn fixture(role: RasterRole, values: &[f32]) -> LocalRasterSource {
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let mut bytes = Cursor::new(Vec::new());
        {
            let mut encoder = TiffEncoder::new(&mut bytes).unwrap();
            let mut image = encoder.new_image::<Gray32Float>(2, 1).unwrap();
            image
                .encoder()
                .write_tag(
                    Tag::GeoKeyDirectoryTag,
                    &[
                        1u16, 1, 0, 4, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326, 4099, 0, 1,
                        9001,
                    ][..],
                )
                .unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelPixelScaleTag, &[1., 1., 0.][..])
                .unwrap();
            image
                .encoder()
                .write_tag(Tag::ModelTiepointTag, &[0., 0., 0., -1., 1., 0.][..])
                .unwrap();
            image.encoder().write_tag(Tag::GdalNodata, "nan").unwrap();
            image.write_data(values).unwrap();
        }
        let bytes = bytes.into_inner();
        let sha256 = format!("{:x}", Sha256::digest(&bytes));
        let directory = cache::Store::Surfaces.path().unwrap().join("numeric");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join(format!("{sha256}.tif"));
        std::fs::write(&path, &bytes).unwrap();
        LocalRasterSource {
            sha256,
            name: "provider crop".into(),
            cached_path: path.clone(),
            original_path: path,
            role,
            bounds: context().bounds,
            width: 2,
            height: 1,
            vertical_units: "metres".into(),
            vertical_datum: "EPSG:5703".into(),
            vertical_offset_m: 0.,
            enabled: true,
        }
    }
    #[test]
    fn relative_height_restores_without_a_ground_plane_or_local_pair() {
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let height = fixture(RasterRole::ObstructionHeight, &[1.25, f32::NAN]);
        let manifest = SuppliedManifest {
            height,
            ground: None,
            identity: "relative-product:2020".into(),
        };
        let encoded = serde_json::to_vec(&manifest).unwrap();
        let manifest = serde_json::from_slice(&encoded).unwrap();
        let restored = load_supplied(&[manifest], &context()).unwrap();
        assert_eq!(restored.len(), 1);
        assert!(restored[0].pair.is_none());
        assert!(restored[0].ground.is_none());
        assert_eq!(restored[0].height.nearest(0.5, -0.5), Some(1.25));
        assert_eq!(restored[0].height.nearest(0.5, 0.5), None);
    }
    #[test]
    fn restore_scopes_paths_and_verifies_real_content() {
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let mut height = fixture(RasterRole::ObstructionHeight, &[1., 2.]);
        let real_path = height.cached_path.clone();
        height.cached_path = PathBuf::from("outside-cache/secret.tif");
        height.original_path = PathBuf::from("outside-cache/secret.tif");
        let manifest = SuppliedManifest {
            height,
            ground: None,
            identity: "immutable crop".into(),
        };
        let restored = load_supplied(std::slice::from_ref(&manifest), &context()).unwrap();
        assert_eq!(restored[0].height.source.cached_path, real_path);
        std::fs::write(real_path, b"corrupted").unwrap();
        assert_eq!(
            load_supplied(&[manifest], &context()).unwrap_err().code,
            SurfaceErrorCode::SurfaceIncomplete
        );
    }
    #[test]
    fn genuine_ground_is_optional_but_must_match_the_frozen_grid() {
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let height = fixture(RasterRole::ObstructionHeight, &[1.25, 2.]);
        let ground = fixture(RasterRole::SurfaceDtm, &[120., 121.]);
        let mut manifest = SuppliedManifest {
            height,
            ground: Some(ground),
            identity: "numeric pair".into(),
        };
        let restored = load_supplied(std::slice::from_ref(&manifest), &context()).unwrap();
        assert_eq!(
            restored[0].ground.as_ref().unwrap().nearest(0.5, -0.5),
            Some(120.)
        );
        manifest.ground.as_mut().unwrap().bounds.west = -0.9;
        assert!(load_supplied(&[manifest], &context()).is_err());
    }
    #[test]
    fn oversized_or_canceled_restore_stops_before_file_io() {
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        let mut height = fixture(RasterRole::ObstructionHeight, &[1., 2.]);
        height.width = MAX_CELLS + 1;
        let manifest = SuppliedManifest {
            height,
            ground: None,
            identity: "oversized".into(),
        };
        assert_eq!(
            load_supplied(&[manifest], &context()).unwrap_err().code,
            SurfaceErrorCode::SurfaceTooLarge
        );
        let ctx = context();
        ctx.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            load_supplied(&[], &ctx).unwrap_err().code,
            SurfaceErrorCode::Canceled
        );
    }
    #[test]
    fn parent_manifest_roundtrip_preserves_supplied_rasters_and_rejects_missing_or_corrupt_crops() {
        use super::super::{
            CoverageAttribution, GeoBounds, SURFACE_FORMAT, SupportSummary, SurfaceManifest,
            SurfaceSample, load_surface, write_surface_manifest,
        };
        use crate::engine::propagation::GroundPolicy;
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        for with_ground in [false, true] {
            let height = fixture(RasterRole::ObstructionHeight, &[1.25, f32::NAN]);
            let height_path = height.cached_path.clone();
            let ground = with_ground.then(|| fixture(RasterRole::SurfaceDtm, &[120., 121.]));
            let mut manifest = SurfaceManifest {
                format: SURFACE_FORMAT,
                origin_lat: 0.5,
                origin_lon: 0.,
                bearing_rad: 0.,
                resolution_m: 1.,
                source_details: Vec::new(),
                product_identity: [0; 32],
                acquisition_ids: Vec::new(),
                lidar_coverage_fraction: Some(1.),
                catalog_complete: true,
                preparation_report: Default::default(),
                obstruction_files: Vec::new(),
                ground_files: Vec::new(),
                density_files: Vec::new(),
                support_files: Vec::new(),
                support_summary: SupportSummary::default(),
                supplied_surfaces: vec![SuppliedManifest {
                    height,
                    ground,
                    identity: "compiled-survey-2020".into(),
                }],
                source_order: Vec::new(),
                dsm_source: None,
                catalog_source_id: Some("compiled-survey-source".into()),
                catalog_revision: Some([7; 32]),
                remote_selection: Some([9; 32]),
                coverage_ring: vec![(-1., 0.), (1., 0.), (1., 1.), (-1., 1.), (-1., 0.)],
                coverage_rings: Vec::new(),
                request_kind: None,
                attribution: CoverageAttribution::default(),
                bounds: Some(GeoBounds {
                    west: -1.,
                    east: 1.,
                    south: 0.,
                    north: 1.,
                }),
                ordering_digest: None,
                fingerprint: None,
                payload_identity: None,
            };
            manifest.product_identity = manifest.selection_identity();
            let overlay_path = directory.path().join(if with_ground {
                "paired-overlay"
            } else {
                "relative-overlay"
            });
            std::fs::create_dir_all(&overlay_path).unwrap();
            write_surface_manifest(&overlay_path, &manifest).unwrap();
            let overlay =
                load_surface(&overlay_path).expect("supplied-only parent manifest must reload");
            assert_eq!(
                overlay.sample_obstruction_height_with_policy(
                    0.5,
                    -0.5,
                    GroundPolicy::ConservativeV1
                ),
                SurfaceSample::Measured(1.25)
            );
            assert_eq!(
                overlay.sample_obstruction_height_with_policy(
                    0.5,
                    0.5,
                    GroundPolicy::ConservativeV1
                ),
                SurfaceSample::MissingData
            );
            assert_eq!(
                overlay.dsm_elevation_m(0.5, -0.5),
                with_ground.then_some(121.25)
            );
            assert_eq!(
                overlay.catalog_source_id.as_deref(),
                Some("compiled-survey-source")
            );
            assert_eq!(overlay.catalog_revision, Some([7; 32]));
            assert_eq!(overlay.remote_selection, Some([9; 32]));
            assert!(overlay.obstruction.is_empty());
            assert!(overlay.ground.is_empty());
            assert!(overlay.support.is_empty());
            assert!(overlay.density.is_empty());
            assert_eq!(overlay.sample_density(0.5, -0.5), None);
            assert!(
                overlay
                    .support_at(0.5, -0.5, GroundPolicy::ConservativeV1)
                    .is_none()
            );
            assert!(overlay.preparation_report.acquisitions.is_empty());
            assert_eq!(overlay.local_surfaces[0].ground.is_some(), with_ground);
            assert!(overlay.local_surfaces[0].pair.is_none());
            let previous = std::fs::read(overlay_path.join("surface.json")).unwrap();
            let staged = tempfile::tempdir().unwrap();
            manifest.catalog_complete = false;
            manifest.product_identity = manifest.selection_identity();
            write_surface_manifest(staged.path(), &manifest).unwrap();
            let refused = super::super::publish_surface(
                staged.path(),
                &overlay_path,
                &std::sync::atomic::AtomicBool::new(false),
                &|| Ok(()),
            );
            assert_eq!(
                refused.unwrap_err().code,
                SurfaceErrorCode::SurfaceIncomplete,
                "a valid supplied-only previous product is useful coverage"
            );
            assert_eq!(
                std::fs::read(overlay_path.join("surface.json")).unwrap(),
                previous
            );
            assert!(crate::engine::disk_cache::is_leased(&height_path));
            let retained = overlay.clone();
            let first_bytes = super::super::memory::local_surfaces_bytes(&overlay.local_surfaces);
            let duplicates = vec![
                retained.local_surfaces[0].clone(),
                overlay.local_surfaces[0].clone(),
            ];
            assert!(
                super::super::memory::local_surfaces_bytes(&duplicates) < first_bytes * 2,
                "shared raster and lease Arcs must count once"
            );
            drop(duplicates);
            drop(overlay);
            assert!(crate::engine::disk_cache::is_leased(&height_path));
            drop(retained);
            assert!(!crate::engine::disk_cache::is_leased(&height_path));
            std::fs::write(&height_path, b"corrupted").unwrap();
            assert!(load_surface(&overlay_path).is_none());
            std::fs::remove_file(&height_path).unwrap();
            assert!(load_surface(&overlay_path).is_none());
            assert!(!crate::engine::disk_cache::is_leased(&height_path));
        }
    }

    /// One real provider pair over a 64 m square, in an isolated scratch cache.
    /// Discovery, numeric extraction and parent manifest reload use production
    /// paths. Only the first matched pair is paid for when surveys overlap.
    #[test]
    #[ignore = "bounded live MPC DSM/DTM range reads and signing requests"]
    fn live_mpc_numeric_pair_builds_and_warm_manifest_reuses_without_downloads() {
        use super::super::{
            CoverageAttribution, GeoBounds, SURFACE_FORMAT, SupportSummary, SurfaceManifest,
            SurfaceSample, load_surface, write_surface_manifest,
        };
        use crate::engine::{
            lidar::{
                geometry::LocalFrame,
                remote::{AssetKind, discovery, io},
                sources::SourceCatalog,
            },
            propagation::{DsmSource, GroundPolicy},
        };
        let _lock = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let directory = tempfile::tempdir().unwrap();
        let _restore = cache::TestRootRestore::replace(directory.path());
        // Validate the production MPC source and its companion independently
        // of unrelated provider registration work in the wider catalog.
        let mut catalog_json: serde_json::Value = serde_json::from_str(include_str!(concat!(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        catalog_json["sources"]
            .as_array_mut()
            .unwrap()
            .retain(|source| {
                matches!(
                    source["id"].as_str(),
                    Some("microsoft-3dep-dsm" | "microsoft-3dep-dtm")
                )
            });
        catalog_json["states"] = serde_json::json!([]);
        catalog_json["default_source_id"] = serde_json::json!("microsoft-3dep-dsm");
        let catalog = SourceCatalog::parse(&serde_json::to_string(&catalog_json).unwrap()).unwrap();
        let source = catalog.source("microsoft-3dep-dsm").unwrap();
        // MPC currently has this same-survey DSM/DTM tile in the Southwest
        // Florida 2018 acquisition; its STAC record declares metre/NAVD88.
        // Terry Park entrance, as located by Lee County's tourism directory:
        // https://www.visitfortmyers.com/listing/terry-park/45539
        let frame = LocalFrame::centered(26.658656, -81.843878);
        let ring = vec![
            (-32., -32.),
            (32., -32.),
            (32., 32.),
            (-32., 32.),
            (-32., -32.),
        ];
        let area = RequestGeometry {
            frame,
            rings: vec![ring],
            crops: vec![(-32., 32., -32., 32.)],
        };
        let bounds = crate::engine::lidar::remote::area_bounds(&area);
        let ctx = ReadContext {
            resolution_m: None,
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds,
        };
        let start = std::time::Instant::now();
        let before = io::successful_response_bytes();
        let found = discovery::discover_in_catalog(
            source,
            &catalog,
            [bounds.west, bounds.south, bounds.east, bounds.north],
            &ctx,
        )
        .expect("live MPC discovery must return a same-acquisition pair");
        let discovered = found.assets.len();
        let catalog_complete = found.complete && discovered == 1;
        let asset = found
            .assets
            .into_iter()
            .find(|asset| asset.kind == AssetKind::RasterPair && asset.ground.is_some())
            .expect("live discovery must supply a numerical DSM and matching ground");
        eprintln!(
            "live paired raster acquisition: {} / {}",
            asset.acquisition_id, asset.id
        );
        let raster_plan =
            Arc::new(rasters::plan_assets(std::slice::from_ref(&asset), &area, 2., &ctx).unwrap());
        assert_eq!(raster_plan.planning_failures(), 0, "{raster_plan:?}");
        let geographic: Vec<_> = area.rings[0]
            .iter()
            .map(|&(x, y)| {
                let (lat, lon) = frame.inverse(x, y);
                (lon, lat)
            })
            .collect();
        let terminal = |id: &str| crate::engine::lidar::Terminal {
            node_id: id.into(),
            name: id.into(),
            lat: frame.origin_lat,
            lon: frame.origin_lon,
            height_agl_m: 2.,
        };
        let request = crate::engine::lidar::PairRequest {
            label: "live raster".into(),
            a: terminal("a"),
            b: terminal("b"),
            distance_m: 0.,
            corridor_spans: Vec::new(),
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: Some(source.id.clone()),
            catalog_revision: catalog.source_configuration_id(&source.id),
            corridor_half_width_m: 32.,
            surface_context_m: 0.,
            dsm_resolution_m: 2.,
            surface_footprints_only: true,
            clutter_footprints: vec![geographic.clone()],
        };
        let selected_request = Arc::new(crate::engine::lidar::plan::RequestPlan {
            request,
            geometry: area.clone(),
            remote: Some(Arc::new(crate::engine::lidar::remote::Discovery {
                assets: vec![asset.clone()],
                complete: catalog_complete,
                notes: Vec::new(),
            })),
            remote_points: vec![None],
            remote_rasters: vec![Some(raster_plan.clone())],
            coverage: crate::engine::lidar::catalog::CorridorCoverage {
                acquisitions: vec![crate::engine::lidar::catalog::Acquisition {
                    id: asset.acquisition_id.clone(),
                    year: asset.year,
                    ept_url: asset.surface.url.clone(),
                    source: DsmSource::Usgs3dep,
                    rings: vec![geographic],
                    polygons: Vec::new(),
                    point_count: None,
                }],
                covered_fraction: 1.,
                catalog_complete,
            },
            acquisitions: vec![Ok(None)],
        });
        let tiles = crate::engine::lidar::plan::plan_resolved(
            &[
                Some(selected_request.clone()),
                Some(selected_request.clone()),
            ],
            &ctx.cancel,
        )
        .unwrap();
        assert!(
            tiles.missing_tiles() > 0,
            "cold real raster chunks must participate in download planning"
        );
        assert_eq!(tiles.total_tiles(), raster_plan.dependencies().len());
        let selected_bytes = tiles.estimated_point_cloud_bytes;
        let selected_dependencies = tiles.total_tiles();
        let after_plan = io::successful_response_bytes();
        let fetched = crate::engine::lidar::plan::prefetch_for_download_generation(
            &tiles,
            &ctx.cancel,
            ctx.generation,
            |_| {},
        )
        .unwrap();
        assert_eq!(fetched, tiles.missing_tiles());
        let after_prefetch = io::successful_response_bytes();
        let built = build_supplied_planned(&raster_plan, &asset, &area, 2., &ctx)
            .expect("real paired numeric raster build failed");
        let build_bytes = io::successful_response_bytes() - after_prefetch;
        assert!(
            build_bytes <= 2,
            "real raster build downloaded payload after prefetch: {build_bytes}"
        );
        let cold_bytes = io::successful_response_bytes() - before;
        assert!(
            cold_bytes > 0,
            "scratch cache must exercise actual provider responses"
        );
        assert!(
            cold_bytes <= 64 * 1024 * 1024,
            "tiny live pair exceeded its 64 MiB evidence limit: {cold_bytes}"
        );
        let pixels: Vec<_> = built
            .surfaces
            .iter()
            .flat_map(|surface| surface.height.tile.dense_pixels().unwrap().iter().copied())
            .filter(|v| v.is_finite())
            .collect();
        assert!(!pixels.is_empty());
        let minimum = pixels.iter().copied().fold(f32::INFINITY, f32::min);
        let maximum = pixels.iter().copied().fold(f32::NEG_INFINITY, f32::max);
        assert!(
            maximum > 1.,
            "land fixture must contain measurable positive clutter"
        );
        let mean = pixels.iter().map(|v| f64::from(*v)).sum::<f64>() / pixels.len() as f64;
        let selected = selected_request.remote_selection_identity().unwrap();
        let mut manifest = SurfaceManifest {
            format: SURFACE_FORMAT,
            origin_lat: frame.origin_lat,
            origin_lon: frame.origin_lon,
            bearing_rad: 0.,
            resolution_m: 2.,
            source_details: Vec::new(),
            product_identity: [0; 32],
            acquisition_ids: vec![asset.acquisition_id.clone()],
            lidar_coverage_fraction: None,
            catalog_complete,
            preparation_report: crate::engine::lidar::report::PreparationReport {
                acquisitions: vec![crate::engine::lidar::report::AcquisitionReport {
                    acquisition_id: asset.acquisition_id.clone(),
                    nodes: Default::default(),
                    failure: None,
                    requested_bounds: [-32., 32., -32., 32.],
                }],
            },
            obstruction_files: Vec::new(),
            ground_files: Vec::new(),
            density_files: Vec::new(),
            support_files: Vec::new(),
            support_summary: SupportSummary::default(),
            supplied_surfaces: built.manifests,
            source_order: Vec::new(),
            dsm_source: Some(DsmSource::Usgs3dep),
            catalog_source_id: Some(source.id.clone()),
            catalog_revision: catalog.source_configuration_id(&source.id),
            remote_selection: Some(selected),
            coverage_rings: super::super::multipart_coverage(&area.rings, &frame),
            coverage_ring: area.rings[0]
                .iter()
                .map(|&(x, y)| {
                    let (lat, lon) = frame.inverse(x, y);
                    (lon, lat)
                })
                .collect(),
            request_kind: None,
            attribution: CoverageAttribution::default(),
            bounds: Some(GeoBounds {
                west: bounds.west,
                east: bounds.east,
                south: bounds.south,
                north: bounds.north,
            }),
            ordering_digest: None,
            fingerprint: None,
            payload_identity: None,
        };
        manifest.product_identity = manifest.selection_identity();
        let overlay_path = directory.path().join("prepared-live-pair");
        std::fs::create_dir_all(&overlay_path).unwrap();
        write_surface_manifest(&overlay_path, &manifest).unwrap();
        let loaded = load_surface(&overlay_path)
            .expect("production parent loader must restore the real numeric crops");
        assert!(
            loaded.obstruction.is_empty() && loaded.support.is_empty() && loaded.density.is_empty()
        );
        assert!(
            loaded
                .local_surfaces
                .iter()
                .all(|surface| surface.ground.is_some())
        );
        let mut sample = None;
        for surface in &loaded.local_surfaces {
            for (index, value) in surface
                .height
                .tile
                .dense_pixels()
                .unwrap()
                .iter()
                .enumerate()
            {
                if !value.is_finite() || *value != maximum {
                    continue;
                }
                let source = &surface.height.source;
                let lon = source.bounds.west
                    + (index % source.width) as f64 * (source.bounds.east - source.bounds.west)
                        / source.width as f64
                    + 0.5 * (source.bounds.east - source.bounds.west) / source.width as f64;
                let lat = source.bounds.north
                    - (index / source.width) as f64 * (source.bounds.north - source.bounds.south)
                        / source.height as f64
                    - 0.5 * (source.bounds.north - source.bounds.south) / source.height as f64;
                assert_eq!(
                    loaded.sample_obstruction_height_with_policy(
                        lat,
                        lon,
                        GroundPolicy::ConservativeV1
                    ),
                    SurfaceSample::Measured(f64::from(*value))
                );
                sample = Some(
                    serde_json::json!({"lat":lat,"lon":lon,"clutter_m":value,"dsm_elevation_m":loaded.dsm_elevation_m(lat,lon)}),
                );
                break;
            }
            if sample.is_some() {
                break;
            }
        }
        let before_warm = io::successful_response_bytes();
        let warm = crate::engine::download_tracker::with_cached_downloads_only(|| {
            let warm_build = build_supplied_planned(&raster_plan, &asset, &area, 2., &ctx).unwrap();
            assert_eq!(
                warm_build.manifests[0].height.sha256,
                loaded.local_surfaces[0].height.source.sha256
            );
            load_surface(&overlay_path)
        })
        .expect("warm real crop manifest must restore in cache-only mode");
        let warm_bytes = io::successful_response_bytes() - before_warm;
        assert_eq!(warm_bytes, 0);
        assert_eq!(loaded.cache_fingerprint(), warm.cache_fingerprint());
        let report = serde_json::json!({"source_id":source.id,"asset_id":asset.id,"acquisition_id":asset.acquisition_id,"dsm_url":asset.surface.url,"ground_url":asset.ground.as_ref().unwrap().url,"declared_vertical_scale_m":asset.surface.vertical_scale_m,"declared_vertical_datum":asset.surface.vertical_datum,"loaded_vertical_datum":loaded.local_surfaces[0].height.source.vertical_datum,"aoi":[bounds.west,bounds.south,bounds.east,bounds.north],"discovered_pairs":discovered,"selected_pairs":1,"selected_dependencies":selected_dependencies,"selected_compressed_bytes":selected_bytes,"planned_link_requests":2,"shared_dependency_union":tiles.total_tiles(),"response_body_bytes":{"discovery_and_planning":after_plan-before,"prefetch":after_prefetch-after_plan,"build":build_bytes},"crop_count":loaded.local_surfaces.len(),"finite_height_samples":pixels.len(),"height_min_m":minimum,"height_max_m":maximum,"height_mean_m":mean,"sample":sample,"cold_response_bytes":cold_bytes,"warm_response_bytes":warm_bytes,"elapsed_seconds":start.elapsed().as_secs_f64(),"native_point_counts":0,"native_support_planes":0,"native_density_planes":0});
        let report_path = std::path::Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))
            .join("target/test-reports/live-numeric-pair.json");
        std::fs::create_dir_all(report_path.parent().unwrap()).unwrap();
        std::fs::write(&report_path, serde_json::to_vec_pretty(&report).unwrap()).unwrap();
        eprintln!(
            "live numeric pair report: {}\n{}",
            report_path.display(),
            serde_json::to_string(&report).unwrap()
        );
    }
}
