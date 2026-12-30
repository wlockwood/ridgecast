//! Automatic source selection and recovery across provider failures.

use super::*;

#[test]
fn regional_product_order_controls_point_raster_overlap_and_diagnostics() {
    use crate::engine::local_raster::{LocalRaster, LocalRasterSource, RasterRole, RasterSnapshot};
    let mut overlay = (*grid_overlay(3, 3, vec![12.0; 9])).clone();
    let bounds = crate::engine::terrain::RasterBounds {
        west: -0.01,
        south: -0.01,
        east: 0.01,
        north: 0.01,
    };
    let raster = |value, role| {
        RasterSnapshot::new(LocalRaster {
            source: LocalRasterSource {
                sha256: format!("ordered-{value}"),
                name: "ordered fixture".into(),
                original_path: PathBuf::new(),
                cached_path: PathBuf::new(),
                role,
                bounds,
                width: 1,
                height: 1,
                vertical_units: "metres".into(),
                vertical_datum: "fixture".into(),
                vertical_offset_m: 0.0,
                enabled: true,
            },
            tile: Arc::new(crate::engine::terrain::TerrainTile::from_dense(
                bounds,
                1,
                1,
                vec![value],
            )),
        })
    };
    overlay.local_surfaces.push(FrozenLocalSurface {
        priority: 0,
        pair: None,
        height: raster(30.0, RasterRole::ObstructionHeight),
        ground: Some(raster(100.0, RasterRole::SurfaceDtm)),
        leases: Vec::new(),
    });
    overlay.source_order = vec![SurfaceProduct::Native(0), SurfaceProduct::Supplied(0)];
    let regional_points = overlay.clone().with_ordering_digest();
    assert_eq!(regional_points.obstruction_height_m(0.0, 0.0), Some(12.0));
    assert_eq!(regional_points.dsm_elevation_m(0.0, 0.0), Some(12.0));
    assert_eq!(
        regional_points.dsm_and_clutter_m(0.0, 0.0),
        Some((12.0, Some(12.0)))
    );
    assert!(regional_points.local_dsm_and_clutter_m(0.0, 0.0).is_none());
    assert_eq!(
        regional_points.broad_native_dsm_and_clutter_m(0.0, 0.0, 0.1),
        Some((12.0, Some(12.0)))
    );
    assert_eq!(
        regional_points
            .diagnostic_at(0.0, 0.0, GroundPolicy::default(), true)
            .unwrap()
            .origin,
        SurfaceOrigin::NativeLidar
    );
    assert!(
        regional_points
            .support_at(0.0, 0.0, GroundPolicy::default())
            .is_some()
    );

    overlay.source_order.reverse();
    let regional_raster = overlay.clone().with_ordering_digest();
    assert_eq!(regional_raster.obstruction_height_m(0.0, 0.0), Some(30.0));
    assert_eq!(regional_raster.dsm_elevation_m(0.0, 0.0), Some(130.0));
    assert_eq!(
        regional_raster.dsm_and_clutter_m(0.0, 0.0),
        Some((130.0, Some(30.0)))
    );
    assert_eq!(
        regional_raster.local_dsm_and_clutter_m(0.0, 0.0),
        Some((130.0, Some(30.0)))
    );
    assert!(
        regional_raster
            .broad_native_dsm_and_clutter_m(0.0, 0.0, 0.1)
            .is_none()
    );
    assert_eq!(
        regional_raster
            .diagnostic_at(0.0, 0.0, GroundPolicy::default(), true)
            .unwrap()
            .origin,
        SurfaceOrigin::SuppliedRaster
    );
    assert!(
        regional_raster
            .support_at(0.0, 0.0, GroundPolicy::default())
            .is_none()
    );
    assert!(regional_raster.sample_density(0.0, 0.0).is_none());
    assert_ne!(
        regional_points.cache_fingerprint(),
        regional_raster.cache_fingerprint()
    );

    overlay.source_order = vec![SurfaceProduct::Native(0), SurfaceProduct::Supplied(0)];
    overlay.obstruction[0]
        .levels
        .fill(geometry::OBSTRUCTION_NODATA);
    assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(30.0));
    assert!(
        overlay
            .support_at(0.0, 0.0, GroundPolicy::default())
            .is_none()
    );
}

