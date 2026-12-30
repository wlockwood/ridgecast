//! Surface fixtures shared with map and UI tests.

use super::SupportSummary;
use super::context::SurfaceUse;
use super::overlay::PreparedOverlay;
use super::overlay::{FrozenLocalSurface, GeoBounds, SurfaceProduct};
use super::plan::{PlannedLink, SurfacePlan};
use super::publication::CoverageAttribution;
use super::requests::SurfaceRequestKind;
use super::requests::{Site, surface_key_for};
use super::surface_cache::SURFACES;
use super::surface_cache::{
    DECODED_DISPLAY_REVISION, INDEX, SurfaceIndex, SurfaceMemoryCache, index_surface,
};
use crate::engine::lidar::geometry;
use crate::engine::lidar::{cache, catalog, report::PreparationReport};
use crate::engine::propagation::DsmSource;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub fn install_test_thin_link_overlay(
    key: &str,
    scratch_dir: &Path,
    center_lat: f64,
    center_lon: f64,
    bearing_deg: f64,
    length_m: usize,
    width_m: usize,
) -> impl Drop + use<> {
    install_test_thin_link_overlay_inner(
        key,
        scratch_dir,
        center_lat,
        center_lon,
        bearing_deg,
        length_m,
        width_m,
    )
}

