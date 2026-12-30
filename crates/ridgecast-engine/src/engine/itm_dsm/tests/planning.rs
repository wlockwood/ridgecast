//! Frozen plans, geometric reuse, worker admission, and cancellation.

use super::*;

#[test]
fn coverage_node_plan_preserves_frozen_geometry_settings_and_generation() {
    let settings = crate::engine::propagation::PropagationSettings::default();
    let a = Site {
        id: 1,
        name: "A".into(),
        lat: 43.25,
        lon: -78.75,
    };
    let b = Site {
        id: 1,
        name: "Moved A".into(),
        lat: 43.26,
        lon: -78.74,
    };
    let ring = |site: &Site| {
        vec![vec![
            (site.lat, site.lon),
            (site.lat + 0.001, site.lon),
            (site.lat + 0.001, site.lon + 0.001),
            (site.lat, site.lon),
        ]]
    };
    let plan = SurfacePlan {
        settings: settings.clone(),
        footprint_inputs_complete: true,
        incomplete_footprint_sites: Vec::new(),
        requests: vec![
            blob_request_for(&a, ring(&a), &settings.itm_dsm),
            blob_request_for(&b, ring(&b), &settings.itm_dsm),
        ],
        links: Vec::new(),
        owners: vec![vec![a.id], vec![b.id]],
        download_generation: 77,
        resolved: None,
        input_error: None,
    };
    let node = plan.for_node(&b);
    assert_eq!(node.requests.len(), 1);
    assert_eq!(node.requests[0].a.lat, b.lat);
    assert_eq!(node.requests[0].a.lon, b.lon);
    assert_eq!(
        node.requests[0].clutter_footprints,
        plan.requests[1].clutter_footprints
    );
    assert_eq!(node.settings, settings);
    assert_eq!(node.download_generation, 77);
    assert_eq!(plan.requests.len(), 2);
}

#[test]
fn planned_corridor_survives_unrelated_planning_and_rejects_moved_ids() {
    let a = Site {
        id: 81001,
        name: "A".into(),
        lat: 0.0,
        lon: 0.0,
    };
    let b = Site {
        id: 81002,
        name: "B".into(),
        lat: 0.0,
        lon: 0.001,
    };
    let settings = crate::engine::propagation::PropagationSettings {
        itm_dsm: crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            link_corridors: true,
            ..Default::default()
        },
        ..Default::default()
    };
    let land_cover = crate::engine::landcover::LandCoverManager::new(Some(std::env::temp_dir()));
    let cancel = Arc::new(AtomicBool::new(false));
    let plan = SurfacePlan::new(
        &[],
        &[PlannedLink {
            a: a.clone(),
            b: b.clone(),
            obstructable_spans: vec![(0.0, 0.2)],
        }],
        &land_cover,
        &settings,
        &cancel,
    );
    let original_key = surface_key_for(&plan.requests[0]);
    let mut moved = b.clone();
    moved.lon = 1.0;
    let moved_request = link_request_for(&a, &moved, vec![(0.0, 0.2)], &settings).unwrap();
    assert_ne!(
        surface_key_for(&moved_request),
        original_key,
        "moved IDs must not inherit another corridor"
    );
    let reverse = link_request_for(&b, &a, vec![(0.8, 1.0)], &settings).unwrap();
    assert_eq!(surface_key_for(&reverse), original_key);
    let coverage = SurfacePlan::new(&[], &[], &land_cover, &settings, &cancel);
    assert!(coverage.plan(&cancel).is_none());
    assert_eq!(
        surface_key_for(&plan.requests[0]),
        original_key,
        "coverage planning must not hide a narrow corridor"
    );
    assert_eq!(plan.requests[0].corridor_spans, vec![(0.0, 0.2)]);
}

#[test]
fn metric_plan_retains_catalog_decision_and_warm_hit_after_eviction() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let request = &fixture.plan.requests[0];
    // Changing the catalog after preflight cannot change this execution.
    cache::store_catalog(
        &cache::catalog_key(request),
        &cache::CatalogEntry {
            complete: true,
            acquisitions: Vec::new(),
        },
    );
    let cold = frozen.prepare(&fixture.cancel, true).unwrap();
    assert!(!cold.overlays().is_empty());
    assert!(
        cold.plan.resolved.is_none(),
        "published context must retain only admitted final rasters"
    );
    let warm = fixture.plan.resolve(&fixture.cancel, true);
    let expected = warm.resolved.as_ref().unwrap()[0]
        .surface
        .as_ref()
        .unwrap()
        .clone();
    remove_test_surface(&surface_key_for(request));
    INDEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .clear();
    std::fs::remove_file(&fixture.path).unwrap();
    let restored = warm.prepare(&fixture.cancel, true).unwrap();
    assert!(
        restored
            .overlays()
            .iter()
            .any(|overlay| Arc::ptr_eq(overlay, &expected))
    );
    assert_eq!(restored.cache_misses, 0);
}