#[test]
fn automatic_two_regional_decode_failures_use_cached_national_las_and_retain_receipts() {
    use crate::engine::lidar::{plan::RequestPlan, sources};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    // The corrupt regional fixture must reach its localhost replacement
    // attempt regardless of the download state left by another test.
    let _offline = RestoreOffline(crate::engine::download_tracker::control_state());
    crate::engine::download_tracker::set_offline(false);
    let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    catalog
        .sources
        .retain(|source| source.id == "usgs-3dep-ept");
    let mut second = catalog.sources[0].clone();
    second.id = "second-regional".into();
    second.name = "Second regional fixture".into();
    second.tier = Some(sources::SourceTier::Regional);
    second.integration.status = "adapter_required".into();
    second.integration.adapter = None;
    second.discovery.r#type = "http_directory".into();
    second.discovery.url = "http://127.0.0.1:9/second-regional/ept.json".into();
    second.discovery.parameters.clear();
    second.delivery.mirrors.clear();
    second.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
    second.quality.horizontal_crs = "EPSG:4326".into();
    second.quality.vertical_units = "meter".into();
    catalog.sources.insert(0, second);
    let base = "http://127.0.0.1:9/second-regional/";
    let header_path = cache::dataset_document_path(base, "ept").unwrap();
    std::fs::create_dir_all(header_path.parent().unwrap()).unwrap();
    std::fs::write(
        header_path,
        br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#,
    )
    .unwrap();
    std::fs::write(
        cache::dataset_document_path(base, "0-0-0-0").unwrap(),
        br#"{"0-0-0-0":2}"#,
    )
    .unwrap();
    assert!(cache::store_tile(base, "0-0-0-0", b"corrupt cached LAZ"));
    catalog.states.clear();
    let _sources = sources::TestCatalogRestore::replace(catalog);
    let native_request = expanded_for_miss(&fixture.plan.requests[0]);
    let mut selected = RequestPlan::resolve(&native_request, &fixture.cancel).unwrap();
    let mut automatic_request = fixture.plan.requests[0].clone();
    automatic_request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
    automatic_request.catalog_revision = sources::snapshot().catalog.request_configuration_id(
        automatic_request.dsm_source,
        automatic_request.catalog_source_id.as_deref(),
    );
    selected.request = expanded_for_miss(&automatic_request);
    let mut prior_selected = selected.clone();
    prior_selected.coverage.catalog_complete = false;
    prior_selected.coverage.acquisitions[0].id = "prior-regional::usable".into();
    selected.coverage.acquisitions[0].id = "broken-regional::missing-survey".into();
    selected.coverage.acquisitions[0].ept_url = fixture
        ._scratch
        .path()
        .join("absent.las")
        .to_string_lossy()
        .into_owned();
    let key = surface_key_for(&automatic_request);
    let generation = crate::engine::download_tracker::cancel_all_generation();
    let prior = load_or_build_planned_once(
        &automatic_request,
        &key,
        &fixture.cancel,
        generation,
        Some(&prior_selected),
        false,
    )
    .unwrap();
    assert!(prior.disk_identity.is_some());
    let manifest_path = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(&key)
        .join("surface.json");
    let prior_manifest = std::fs::read(&manifest_path).unwrap();
    let overlay = load_or_build_planned(
        &automatic_request,
        &key,
        &fixture.cancel,
        generation,
        Some(&selected),
    )
    .unwrap();
    assert_eq!(
        overlay.obstruction_height_m(fixture.source.lat, fixture.source.lon),
        Some(6.0)
    );
    assert!(
        overlay.preparation_report.failed_acquisitions()
            + overlay.preparation_report.failed_nodes()
            >= 2
    );
    assert!(
        overlay
            .acquisition_ids
            .iter()
            .any(|id| id.starts_with("usgs-3dep-ept::"))
    );
    assert_eq!(
        overlay.catalog_source_id.as_deref(),
        Some(sources::AUTOMATIC_SOURCE_ID)
    );
    assert_eq!(overlay.catalog_revision, automatic_request.catalog_revision);
    assert!(!overlay.source_order.is_empty());
    assert!(
        overlay.disk_identity.is_none(),
        "recovered partial result remains in memory"
    );
    assert_eq!(
        std::fs::read(&manifest_path).unwrap(),
        prior_manifest,
        "recovery must preserve the previous useful disk receipt"
    );
    let restored = load_surface(&cache::Store::Surfaces.path().unwrap().join(&key)).unwrap();
    assert!(!restored.source_order.is_empty());
    assert_eq!(restored.acquisition_ids, vec!["prior-regional::usable"]);
    assert_eq!(
        restored.obstruction_height_m(fixture.source.lat, fixture.source.lon),
        Some(6.0)
    );
    let next =
        RequestPlan::resolve(&expanded_for_miss(&automatic_request), &fixture.cancel).unwrap();
    assert!(!next.coverage.catalog_complete);
    assert!(
        next.coverage
            .acquisitions
            .iter()
            .all(|a| a.id.starts_with("usgs-3dep-ept::"))
    );
    let repeated = load_or_build_planned(
        &automatic_request,
        &key,
        &fixture.cancel,
        generation,
        Some(&next),
    )
    .unwrap();
    assert_eq!(repeated.preparation_report.failed_acquisitions(), 0);
    assert!(repeated.disk_identity.is_none());
    assert_eq!(std::fs::read(&manifest_path).unwrap(), prior_manifest);
    assert_eq!(
        repeated.obstruction_height_m(fixture.source.lat, fixture.source.lon),
        Some(6.0)
    );
    assert!(!fixture._catalog.fixture_loaded_catalog());
}