pub fn install_test_ordered_display_overlay(
    key: &str,
    scratch_dir: &Path,
    center: (f64, f64),
    supplied_fallback: Option<bool>,
) -> impl Drop + use<> {
    let cleanup =
        install_test_thin_link_overlay_inner(key, scratch_dir, center.0, center.1, 40.0, 4000, 7);
    let mut overlay = (**SURFACES.lock().unwrap().get(key).as_ref().unwrap()).clone();
    overlay.source_order = vec![SurfaceProduct::Native(0)];
    if let Some(supplied) = supplied_fallback {
        if supplied {
            use crate::engine::local_raster::{
                LocalRaster, LocalRasterSource, RasterRole, RasterSnapshot,
            };
            let (south, west) = overlay.frame.inverse(-4000.0, -4000.0);
            let (north, east) = overlay.frame.inverse(4000.0, 4000.0);
            let bounds = crate::engine::terrain::RasterBounds {
                west,
                south,
                east,
                north,
            };
            let raster = |height, role| {
                RasterSnapshot::new(LocalRaster {
                    source: LocalRasterSource {
                        sha256: "display-fallback".into(),
                        name: "National fallback".into(),
                        original_path: PathBuf::new(),
                        cached_path: PathBuf::new(),
                        bounds,
                        width: 3,
                        height: 3,
                        enabled: true,
                        vertical_units: "metres".into(),
                        vertical_datum: "fixture".into(),
                        vertical_offset_m: 0.0,
                        role,
                    },
                    tile: Arc::new(crate::engine::terrain::TerrainTile::from_dense(
                        bounds,
                        3,
                        3,
                        vec![height; 9],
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
            overlay.source_order.push(SurfaceProduct::Supplied(0));
            overlay.bounds = GeoBounds {
                west,
                south,
                east,
                north,
            };
        } else {
            let mut raster = overlay.obstruction[0].clone();
            raster.levels.fill(geometry::quantize_obstruction(30.0));
            overlay.obstruction.push(raster);
            overlay.ground.push(overlay.ground[0].clone());
            overlay.support.push(overlay.support[0].clone());
            overlay.source_order.push(SurfaceProduct::Native(1));
        }
    }
    SURFACES
        .lock()
        .unwrap()
        .insert(key.into(), Arc::new(overlay.with_ordering_digest()));
    cleanup
}

pub fn install_test_disk_only_display_fixture() -> (GeoBounds, impl Drop) {
    disk_only_display_fixture()
}

pub fn install_test_display_blob_overlay(
    key: &str,
    center_lat: f64,
    center_lon: f64,
) -> impl Drop + use<> {
    let mut overlay = (*grid_overlay(101, 101, vec![30.0; 101 * 101])).clone();
    // Leave a hole wider than the shading kernel to exercise link fallback.
    for row in 45..56 {
        for column in 45..56 {
            overlay.obstruction[0].levels[row * 101 + column] = geometry::OBSTRUCTION_NODATA;
        }
    }
    overlay.frame = geometry::LocalFrame::centered(center_lat, center_lon);
    let (south, west) = overlay.frame.inverse(-51.0, -51.0);
    let (north, east) = overlay.frame.inverse(51.0, 51.0);
    overlay.bounds = GeoBounds {
        west,
        south,
        east,
        north,
    };
    overlay.request_kind = Some(SurfaceRequestKind::Blob);
    SURFACES
        .lock()
        .unwrap()
        .insert(key.into(), Arc::new(overlay.with_ordering_digest()));
    TestSurfaceCleanup(key.into())
}

pub(super) struct NativeProfileFixture {
    pub(super) _scratch: tempfile::TempDir,
    pub(super) _root: cache::TestRootRestore,
    pub(super) _catalog: catalog::TestCatalogRestore,
    #[cfg(test)]
    pub(super) source: crate::graph::models::ResolvedNodeProfile,
    #[cfg(test)]
    pub(super) target: crate::graph::models::ResolvedNodeProfile,
    #[cfg(test)]
    pub(super) settings: crate::engine::propagation::PropagationSettings,
    #[cfg(test)]
    pub(super) land_cover: Arc<crate::engine::landcover::LandCoverManager>,
    #[cfg(test)]
    pub(super) terrain: Arc<crate::engine::terrain::TerrainManager>,
    #[cfg(test)]
    pub(super) land_cover_config: crate::engine::landcover::LandCoverConfig,
    pub(super) cancel: Arc<AtomicBool>,
    pub(super) plan: SurfacePlan,
    #[cfg(test)]
    pub(super) path: PathBuf,
    pub(super) _surface: TestSurfaceCleanup,
    pub(super) _offline: RestoreOffline,
}

pub(super) struct TestSurfaceCleanup(pub(super) String);

pub(super) struct TestSurfaceResidencyRestore(SurfaceMemoryCache);

impl TestSurfaceResidencyRestore {
    pub(super) fn isolate() -> Self {
        Self(std::mem::replace(
            &mut *SURFACES.lock().unwrap(),
            SurfaceMemoryCache {
                display_revision: Some(&DECODED_DISPLAY_REVISION),
                ..Default::default()
            },
        ))
    }
}

impl Drop for TestSurfaceResidencyRestore {
    fn drop(&mut self) {
        std::mem::swap(&mut *SURFACES.lock().unwrap(), &mut self.0);
    }
}

impl Drop for TestSurfaceCleanup {
    fn drop(&mut self) {
        remove_test_surface(&self.0);
    }
}

pub(super) fn fixture_rectangle(
    source: &crate::graph::models::ResolvedNodeProfile,
    target: &crate::graph::models::ResolvedNodeProfile,
    western_half: bool,
) -> Vec<(f64, f64)> {
    let west = source.lon.min(target.lon) - 0.01;
    let east = if western_half {
        (source.lon + target.lon) / 2.0
    } else {
        source.lon.max(target.lon) + 0.01
    };
    let south = source.lat.min(target.lat) - 0.01;
    let north = source.lat.max(target.lat) + 0.01;
    vec![
        (west, south),
        (east, south),
        (east, north),
        (west, north),
        (west, south),
    ]
}

pub(super) fn native_profile_fixture() -> NativeProfileFixture {
    native_profile_fixture_with_span(0.0001)
}

pub(super) fn native_profile_fixture_with_span(longitude_span: f64) -> NativeProfileFixture {
    // Every caller already holds TEST_ROOT_GUARD, matching the catalog and
    // localhost acquisition tests' lock order. Never let future cache
    // freshness checks turn these native-file fixtures into HTTP requests.
    let _offline = RestoreOffline(crate::engine::download_tracker::control_state());
    crate::engine::download_tracker::set_offline(true);
    let scratch = tempfile::tempdir().unwrap();
    let _root = cache::TestRootRestore::replace(scratch.path());
    let _catalog = catalog::TestCatalogRestore::isolate();
    let mut source = crate::headless::link::default_receiver();
    source.id = 81101;
    source.lat = 43.234;
    source.lon = -78.567;
    let mut target = source.clone();
    target.id = 81102;
    target.lon += longitude_span;
    let settings = crate::engine::propagation::PropagationSettings {
        itm_dsm: crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            link_corridors: true,
            link_half_width_m: 6.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
        scratch.path().join("land-cover"),
    )));
    let cancel = Arc::new(AtomicBool::new(false));
    let plan = SurfacePlan::new(
        &[],
        &[PlannedLink {
            a: Site::new(&source),
            b: Site::new(&target),
            obstructable_spans: vec![(0.0, 1.0)],
        }],
        &land_cover,
        &settings,
        &cancel,
    );
    let request = &plan.requests[0];
    let frame = geometry::LocalFrame::for_pair(request);
    let path = scratch.path().join("classified.las");
    let mut builder = las::Builder::from((1, 2));
    builder.transforms.x.scale = 0.0000001;
    builder.transforms.y.scale = 0.0000001;
    let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
    let half_length = ((crate::engine::terrain::haversine_distance_m(
        source.lat, source.lon, target.lat, target.lon,
    ) / 2.0)
        .ceil() as i32
        + 10)
        .max(20);
    for x in -20..=20 {
        for y in -half_length..=half_length {
            let (lat, lon) = frame.inverse(f64::from(x), f64::from(y));
            for (z, classification) in [
                (100.0, las::point::Classification::Ground),
                (106.0, las::point::Classification::HighVegetation),
            ] {
                writer
                    .write_point(las::Point {
                        x: lon,
                        y: lat,
                        z,
                        classification,
                        return_number: 1,
                        number_of_returns: 1,
                        ..Default::default()
                    })
                    .unwrap();
            }
        }
    }
    writer.close().unwrap();
    cache::store_catalog(
        &cache::catalog_key(request),
        &cache::CatalogEntry {
            complete: true,
            acquisitions: vec![catalog::Acquisition {
                id: "synthetic-2026".into(),
                year: 2026,
                ept_url: path.to_string_lossy().into_owned(),
                source: settings.itm_dsm.dsm_source,
                point_count: None,
                polygons: Vec::new(),
                rings: vec![fixture_rectangle(&source, &target, false)],
            }],
        },
    );
    let initial = plan.prepare(&cancel, false).unwrap();
    assert_eq!(
        initial
            .status((source.lat, source.lon), (target.lat, target.lon), 10)
            .use_kind,
        SurfaceUse::Categorical
    );
    #[cfg(test)]
    let terrain = Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(scratch.path().join("terrain")),
            crate::engine::terrain::TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: false,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                fallback_elevation_m: 100.0,
                ..Default::default()
            },
        ),
    );
    #[cfg(test)]
    let land_cover_config = crate::engine::landcover::LandCoverConfig {
        enabled: false,
        ..Default::default()
    };
    let _surface = TestSurfaceCleanup(surface_key_for(request));
    NativeProfileFixture {
        _scratch: scratch,
        _root,
        _catalog,
        #[cfg(test)]
        source,
        #[cfg(test)]
        target,
        #[cfg(test)]
        settings,
        #[cfg(test)]
        land_cover,
        #[cfg(test)]
        terrain,
        #[cfg(test)]
        land_cover_config,
        cancel,
        plan,
        #[cfg(test)]
        path,
        _surface,
        _offline,
    }
}

