use super::*;
fn way(id: u64, tag: serde_json::Value) -> serde_json::Value {
    serde_json::json!({"type":"way","id":id,"tags":tag,"geometry":[
        {"lat":-0.001,"lon":-0.001},{"lat":0.001,"lon":-0.001},{"lat":0.001,"lon":0.001},
        {"lat":-0.001,"lon":0.001},{"lat":-0.001,"lon":-0.001}]})
}
fn box_area() -> Area {
    Area::around(0., 0., 500.).unwrap()
}
fn surface(data: serde_json::Value) -> Result<Surface, String> {
    let bytes = serde_json::to_vec(&data).unwrap();
    raster::rasterize(
        &bytes,
        box_area(),
        Sha256::digest(&bytes).into(),
        &AtomicBool::new(false),
    )
}
#[test]
fn overlapping_ways_use_tallest_and_empty_pixels_stay_unknown() {
    let s = surface(serde_json::json!({"elements":[
        way(1,serde_json::json!({"building":"yes","height":"50 ft","building:levels":"22"})),
        way(2,serde_json::json!({"building":"yes","height":"NaN","building:levels":"4"})),
        way(3,serde_json::json!({"building":"house"}))
    ]}))
    .unwrap();
    assert_eq!(s.counts, [1, 1, 1]);
    assert!((s.height(0., 0.).unwrap() - 15.24).abs() < 1e-5);
    assert_eq!(s.height(0.004, 0.), None);
    assert_eq!(s.height(95., 0.), None);
    assert_eq!(s.height(f64::NAN, 0.), None);
    assert_eq!(s.height(-0.0009, 0.0009), s.height(0., 0.));
}
#[test]
fn guarded_bounds_endpoint_and_payload() {
    for (lat, lon, r) in [
        (81., 0., 500.),
        (0., 179.999, 900.),
        (0., 0., 1001.),
        (0., 0., f64::NAN),
    ] {
        assert!(Area::around(lat, lon, r).is_err());
    }
    for s in [
        "http://example.org",
        "https://u:p@example.org/api",
        "https://x.test/?key=x",
        "file:///test",
    ] {
        assert!(endpoint(s).is_err());
    }
    let mut obj = way(7, serde_json::json!({"building":"house"}));
    assert!(surface(serde_json::json!({"elements":[obj,obj]})).is_err());
    assert!(surface(serde_json::json!({"elements":[],"remark":"timed out"})).is_err());
    obj["geometry"][1]["lat"] = 91.into();
    assert!(surface(serde_json::json!({"elements":[obj]})).is_err());
    assert!(raster::rasterize(b"{", box_area(), [0; 32], &AtomicBool::new(false)).is_err());
    assert!(raster::rasterize(b"{}", box_area(), [0; 32], &AtomicBool::new(true)).is_err());
}
#[test]
fn offline_cache_hit_and_corrupt_miss_never_request() {
    let _guard = dl::TestOfflineScope::new();
    let dir = tempfile::tempdir().unwrap();
    let name = "https://127.0.0.1:1/api/interpreter";
    let area = box_area();
    let (path, key) = slot(dir.path(), &endpoint(name).unwrap(), &area.query());
    let bytes=serde_json::to_vec(&serde_json::json!({"elements":[way(1,serde_json::json!({"building":"yes","building:levels":"4"}))]})).unwrap();
    let mut body = key.to_vec();
    body.extend_from_slice(&Sha256::digest(&bytes));
    body.extend_from_slice(&bytes);
    crate::shared_config::write_settings_atomically(&path, &body).unwrap();
    let read = |mode| load(dir.path(), name, area, mode, &AtomicBool::new(false));
    let (grid, cached) = read(Mode::FetchMissing).unwrap();
    assert!(cached);
    assert_eq!(grid.height(0., 0.), Some(12.));
    assert!(read(Mode::Refresh).unwrap_err().contains("Offline"));
    std::fs::write(path, &body[..body.len() - 1]).unwrap();
    assert!(read(Mode::CachedOnly).is_err());
    assert!(read(Mode::FetchMissing).unwrap_err().contains("Offline"));
}

#[test]
fn measured_cells_and_global_surface_win_over_buildings() {
    use crate::engine::{
        itm_dsm::CoarseProfile,
        terrain::{ElevationSample, ElevationSource},
    };
    let s=surface(serde_json::json!({"elements":[way(2,serde_json::json!({"building":"house","height":"10 m"}))]})).unwrap();
    let mut clutter = [3., 0., 2., 8.];
    let sources = [
        ElevationSource::Us3dep,
        ElevationSource::Us3dep,
        ElevationSource::Glo30,
        ElevationSource::Fallback,
    ]
    .map(|source| ElevationSample {
        elevation_m: 100.,
        source,
    });
    let n = s.fill_profile(CoarseProfile {
        samples: &sources,
        classes: &[1; 4],
        start: (0., 0.),
        end: (0.0008, 0.0008),
        measured: &[false, true, false, false],
        clutter: &mut clutter,
        active: &|| true,
    });
    assert_eq!(n, 1);
    assert_eq!(clutter, [10., 0., 2., 8.]);
}