#[test]
fn automatic_healthy_nonrectangular_region_does_not_acquire_national_fallback() {
    use crate::engine::lidar::{plan::RequestPlan, sources};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let native = RequestPlan::resolve(
        &expanded_for_miss(&fixture.plan.requests[0]),
        &fixture.cancel,
    )
    .unwrap();
    let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut national = catalog
        .sources
        .iter()
        .find(|source| source.id == "usgs-3dep-ept")
        .unwrap()
        .clone();
    national.id = "unwanted-national".into();
    national.tier = Some(sources::SourceTier::National);
    national.integration.status = "adapter_required".into();
    national.integration.adapter = None;
    national.discovery.r#type = "http_directory".into();
    national.discovery.parameters.clear();
    national.discovery.url = "http://127.0.0.1:9/unwanted-national/ept.json".into();
    national.delivery.mirrors.clear();
    national.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
    national.quality.horizontal_crs = "EPSG:4326".into();
    national.quality.vertical_units = "meter".into();
    catalog.sources = vec![national];
    catalog.states.clear();
    let _sources = sources::TestCatalogRestore::replace(catalog);
    let base = "http://127.0.0.1:9/unwanted-national/";
    let path = cache::dataset_document_path(base, "ept").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#,
    )
    .unwrap();
    std::fs::write(
        cache::dataset_document_path(base, "0-0-0-0").unwrap(),
        br#"{"0-0-0-0":2}"#,
    )
    .unwrap();
    let mut request = fixture.plan.requests[0].clone();
    request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
    request.catalog_revision = sources::snapshot()
        .catalog
        .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
    request.surface_context_m = 0.0;
    request.surface_footprints_only = true;
    let frame = native.geometry.frame;
    request.clutter_footprints = vec![
        vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
            .into_iter()
            .map(|(x, y)| {
                let (lat, lon) = frame.inverse(x, y);
                (lon, lat)
            })
            .collect(),
    ];
    let geometry = geometry::RequestGeometry::from_request(&request).unwrap();
    let mut selected = native;
    selected.request = request.clone();
    selected.geometry = geometry;
    selected.coverage.acquisitions[0].id = "healthy-regional::local".into();
    let key = surface_key_for(&request);
    let overlay = load_or_build_planned(
        &request,
        &key,
        &fixture.cancel,
        crate::engine::download_tracker::cancel_all_generation(),
        Some(&selected),
    )
    .unwrap();
    assert!(
        overlay.support_summary.conservative_usable_cells < overlay.support_summary.cells,
        "fixture must contain intentionally masked exterior pixels"
    );
    assert_eq!(overlay.acquisition_ids, vec!["healthy-regional::local"]);
    assert_eq!(overlay.preparation_report.failed_acquisitions(), 0);
}