#[test]
fn metric_plan_invalid_request_is_structured_and_dateline_bounds_are_local() {
    let mut request = unlabeled_request(
        ("a".into(), 0.0, 0.0),
        ("b".into(), 0.0, 0.001),
        3.0,
        Vec::new(),
        &Default::default(),
    );
    request.a.lon = f64::INFINITY;
    assert_eq!(
        catalog::resolve(&request, &Arc::new(AtomicBool::new(false)))
            .unwrap_err()
            .code,
        SurfaceErrorCode::SurfaceIncomplete
    );
    assert_eq!(cache::catalog_key(&request), "invalid-catalog-request");
    assert!(geometry::RequestGeometry::from_request(&request).is_err());
    let crossing = GeoBounds {
        west: 179.9,
        east: -179.9,
        south: -1.0,
        north: 1.0,
    };
    assert!(crossing.contains(GeoBounds {
        west: -179.99,
        east: -179.98,
        south: 0.0,
        north: 0.1
    }));
    assert!(crossing.intersects(GeoBounds {
        west: 179.95,
        east: 180.0,
        south: 0.0,
        north: 0.1
    }));
    assert!(!crossing.intersects(GeoBounds {
        west: -1.0,
        east: 1.0,
        south: 0.0,
        north: 0.1
    }));
    assert!(geo_bounds_area(crossing) < 1.0);
}

#[test]
fn metric_plan_expanded_miss_persists_exact_ept_selection_and_rejects_tampering() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture();
    let site = Site::new(&fixture.source);
    let frame = geometry::LocalFrame::centered(site.lat, site.lon);
    let ring = ring_to_wgs84(
        &[
            (-5.0, -5.0),
            (5.0, -5.0),
            (5.0, 5.0),
            (-5.0, 5.0),
            (-5.0, -5.0),
        ],
        &frame,
    );
    fixture.plan.requests = vec![blob_request_for(
        &site,
        vec![ring],
        &fixture.settings.itm_dsm,
    )];
    fixture.plan.owners = vec![vec![site.id]];
    let asked = &fixture.plan.requests[0];
    let expanded = expanded_for_miss(asked);
    let asked_geometry = geometry::RequestGeometry::from_request(asked).unwrap();
    let expanded_geometry = geometry::RequestGeometry::from_request(&expanded).unwrap();
    assert_ne!(asked_geometry.rings, expanded_geometry.rings);
    let base = "http://127.0.0.1:9/frozen-expanded/";
    let header_path = cache::dataset_document_path(base, "ept").unwrap();
    std::fs::create_dir_all(header_path.parent().unwrap()).unwrap();
    let header = serde_json::json!({"bounds":[site.lon-0.02,site.lat-0.02,0.0,site.lon+0.02,site.lat+0.02,0.04],"points":3362,"span":1,"srs":{"horizontal":"4326"}});
    std::fs::write(&header_path, serde_json::to_vec(&header).unwrap()).unwrap();
    let hierarchy = cache::dataset_document_path(base, "0-0-0-0").unwrap();
    // These equally sized cells cover both the authored and expanded crop.
    // The independent requested-geometry plan must contain fewer of them.
    let mut nodes = std::collections::BTreeMap::new();
    nodes.insert("0-0-0-0".to_owned(), 3362u64);
    for x in 8..24 {
        for y in 8..24 {
            nodes.insert(format!("5-{x}-{y}-0"), 0);
        }
    }
    // Only the outside cell is populated; its coordinates are found from
    // actual geometry so the assertion does not depend on a snap-grid phase.
    let mut outside = None;
    for x in 8..24 {
        for y in 8..24 {
            let lon = site.lon - 0.02 + (x as f64 + 0.5) * 0.04 / 32.0;
            let lat = site.lat - 0.02 + (y as f64 + 0.5) * 0.04 / 32.0;
            let a = asked_geometry.frame.forward(lat, lon);
            let e = expanded_geometry.frame.forward(lat, lon);
            if !geometry::point_in_ring(&asked_geometry.rings[0], a)
                && geometry::point_in_ring(&expanded_geometry.rings[0], e)
            {
                outside = Some(format!("5-{x}-{y}-0"));
            }
        }
    }
    let outside = outside.expect("expanded crop includes a distinct EPT cell");
    nodes.insert(outside.clone(), 3362);
    for z in 0..5000 {
        nodes.insert(format!("13-4096-4096-{z}"), 1);
    }
    std::fs::write(&hierarchy, serde_json::to_vec(&nodes).unwrap()).unwrap();
    let body = std::fs::read(&fixture.path).unwrap();
    for key in ["0-0-0-0", &outside] {
        std::fs::write(cache::tile_path(base, key).unwrap(), &body).unwrap();
    }
    let acquisition = catalog::Acquisition {
        id: "frozen-ept-2026".into(),
        year: 2026,
        ept_url: format!("{base}ept.json"),
        source: asked.dsm_source,
        point_count: None,
        polygons: Vec::new(),
        rings: vec![fixture_rectangle(&fixture.source, &fixture.target, false)],
    };
    for request in [asked, &expanded] {
        cache::store_catalog(
            &cache::catalog_key(request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: vec![acquisition.clone()],
            },
        );
    }
    let direct = surface_extract::plan_tiles(
        &acquisition.ept_url,
        &asked_geometry.frame,
        &asked_geometry.rings,
        &asked_geometry.crops,
        asked.dsm_resolution_m,
        &fixture.cancel,
    )
    .unwrap();
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let build = frozen.resolved.as_ref().unwrap()[0]
        .build
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert_eq!(build.geometry, expanded_geometry);
    let selected = build.acquisitions[0].as_ref().unwrap().as_ref().unwrap();
    assert!(selected.tiles.iter().any(|node| node.key == outside));
    assert!(
        selected.tiles.len() > direct.tiles.len(),
        "prefetch must include expanded-only dependencies"
    );
    let network = frozen.plan(&fixture.cancel).unwrap();
    assert_eq!(network.tiles.total_tiles(), selected.tiles.len());
    let partition = frozen.for_node(&site);
    assert!(Arc::ptr_eq(
        partition.resolved.as_ref().unwrap()[0]
            .build
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap(),
        build
    ));
    std::fs::write(&header_path, b"changed header").unwrap();
    std::fs::write(&hierarchy, b"changed hierarchy").unwrap();
    cache::store_catalog(
        &cache::catalog_key(&expanded),
        &cache::CatalogEntry {
            complete: true,
            acquisitions: Vec::new(),
        },
    );
    let cold = partition.prepare(&fixture.cancel, true).unwrap();
    let surface = cold
        .overlays()
        .first()
        .expect("frozen source must prepare after metadata changes");
    assert_eq!(surface.source_details, vec![selected.detail.clone()]);
    assert!(
        selected.detail.budget_fallback.is_some(),
        "coarser input choice must survive publication"
    );
    assert_eq!(
        surface.preparation_report.acquisitions[0]
            .nodes
            .selected_nodes,
        selected.tiles.len() as u64
    );
    let text = cold
        .status((site.lat, site.lon), (site.lat, site.lon), 5)
        .to_string();
    assert!(
        text.contains("grid") && text.contains("finest populated"),
        "{text}"
    );
    let key = surface_key_for(asked);
    let _cleanup = TestSurfaceCleanup(key.clone());
    let directory = cache::Store::Surfaces.path().unwrap().join(&key);
    let loaded = load_surface(&directory).unwrap();
    assert_eq!(loaded.source_details, surface.source_details);
    assert_eq!(loaded.ordering_digest, surface.ordering_digest);
    let manifest_path = directory.join("surface.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
    manifest["source_details"][0]["selected_source_spacing_m"] = serde_json::json!(12345.0);
    std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    assert!(
        load_surface(&directory).is_none(),
        "changed provenance cannot reuse old product identity"
    );
}