pub(super) fn disk_only_display_fixture() -> (GeoBounds, impl Drop) {
    let residency = TestSurfaceResidencyRestore::isolate();
    let fixture = native_profile_fixture();
    let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
    let bounds = prepared.overlays()[0].bounds();
    drop(prepared);
    remove_test_surface(&surface_key_for(&fixture.plan.requests[0]));
    *INDEX.lock().unwrap() = SurfaceIndex::default();
    // Keep the persisted files and isolated cache root alive while rendering.
    struct HoldFixture {
        _fixture: NativeProfileFixture,
        _residency: TestSurfaceResidencyRestore,
    }
    impl Drop for HoldFixture {
        fn drop(&mut self) {}
    }
    (
        bounds,
        HoldFixture {
            _fixture: fixture,
            _residency: residency,
        },
    )
}

pub(super) fn remove_test_surface(key: &str) {
    let mut cache = SURFACES.lock().unwrap();
    if let Some(removed) = cache.entries.remove(key) {
        cache.bytes = cache.bytes.saturating_sub(removed.bytes);
    }
}

pub(super) struct RestoreOffline(pub(super) crate::engine::download_tracker::DownloadControlState);

impl Drop for RestoreOffline {
    fn drop(&mut self) {
        use crate::engine::download_tracker::{self, DownloadControlState};
        download_tracker::set_offline(self.0 == DownloadControlState::Offline);
        if self.0 == DownloadControlState::Paused {
            download_tracker::pause_all();
        }
    }
}

/// Quantises heights above ground into a raster of the given shape.
///
/// Takes [`geometry::NODATA`] to mean "no LiDAR here", so the tests can go
/// on expressing an unmeasured cell the way the build pipeline does.
pub(super) fn obstruction_raster(
    width: usize,
    height: usize,
    origin_x: f64,
    origin_y: f64,
    heights: &[f32],
) -> geometry::ObstructionRaster {
    geometry::ObstructionRaster {
        width,
        height,
        origin_x,
        origin_y,
        resolution_m: 1.0,
        levels: heights
            .iter()
            .map(|&height| {
                if height == geometry::NODATA || !height.is_finite() {
                    geometry::OBSTRUCTION_NODATA
                } else {
                    geometry::quantize_obstruction(height as f64)
                }
            })
            .collect(),
    }
}