#[test]
fn automatic_ground_fallback_uses_captured_conservative_policy_on_cohort_workers() {
    use crate::engine::lidar::{plan::RequestPlan, sources};
    use crate::engine::propagation;
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let national_path = fixture._scratch.path().join("classified-national.las");
    std::fs::copy(&fixture.path, &national_path).unwrap();
    let mut selected = RequestPlan::resolve(
        &expanded_for_miss(&fixture.plan.requests[0]),
        &fixture.cancel,
    )
    .unwrap();
    replace_fixture_with_roof_only(&fixture);
    let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    catalog
        .sources
        .retain(|source| source.id == "usgs-3dep-ept");
    catalog.states.clear();
    let _sources = sources::TestCatalogRestore::replace(catalog);
    let mut request = fixture.plan.requests[0].clone();
    request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
    request.catalog_revision = sources::snapshot()
        .catalog
        .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
    request.surface_context_m = 0.0;
    request.surface_footprints_only = true;
    let frame = selected.geometry.frame;
    request.clutter_footprints = vec![
        vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
            .into_iter()
            .map(|(x, y)| {
                let (lat, lon) = frame.inverse(x, y);
                (lon, lat)
            })
            .collect(),
    ];
    let mut national_request = request.clone();
    national_request.catalog_source_id = None;
    national_request.catalog_revision = None;
    let mut national = selected.coverage.acquisitions[0].clone();
    national.id = "classified-national".into();
    national.ept_url = national_path.to_string_lossy().into_owned();
    cache::store_catalog(
        &cache::catalog_key(&national_request),
        &cache::CatalogEntry {
            complete: true,
            acquisitions: vec![national],
        },
    );
    selected.request = request.clone();
    selected.geometry = geometry::RequestGeometry::from_request(&request).unwrap();
    selected.coverage.acquisitions[0].id = "estimated-regional::roof-only".into();
    let _restore = RestorePropagation(propagation::settings());
    let mut live = fixture.settings.clone();
    live.itm_dsm.ground_policy = GroundPolicy::LegacyMinimumReturnV1;
    propagation::configure(live);
    let mut plan = fixture.plan.clone();
    plan.requests = vec![request];
    plan.settings.itm_dsm.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
    plan.settings.itm_dsm.ground_policy = GroundPolicy::ConservativeV1;
    plan.resolved = Some(vec![ResolvedSurfaceRequest {
        surface: None,
        cached: Vec::new(),
        resource_limited: false,
        build: Some(Ok(Arc::new(selected))),
    }]);
    let context = plan.prepare(&fixture.cancel, true).unwrap();
    assert!(
        context.overlays.iter().any(|overlay| overlay
            .acquisition_ids
            .iter()
            .any(|id| id.starts_with("usgs-3dep-ept::"))),
        "captured conservative policy must reject regional estimated ground and acquire classified national fallback"
    );
    assert_eq!(
        sample_overlays_with_policy(
            context.overlays(),
            frame.origin_lat,
            frame.origin_lon,
            GroundPolicy::ConservativeV1
        ),
        SurfaceSample::Measured(6.0)
    );
    assert_eq!(
        propagation::settings().itm_dsm.ground_policy,
        GroundPolicy::LegacyMinimumReturnV1
    );
}