#[test]
fn metric_plan_invalid_inputs_never_reuse_or_write_a_sentinel_cache_entry() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let sentinel = "invalid-surface-request";
    let _cleanup = TestSurfaceCleanup(sentinel.into());
    SURFACES.lock().unwrap_or_else(|e| e.into_inner()).insert(
        sentinel.into(),
        Arc::new(overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[6.0; 9]))),
    );
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
        for field in 0..5 {
            let mut request = fixture.plan.requests[0].clone();
            match field {
                0 => request.a.lon = value,
                1 => request.b.lat = value,
                2 => request.corridor_half_width_m = value,
                3 => request.surface_context_m = value,
                _ => request.dsm_resolution_m = value,
            }
            assert!(lookup_public_memory(&request).is_none());
            assert!(lookup_public(&request).is_none());
            let error = prepare_cancellable_result(
                &request,
                &fixture.settings,
                &fixture.cancel,
                crate::engine::download_tracker::current_download_generation(),
            )
            .unwrap_err();
            assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
            assert!(catalog::resolve(&request, &fixture.cancel).is_err());
            assert_eq!(surface_key_for(&request), sentinel);
            assert!(
                !cache::Store::Surfaces
                    .path()
                    .unwrap()
                    .join(sentinel)
                    .exists()
            );
        }
    }
    cache::store_catalog(
        "invalid-catalog-request",
        &cache::CatalogEntry {
            complete: true,
            acquisitions: Vec::new(),
        },
    );
    assert!(cache::load_catalog("invalid-catalog-request").is_none());
    let mut site = Site::new(&fixture.source);
    site.lon = f64::INFINITY;
    assert!(prepare_node_blob(&site, &fixture.land_cover).is_none());
    assert!(restore_cached_node_blob(&site, &fixture.land_cover).is_none());
    assert!(cached_node_blob(&site, &fixture.land_cover).is_none());
}