/// An overlay over one obstruction raster, with flat bare earth beneath it.
pub(super) fn overlay_of(obstruction: geometry::ObstructionRaster) -> PreparedOverlay {
    let ground = geometry::Raster {
        width: obstruction.width,
        height: obstruction.height,
        origin_x: obstruction.origin_x,
        origin_y: obstruction.origin_y,
        resolution_m: obstruction.resolution_m,
        values: vec![0.0; obstruction.width * obstruction.height],
    };
    let mut support = geometry::SupportRaster::try_new(
        obstruction.width,
        obstruction.height,
        obstruction.origin_x,
        obstruction.origin_y,
        obstruction.resolution_m,
    )
    .unwrap();
    for (cell, &level) in support.cells.iter_mut().zip(&obstruction.levels) {
        if level != geometry::OBSTRUCTION_NODATA {
            cell.observe_surface();
            cell.observe_ground(true);
        }
    }
    let mut support_summary = SupportSummary::default();
    support_summary.add_raster(&support, &obstruction);
    PreparedOverlay {
        local_surfaces: Vec::new(),
        source_order: Vec::new(),
        public_fallback: None,
        source_details: Vec::new(),
        ordering_digest: [0; 32],
        fingerprint: 0,
        remote_selection: None,
        disk_identity: None,
        frame: geometry::LocalFrame::centered(0.0, 0.0),
        bounds: GeoBounds::default(),
        dsm_source: None,
        catalog_source_id: None,
        catalog_revision: None,
        resolution_m: 1.0,
        coverage_ring: Vec::new(),
        coverage_rings: Vec::new(),
        density: Vec::new(),
        support: vec![support],
        support_summary,
        acquisition_ids: vec!["synthetic".into()],
        catalog_complete: true,
        catalog_footprint_fraction: Some(1.0),
        preparation_report: PreparationReport::default(),
        request_kind: None,
        attribution: CoverageAttribution::default(),
        obstruction: vec![obstruction],
        ground: vec![ground],
    }
    .with_ordering_digest()
}

pub(super) fn install_test_thin_link_overlay_inner(
    key: &str,
    scratch_dir: &Path,
    center_lat: f64,
    center_lon: f64,
    bearing_deg: f64,
    length_m: usize,
    width_m: usize,
) -> impl Drop + use<> {
    let frame = geometry::LocalFrame::aligned(center_lat, center_lon, bearing_deg.to_radians());
    let half_w = (width_m as f64 - 1.0) * 0.5;
    let half_l = (length_m as f64 - 1.0) * 0.5;
    let levels = vec![geometry::quantize_obstruction(12.0); width_m * length_m];
    let obs = geometry::ObstructionRaster {
        width: width_m,
        height: length_m,
        origin_x: -half_w,
        origin_y: half_l,
        resolution_m: 1.0,
        levels,
    };
    let g_res = 8.0;
    let g_w = (width_m as f64 / g_res).ceil().max(2.0) as usize + 1;
    let g_h = (length_m as f64 / g_res).ceil().max(2.0) as usize + 1;
    let ground = geometry::Raster {
        width: g_w,
        height: g_h,
        origin_x: -half_w - g_res,
        origin_y: half_l + g_res,
        resolution_m: g_res,
        values: vec![120.0_f32; g_w * g_h],
    };
    let (mut west, mut east, mut south, mut north) = (
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
    );
    let mut ring = Vec::with_capacity(5);
    for (lx, ly) in [
        (-half_w - 1.0, -half_l - 1.0),
        (half_w + 1.0, -half_l - 1.0),
        (half_w + 1.0, half_l + 1.0),
        (-half_w - 1.0, half_l + 1.0),
    ] {
        let (lat, lon) = frame.inverse(lx, ly);
        west = west.min(lon);
        east = east.max(lon);
        south = south.min(lat);
        north = north.max(lat);
        ring.push((lon, lat));
    }
    ring.push(ring[0]);

    let mut overlay = overlay_of(obs);
    overlay.ground = vec![ground];
    overlay.frame = frame;
    overlay.bounds = GeoBounds {
        west,
        south,
        east,
        north,
    };
    overlay.coverage_ring = ring;
    overlay.request_kind = Some(SurfaceRequestKind::Link);
    overlay.dsm_source = Some(DsmSource::Usgs3dep);
    let surface = Arc::new(overlay.with_ordering_digest());
    let cleanup = TestSurfaceCleanup(key.into());
    let directory = scratch_dir.join("surfaces");
    index_surface(key, &directory, &surface);
    SURFACES.lock().unwrap().insert(key.into(), surface);
    cleanup
}

/// A square raster centered on the local frame origin, so offsets in meters
/// map onto cells directly. Values are heights above ground.
pub(super) fn grid_overlay(width: usize, height: usize, heights: Vec<f32>) -> Arc<PreparedOverlay> {
    let half_w = (width / 2) as f64;
    let half_h = (height / 2) as f64;
    Arc::new(overlay_of(obstruction_raster(
        width, height, -half_w, half_h, &heights,
    )))
}