#[test]
fn automatic_recovery_stops_before_national_bytes_when_another_region_covers() {
    use crate::engine::lidar::{plan::RequestPlan, sources};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let mut selected = RequestPlan::resolve(
        &expanded_for_miss(&fixture.plan.requests[0]),
        &fixture.cancel,
    )
    .unwrap();
    let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    catalog
        .sources
        .retain(|source| source.id == "usgs-3dep-ept");
    catalog.states.clear();
    catalog.sources[0].tier = Some(sources::SourceTier::Regional);
    let mut national = catalog.sources[0].clone();
    national.id = "numerical-national-trap".into();
    national.name = "Unused national trap".into();
    national.tier = Some(sources::SourceTier::National);
    national.integration.status = "adapter_required".into();
    national.integration.adapter = None;
    national.discovery.r#type = "http_directory".into();
    national.discovery.parameters.clear();
    national.discovery.url = "http://127.0.0.1:9/numerical-national-trap/ept.json".into();
    national.delivery.mirrors.clear();
    national.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
    national.quality.horizontal_crs = "EPSG:4326".into();
    national.quality.vertical_units = "meter".into();
    catalog.sources.push(national);
    let _sources = sources::TestCatalogRestore::replace(catalog);
    let base = "http://127.0.0.1:9/numerical-national-trap/";
    let path = cache::dataset_document_path(base, "ept").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        path,
        br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#,
    )
    .unwrap();
    std::fs::write(
        cache::dataset_document_path(base, "0-0-0-0").unwrap(),
        br#"{"0-0-0-0":2}"#,
    )
    .unwrap();
    assert!(cache::store_tile(
        base,
        "0-0-0-0",
        b"do not decode national bytes"
    ));
    let mut request = fixture.plan.requests[0].clone();
    request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
    request.catalog_revision = sources::snapshot()
        .catalog
        .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
    request.surface_context_m = 0.0;
    request.surface_footprints_only = true;
    let frame = selected.geometry.frame;
    request.clutter_footprints = vec![
        vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
            .into_iter()
            .map(|(x, y)| {
                let (lat, lon) = frame.inverse(x, y);
                (lon, lat)
            })
            .collect(),
    ];
    let mut regional_request = request.clone();
    regional_request.catalog_source_id = None;
    regional_request.catalog_revision = None;
    let mut regional = selected.coverage.acquisitions[0].clone();
    regional.id = "healthy-second-region".into();
    cache::store_catalog(
        &cache::catalog_key(&regional_request),
        &cache::CatalogEntry {
            complete: true,
            acquisitions: vec![regional],
        },
    );
    selected.request = request.clone();
    selected.geometry = geometry::RequestGeometry::from_request(&request).unwrap();
    selected.coverage.acquisitions[0].id = "failed-first-region::missing".into();
    selected.coverage.acquisitions[0].ept_url = fixture
        ._scratch
        .path()
        .join("missing-first.las")
        .to_string_lossy()
        .into_owned();
    let overlay = load_or_build_planned(
        &request,
        &surface_key_for(&request),
        &fixture.cancel,
        crate::engine::download_tracker::cancel_all_generation(),
        Some(&selected),
    )
    .unwrap();
    assert_eq!(
        overlay.acquisition_ids,
        vec![
            "failed-first-region::missing",
            "usgs-3dep-ept::healthy-second-region"
        ]
    );
    assert_eq!(overlay.preparation_report.failed_acquisitions(), 1);
    assert_eq!(
        cache::read_tile(base, "0-0-0-0").unwrap().unwrap().bytes,
        b"do not decode national bytes"
    );
    assert_eq!(
        overlay.obstruction_height_m(frame.origin_lat, frame.origin_lon),
        Some(6.0)
    );
}