#[test]
fn metric_plan_dateline_cached_context_samples_short_path_and_node_partition() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture();
    let asked = unlabeled_request(
        ("west".into(), 0.0, 179.9996),
        ("east".into(), 0.0, -179.9996),
        3.0,
        Vec::new(),
        &fixture.settings.itm_dsm,
    );
    let geometry = geometry::RequestGeometry::from_request(&asked).unwrap();
    let bounds = bounds_for_rings(&geometry.rings, &geometry.frame).unwrap();
    assert!(bounds.west > bounds.east);
    assert!(bounds.longitude_width() < 0.002);
    let mut surface = overlay_of(obstruction_raster(5, 101, -2.0, 50.0, &[6.0; 505]));
    surface.frame = geometry.frame;
    surface.bounds = bounds;
    surface.coverage_ring = ring_to_wgs84(&geometry.rings[0], &geometry.frame);
    let key = surface_key_for(&asked);
    let _cleanup = TestSurfaceCleanup(key.clone());
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, Arc::new(surface));
    fixture.plan.requests = vec![asked.clone()];
    let frozen = fixture.plan.resolve(&fixture.cancel, false);
    let context = frozen.prepare(&fixture.cancel, false).unwrap();
    let status = context.status((asked.a.lat, asked.a.lon), (asked.b.lat, asked.b.lon), 9);
    assert_eq!(status.policy_usable_probes, status.total_probes, "{status}");
    assert!(
        context
            .overlays_for_path((0.0, 179.9996), (0.0, -179.9996))
            .len()
            == 1
    );
    let site = Site {
        id: 57,
        name: "dateline".into(),
        lat: 0.0,
        lon: 179.999999,
    };
    let ring = vec![
        (179.9999, -0.0001),
        (-179.9999, -0.0001),
        (-179.9999, 0.0001),
        (179.9999, 0.0001),
        (179.9999, -0.0001),
    ];
    fixture.plan.requests = vec![blob_request_for(
        &site,
        vec![ring],
        &fixture.settings.itm_dsm,
    )];
    fixture.plan.owners = vec![vec![site.id]];
    assert!(fixture.plan.requests[0].validate().is_ok());
    assert_eq!(
        fixture.plan.for_node(&site).requests.len(),
        1,
        "normalized synthetic endpoint must not lose its owner"
    );
}

#[test]
fn metric_cache_multispan_rejects_missing_polygon() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture_with_span(0.001);
    let catalog = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
    fixture.plan.requests[0].corridor_spans = vec![(0.0, 0.2), (0.8, 1.0)];
    cache::store_catalog(&cache::catalog_key(&fixture.plan.requests[0]), &catalog);
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let _segmented = TestSurfaceCleanup(surface_key_for(&frozen.requests[0]));
    let context = frozen.prepare(&fixture.cancel, true).unwrap();
    assert!(!context.overlays().is_empty());
    let mut missing = frozen.requests[0].clone();
    missing.corridor_spans = vec![(0.02, 0.18), (0.4, 0.6)];
    // A bounding box may be slightly larger than the polygons it indexes.
    // It must not stand in for checking the later requested polygons.
    let mut surface = (*context.overlays()[0]).clone();
    surface.bounds.north += 0.00001;
    surface.bounds.south -= 0.00001;
    let surface = Arc::new(surface);
    let key = surface_key_for(&frozen.requests[0]);
    index_surface(
        &key,
        &cache::Store::Surfaces.path().unwrap().join(&key),
        &surface,
    );
    SURFACES.lock().unwrap().insert(key, surface);
    assert!(
        lookup_public_memory(&missing).is_none(),
        "accepted an unprepared second polygon"
    );
    assert!(covering_surface(&missing, ReusePolicy::Complete).is_none());
}

#[test]
fn metric_cache_multispan_reuses_later_polygon_after_restart() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture_with_span(0.001);
    let catalog = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
    fixture.plan.requests[0].corridor_spans = vec![(0.0, 0.2), (0.8, 1.0)];
    cache::store_catalog(&cache::catalog_key(&fixture.plan.requests[0]), &catalog);
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let _segmented = TestSurfaceCleanup(surface_key_for(&frozen.requests[0]));
    let context = frozen.prepare(&fixture.cancel, true).unwrap();
    assert!(!context.overlays().is_empty());
    let mut later = frozen.requests[0].clone();
    later.corridor_spans = vec![(0.82, 0.98)];
    assert!(
        lookup_public_memory(&later).is_some(),
        "lost the prepared second polygon"
    );
    drop(context);
    remove_test_surface(&surface_key_for(&frozen.requests[0]));
    *INDEX.lock().unwrap_or_else(|e| e.into_inner()) = SurfaceIndex::default();
    std::fs::remove_file(&fixture.path).unwrap();
    assert!(
        covering_surface(&later, ReusePolicy::Complete).is_some(),
        "restart lost the second polygon"
    );
    let mut changed = fixture.plan.clone();
    changed.requests = vec![later];
    let reused = changed.resolve(&fixture.cancel, true);
    let entry = &reused.resolved.as_ref().unwrap()[0];
    assert!(entry.surface.is_some() && entry.build.is_none());
}

#[test]
fn metric_cache_primary_hit_precedes_optional_fragments() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let context = frozen.prepare(&fixture.cancel, true).unwrap();
    let primary = context.overlays()[0].clone();
    assert!(primary.decoded_bytes() < 1024 * 1024);
    const PIN_LIMIT: u64 = 144 * 1024 * 1024;
    let key = surface_key_for(&frozen.requests[0]);
    let directory = cache::Store::Surfaces.path().unwrap().join(&key);
    assert!(
        surface_extract::memory::with_available(PIN_LIMIT, || load_surface(&directory)).is_some(),
        "primary must fit by itself, including codec workspace"
    );
    let mut fragment = overlay_of(obstruction_raster(
        1024,
        1024,
        0.0,
        1.0,
        &vec![6.0; 1024 * 1024],
    ));
    fragment.bounds = primary.bounds;
    fragment.bounds.north = (fragment.bounds.north + fragment.bounds.south) * 0.5;
    fragment.bounds.east = (fragment.bounds.east + fragment.bounds.west) * 0.5;
    fragment.dsm_source = primary.dsm_source;
    fragment.catalog_source_id = primary.catalog_source_id.clone();
    fragment.catalog_revision = primary.catalog_revision;
    fragment.resolution_m = primary.resolution_m;
    let _cleanup = TestSurfaceCleanup("optional-fragment".into());
    index_surface(
        "optional-fragment",
        &fixture._scratch.path().join("fragment"),
        &fragment,
    );
    SURFACES
        .lock()
        .unwrap()
        .insert("optional-fragment".into(), Arc::new(fragment));
    drop(primary);
    drop(context);
    remove_test_surface(&surface_key_for(&frozen.requests[0]));
    let reused = fixture
        .plan
        .resolve_with_pin_limit(&fixture.cancel, true, PIN_LIMIT);
    let entry = &reused.resolved.as_ref().unwrap()[0];
    assert!(
        entry.surface.is_some(),
        "optional fragments crowded out the complete disk hit"
    );
    assert!(entry.build.is_none());
}

#[test]
fn metric_cache_primary_hit_retains_hole_filling_overlap() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let context = frozen.prepare(&fixture.cancel, true).unwrap();
    let mut primary = (*context.overlays()[0]).clone();
    let mut fragment = primary.clone();
    fragment.coverage_ring.clear(); // A legacy overlap, not a containing hit.
    for raster in &mut primary.obstruction {
        raster.levels.fill(geometry::OBSTRUCTION_NODATA);
    }
    let lat = (fixture.source.lat + fixture.target.lat) * 0.5;
    let lon = (fixture.source.lon + fixture.target.lon) * 0.5;
    assert_eq!(
        primary.sample_obstruction_height(lat, lon),
        SurfaceSample::MissingData
    );
    assert_eq!(
        fragment.sample_obstruction_height(lat, lon),
        SurfaceSample::Measured(6.0)
    );
    let _cleanup = TestSurfaceCleanup("hole-filling-fragment".into());
    let key = surface_key_for(&frozen.requests[0]);
    {
        let mut surfaces = SURFACES.lock().unwrap();
        surfaces.insert(key, Arc::new(primary.with_ordering_digest()));
        surfaces.insert(
            "hole-filling-fragment".into(),
            Arc::new(fragment.with_ordering_digest()),
        );
    }
    let reused = fixture.plan.resolve(&fixture.cancel, true);
    let entry = &reused.resolved.as_ref().unwrap()[0];
    assert!(entry.surface.is_some() && entry.build.is_none());
    let prepared = reused.prepare(&fixture.cancel, true).unwrap();
    assert_eq!(
        sample_overlays(prepared.overlays(), lat, lon),
        SurfaceSample::Measured(6.0)
    );
}

#[test]
fn metric_cache_polygon_boundary_tolerance_is_a_distance() {
    let triangle = vec![(0., 0.), (0.001, 0.001), (0.001, 0.), (0., 0.)];
    let outside = vec![
        (0.00045, 0.0004505),
        (0.00055, 0.0005505),
        (0.00055, 0.0005508),
        (0.00045, 0.0004508),
        (0.00045, 0.0004505),
    ];
    assert!(
        !coverage_contains(&triangle, &[], &[outside]),
        "a 5e-7 degree gap exceeds the 1e-9 degree boundary tolerance"
    );
}

#[test]
fn metric_cache_polygon_proof_checks_concavity_dateline_and_gaps() {
    let concave = vec![
        (0., 0.),
        (4., 0.),
        (4., 4.),
        (3., 4.),
        (3., 1.),
        (2., 1.),
        (2., 4.),
        (0., 4.),
        (0., 0.),
    ];
    let crossing = vec![(1., 2.), (3.5, 2.), (3.5, 3.), (1., 3.), (1., 2.)];
    assert!(
        crossing
            .iter()
            .all(|&p| point_in_ring_inclusive(&concave, p))
    );
    assert!(!coverage_contains(&concave, &[], &[crossing]));
    let rectangle = |west, east| {
        vec![
            (west, -1.),
            (east, -1.),
            (east, 1.),
            (west, 1.),
            (west, -1.),
        ]
    };
    assert!(!coverage_contains(
        &[],
        &[rectangle(0., 1.), rectangle(2., 3.)],
        &[rectangle(0.2, 2.8)]
    ));
    assert!(coverage_contains(
        &rectangle(179.98, -179.98),
        &[],
        &[rectangle(179.99, -179.99)]
    ));
    let mut subdivided = vec![(0., 0.)];
    subdivided.extend((1..2_000).map(|i| (f64::from(i) / 2_000., 0.)));
    subdivided.extend([(1., 0.), (1., 1.), (0., 1.), (0., 0.)]);
    let along_edge = vec![(0.1, 0.), (0.9, 0.), (0.9, 0.9), (0.1, 0.9), (0.1, 0.)];
    assert!(
        along_edge
            .iter()
            .all(|&p| point_in_ring_inclusive(&subdivided, p))
    );
    assert!(
        !coverage_contains(&subdivided, &[], &[along_edge]),
        "complex proofs must fail closed within their work allowance"
    );
}

#[test]
fn metric_cache_manifest_keeps_legacy_identity_and_binds_all_polygons() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let context = frozen.prepare(&fixture.cancel, true).unwrap();
    let path = cache::Store::Surfaces
        .path()
        .unwrap()
        .join(surface_key_for(&frozen.requests[0]))
        .join("surface.json");
    let bytes = std::fs::read(path).unwrap();
    let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert!(legacy.get("coverage_rings").is_none());
    let mut manifest: SurfaceManifest = serde_json::from_slice(&bytes).unwrap();
    assert!(manifest.valid_selection());
    let identity = manifest.product_identity;
    let ring = manifest.coverage_ring.clone();
    manifest.coverage_rings = vec![ring.clone(), ring];
    assert_ne!(manifest.selection_identity(), identity);
    manifest.product_identity = manifest.selection_identity();
    assert!(manifest.valid_selection());
    manifest.coverage_rings[1][1].0 += 0.00001;
    assert!(
        !manifest.valid_selection(),
        "later polygon must be bound by the product identity"
    );
    drop(context);
}

#[test]
fn metric_plan_pin_refusal_preserves_frozen_cache_hit_decision() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let ready = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    assert!(!ready.overlays().is_empty());
    let refused = fixture
        .plan
        .resolve_with_pin_limit(&fixture.cancel, true, 0);
    let entry = &refused.resolved.as_ref().unwrap()[0];
    assert!(
        entry.resource_limited
            && entry.surface.is_none()
            && entry.cached.is_empty()
            && entry.build.is_none()
    );
    // A subsequent tiny/new cache candidate cannot change that frozen refusal.
    let key = surface_key_for(&fixture.plan.requests[0]);
    SURFACES.lock().unwrap_or_else(|e| e.into_inner()).insert(
        key,
        Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 1.0, &[6.0]))),
    );
    let context = refused.prepare(&fixture.cancel, true).unwrap();
    assert!(context.overlays().is_empty());
    assert!(context.resource_limited && context.plan.resolved.is_none());
    assert!(
        context
            .status(
                (fixture.source.lat, fixture.source.lon),
                (fixture.target.lat, fixture.target.lon),
                3
            )
            .to_string()
            .contains("memory limit")
    );
}

#[test]
fn metric_plan_same_rectangle_keeps_distinct_required_catalog_selections() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture();
    let site = Site::new(&fixture.source);
    let frame = geometry::LocalFrame::centered(site.lat, site.lon);
    let mut requests = Vec::new();
    for (id, x) in [("required-west", -5.0), ("required-east", 5.0)] {
        let ring = ring_to_wgs84(
            &[
                (x - 1.0, -1.0),
                (x + 1.0, -1.0),
                (x + 1.0, 1.0),
                (x - 1.0, 1.0),
                (x - 1.0, -1.0),
            ],
            &frame,
        );
        let request = blob_request_for(&site, vec![ring], &fixture.settings.itm_dsm);
        cache::store_catalog(
            &cache::catalog_key(&expanded_for_miss(&request)),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: vec![catalog::Acquisition {
                    id: id.into(),
                    year: 2026,
                    ept_url: fixture.path.to_string_lossy().into_owned(),
                    source: request.dsm_source,
                    point_count: None,
                    polygons: Vec::new(),
                    rings: vec![fixture_rectangle(&fixture.source, &fixture.target, false)],
                }],
            },
        );
        requests.push(request);
    }
    assert_eq!(
        surface_key_for(&requests[0]),
        surface_key_for(&requests[1]),
        "fixture shares the snapped preparation rectangle"
    );
    assert_ne!(
        cache::catalog_key(&requests[0]),
        cache::catalog_key(&requests[1])
    );
    fixture.plan.requests = requests;
    fixture.plan.owners = vec![vec![site.id], vec![site.id]];
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    let builds: Vec<_> = frozen
        .resolved
        .as_ref()
        .unwrap()
        .iter()
        .map(|entry| entry.build.as_ref().unwrap().as_ref().unwrap())
        .collect();
    assert_eq!(builds[0].coverage.ids(), vec!["required-west"]);
    assert_eq!(
        builds[1].coverage.ids(),
        vec!["required-east"],
        "same prepared crop must not merge different required/catalog geometry"
    );
    assert!(!Arc::ptr_eq(builds[0], builds[1]));
    let mut graph = ResidentGraph::default();
    graph.request_plan(builds[0]);
    let first_bytes = graph.bytes();
    graph.request_plan(builds[1]);
    assert!(
        graph.bytes() >= first_bytes + builds[1].retained_bytes(),
        "distinct frozen catalog selections own distinct memory"
    );
    let peak = builds[0].working_peak().unwrap();
    let mut retained = ResidentGraph::default();
    retained.opaque(1, decoded_cache_limit() - peak + 1);
    let refused = frozen
        .prepare_with_residents(&fixture.cancel, true, &retained)
        .unwrap();
    assert!(refused.overlays.is_empty());
    assert!(refused.resource_limited);
    assert!(
        refused
            .preparation_failures
            .iter()
            .any(|f| f.code == SurfaceErrorCode::SurfaceTooLarge)
    );
}

#[test]
fn metric_plan_cached_hits_are_not_reported_as_uncovered_requests() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let mut fixture = native_profile_fixture();
    assert!(
        !fixture
            .plan
            .prepare(&fixture.cancel, true)
            .unwrap()
            .overlays()
            .is_empty()
    );
    let mut miss = fixture.plan.requests[0].clone();
    miss.a.lon += 0.001;
    miss.b.lon += 0.001;
    let entry = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
    cache::store_catalog(&cache::catalog_key(&miss), &entry);
    fixture.plan.requests.push(miss);
    fixture.plan.owners.push(vec![99999]);
    let frozen = fixture.plan.resolve(&fixture.cancel, true);
    assert!(frozen.resolved.as_ref().unwrap()[0].surface.is_some());
    assert!(frozen.resolved.as_ref().unwrap()[1].build.is_some());
    let network = frozen.plan(&fixture.cancel).unwrap();
    assert_eq!(
        network.tiles.uncovered_requests, 0,
        "an admitted cache hit has measured input"
    );
    assert_eq!(network.owners, vec![vec![99999]]);
    assert_eq!(network.tiles.per_request.len(), 1);
}

#[test]
fn first_build_has_stage_progress() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0001);
    let mut progress = Vec::new();
    let prepared = fixture
        .plan
        .prepare_reporting(&fixture.cancel, true, &mut |event| progress.push(event))
        .unwrap();
    assert!(!prepared.overlays().is_empty());
    assert!(
        progress
            .iter()
            .any(|p| p.done == 0 && p.active_stage.is_some()),
        "first crop must show its active stage before completion"
    );
    let finished = progress.last().unwrap();
    assert_eq!(finished.completed, 1);
    assert_eq!(finished.failed, 0);
    let mut reused = Vec::new();
    fixture
        .plan
        .prepare_reporting(&fixture.cancel, true, &mut |event| reused.push(event))
        .unwrap();
    assert_eq!(reused.last().unwrap().reused, 1);
    assert_eq!(reused.last().unwrap().completed, 0);
}

#[test]
fn cpu_scaling_preparation_uses_more_than_two_memory_admitted_jobs() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0001);
    let (plan, _cleanup) = batch_fixture_plan(&fixture, 4);
    let mut events = Vec::new();
    let prepared = surface_extract::runtime::with_pipeline_limit(4, || {
        plan.prepare_reporting(&fixture.cancel, true, &mut |event| events.push(event))
    })
    .unwrap();
    assert_eq!(
        prepared.overlays.len(),
        4,
        "{:?}",
        prepared.preparation_failures
    );
    assert!(events.iter().any(|event| event.pipeline_slots == 4));
}

#[test]
fn memory_limit_runs_sequentially_and_completed_surfaces_survive_later_cancel() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture_with_span(0.0001);
    let (plan, _cleanup) = batch_fixture_plan(&fixture, 6);
    let mut events = Vec::new();
    // Publication admits native codec plus a 128 MiB reload allowance:
    // one tiny product fits 512 MiB, but two cannot each fit its half.
    let prepared = surface_extract::memory::with_available(512 * 1024 * 1024, || {
        plan.prepare_reporting(&fixture.cancel, true, &mut |event| {
            events.push(event);
            if event.completed >= 1 {
                fixture.cancel.store(true, Ordering::Relaxed);
            }
        })
    });
    assert!(prepared.is_none());
    assert!(events.iter().all(|event| event.pipeline_slots <= 1));
    fixture.cancel.store(false, Ordering::Relaxed);
    let mut reused = Vec::new();
    let prepared = plan
        .prepare_reporting(&fixture.cancel, true, &mut |event| reused.push(event))
        .unwrap();
    assert_eq!(
        prepared.overlays.len(),
        6,
        "{:?}",
        prepared.preparation_failures
    );
    assert!(reused.last().unwrap().reused >= 1);
    assert_eq!(
        reused.last().unwrap().completed + reused.last().unwrap().reused,
        6
    );
}

#[test]
#[ignore = "explicit full-path release qualification: 100 source-complete local LiDAR products"]
fn real_lidar_hundred_request_preparation_reuses_after_restart() {
    use sha2::{Digest, Sha256};
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    struct RestoreBudget(u64, bool);
    impl Drop for RestoreBudget {
        fn drop(&mut self) {
            DECODED_CACHE_LIMIT_BYTES.store(self.0, Ordering::Relaxed);
            DECODED_CACHE_AUTOMATIC.store(self.1, Ordering::Relaxed);
        }
    }
    let _budget = RestoreBudget(
        DECODED_CACHE_LIMIT_BYTES.load(Ordering::Relaxed),
        DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed),
    );
    set_decoded_cache_automatic(true);
    let detection_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while crate::engine::decoded_memory::snapshot().total_bytes == 0
        && std::time::Instant::now() < detection_deadline
    {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let memory_allowance = decoded_cache_limit();
    let available_workers = std::thread::available_parallelism().map_or(1, usize::from);
    let fixture = native_profile_fixture_with_span(0.0001);
    let (plan, _cleanup) = batch_fixture_plan(&fixture, 100);
    let mut records = Vec::new();
    let mut reference_payloads = None;
    for (name, backend, workers, slots) in [
        (
            "serial-cpu",
            surface_extract::runtime::SurfaceBackend::Cpu,
            1,
            1,
        ),
        (
            "pipelined-cpu",
            surface_extract::runtime::SurfaceBackend::Cpu,
            2,
            2,
        ),
        (
            "wide-cpu",
            surface_extract::runtime::SurfaceBackend::Cpu,
            available_workers,
            available_workers,
        ),
        (
            "auto",
            surface_extract::runtime::SurfaceBackend::Auto,
            available_workers,
            2,
        ),
    ] {
        for request in &plan.requests {
            remove_test_surface(&surface_key_for(request));
            let directory = cache::Store::Surfaces
                .path()
                .unwrap()
                .join(surface_key_for(request));
            assert!(
                directory.starts_with(fixture._scratch.path()),
                "qualification cleanup stays inside its owned fixture"
            );
            if directory.exists() {
                std::fs::remove_dir_all(directory).unwrap();
            }
        }
        let trace = surface_extract::compiler::Trace::default();
        let started = std::time::Instant::now();
        let mut last = PrepareProgress::default();
        let mut peak_slots = 0;
        let prepared = surface_extract::runtime::with_config(
            surface_extract::runtime::CompileConfig { backend, workers },
            || {
                surface_extract::runtime::with_pipeline_limit(slots, || {
                    trace.run(|| {
                        plan.prepare_reporting(&fixture.cancel, true, &mut |event| {
                            peak_slots = peak_slots.max(event.pipeline_slots);
                            last = event;
                        })
                    })
                })
            },
        )
        .unwrap();
        let wall_seconds = started.elapsed().as_secs_f64();
        assert_eq!(
            prepared.overlays.len(),
            100,
            "{:?}",
            prepared.preparation_failures
        );
        assert!(prepared.preparation_failures.is_empty());
        assert_eq!(last.completed, 100);
        let mut hashes = Vec::new();
        for overlay in &prepared.overlays {
            let mut digest = Sha256::new();
            for raster in &overlay.obstruction {
                digest.update(&raster.levels);
            }
            for raster in &overlay.ground {
                for value in &raster.values {
                    digest.update(value.to_le_bytes());
                }
            }
            for raster in &overlay.density {
                digest.update(&raster.percent);
            }
            for raster in &overlay.support {
                for cell in &raster.cells {
                    digest.update(cell.to_bytes());
                }
            }
            hashes.push(serde_json::json!({"resolution_m":overlay.resolution_m,"payload_sha256":format!("{:x}", digest.finalize())}));
        }
        hashes.sort_by(|a, b| {
            a["resolution_m"]
                .as_f64()
                .unwrap()
                .total_cmp(&b["resolution_m"].as_f64().unwrap())
        });
        if let Some(reference) = &reference_payloads {
            assert_eq!(
                &hashes, reference,
                "{name} changed published surface payloads"
            );
        } else {
            reference_payloads = Some(hashes.clone());
        }
        records.push(serde_json::json!({"mode":name,"workers":workers,"requested_slots":slots,"peak_slots":peak_slots,"memory_allowance_bytes":memory_allowance,"wall_seconds":wall_seconds,"timings":trace.snapshot(),"products":last.completed,"file_cache":"unknown-or-warm","payloads":hashes}));
        drop(prepared);
    }
    for request in &plan.requests {
        remove_test_surface(&surface_key_for(request));
    }
    let mut last = PrepareProgress::default();
    let restarted = plan
        .prepare_reporting(&fixture.cancel, true, &mut |event| last = event)
        .unwrap();
    assert_eq!(restarted.overlays.len(), 100);
    assert_eq!(last.reused, 100);
    assert_eq!(last.completed, 0);
    records.push(serde_json::json!({"mode":"disk-restart-reuse","products":last.reused,"builds":last.completed}));
    let directory = Path::new(".feature-work/lidar-cpu-scaling-2026-11-13");
    std::fs::create_dir_all(directory).unwrap();
    std::fs::write(
        directory.join("hundred-request-preparation.json"),
        serde_json::to_vec_pretty(&records).unwrap(),
    )
    .unwrap();
}

#[test]
fn link_solve_cancels_when_cancel_token_set() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let fixture = native_profile_fixture();
    let mut source = fixture.source.clone();
    let mut target = fixture.target.clone();
    source.node_type = crate::graph::models::NodeType::Repeater;
    target.node_type = crate::graph::models::NodeType::Repeater;
    let cancel = Arc::new(AtomicBool::new(true));
    let run = crate::link_solve::LinkSolve {
        cache: None,
        nodes: vec![source.clone(), target.clone()],
        target: None,
        frequency_mhz: 915.0,
        snr_marginal_db: -1_000.0,
        ambient_noise: Default::default(),
        land_cover_config: fixture.land_cover_config.clone(),
        terrain: fixture.terrain.clone(),
        land_cover: fixture.land_cover.clone(),
        population: Arc::new(crate::engine::population::PopulationManager::with_sources(
            Some(fixture._scratch.path().join("population")),
            Vec::new(),
        )),
        lidar_storage: Default::default(),
        population_data_revision: 0,
        propagation_status: "Canceled solve test".into(),
        propagation: Default::default(),
        cancel: Some(cancel.clone()),
        saved_links: None,
    };
    let (sender, receiver) = std::sync::mpsc::channel();
    run.run(sender, crate::jobs::Wake::noop());
    let messages: Vec<_> = receiver.try_iter().collect();
    assert!(
        !messages
            .iter()
            .any(|m| matches!(m, crate::jobs::CalcMessage::Finished)),
        "Canceled solve should not send Finished"
    );
    assert!(
        !messages
            .iter()
            .any(|m| matches!(m, crate::jobs::CalcMessage::PartialResult(_))),
        "Canceled solve should not send PartialResult"
    );
}
