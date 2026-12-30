use super::super::ept::{EptNode, fetch_dataset_document, fetch_dataset_document_urls, fetch_tile};
use super::*;

#[test]
fn raster_memory_small_ept_source_succeeds_with_256_mib() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/low-memory/";
    let body = native_las_returns(&[native_return(0.0, 2)]);
    seed_ept(base, &[("0-0-0-0", &body)]);
    let frame = LocalFrame::centered(0.0, 0.0);
    let rings = [vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
    let cancel = AtomicBool::new(false);
    let plan = plan_tiles(
        &format!("{base}ept.json"),
        &frame,
        &rings,
        &[(0.0, 8.0, 0.0, 8.0)],
        1.0,
        &cancel,
    )
    .unwrap();
    let result = memory::with_available(256 * 1024 * 1024, || {
        build_surfaces_from_plan(
            &plan,
            &cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
    });
    assert_eq!(result.unwrap().report.accepted_points, 1);
    let working = memory::WorkingSet::for_crops(&plan.crops, 1.0).unwrap();
    let metadata = plan.retained_bytes() * 2 + plan.tiles.len() as u64 * 2048;
    let exact = working.peak + metadata + body.len() as u64;
    let refused = memory::with_available(exact - 1, || {
        build_surfaces_from_plan(
            &plan,
            &cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
    })
    .err()
    .unwrap();
    assert_eq!(refused.code, SurfaceErrorCode::SurfaceTooLarge);
    // Memory refusal is fatal, not corrupt data: preserve the candidate
    // and do not download a replacement or publish partial source support.
    assert_eq!(
        super::super::super::cache::read_tile(base, "0-0-0-0")
            .unwrap()
            .unwrap()
            .bytes,
        body
    );
    assert_eq!(
        memory::with_available(exact, || {
            build_surfaces_from_plan(
                &plan,
                &cancel,
                crate::engine::download_tracker::cancel_all_generation(),
            )
        })
        .unwrap()
        .report
        .accepted_points,
        1
    );
}

struct NodeServer {
    base: String,
    requests: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    stop: std::sync::Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl NodeServer {
    fn new(body: Vec<u8>) -> Self {
        let length = body.len() as u64;
        Self::with_length(body, length)
    }

    fn with_length(body: Vec<u8>, length: u64) -> Self {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let requests = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let stop = std::sync::Arc::new(AtomicBool::new(false));
        let worker = {
            let requests = requests.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            stream
                                .set_read_timeout(Some(std::time::Duration::from_secs(1)))
                                .unwrap();
                            stream
                                .set_write_timeout(Some(std::time::Duration::from_secs(1)))
                                .unwrap();
                            let mut request = Vec::new();
                            let mut byte = [0];
                            while request.len() < 8192 && !request.ends_with(b"\r\n\r\n") {
                                if stream.read(&mut byte).unwrap_or(0) == 0 {
                                    break;
                                }
                                request.push(byte[0]);
                            }
                            if !request.ends_with(b"\r\n\r\n") {
                                continue;
                            }
                            requests.fetch_add(1, Ordering::Relaxed);
                            let _ = write!(
                                stream,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                length
                            );
                            let _ = stream.write_all(&body);
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(std::time::Duration::from_millis(2))
                        }
                        Err(_) => break,
                    }
                }
            })
        };
        Self {
            base,
            requests,
            stop,
            worker: Some(worker),
        }
    }
}

impl Drop for NodeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.worker.take().unwrap().join().unwrap();
    }
}

#[test]
fn dataset_metadata_refetches_a_malformed_cached_document() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let good = NodeServer::new(br#"{"0-0-0-0":42}"#.to_vec());
    let path = super::super::super::cache::dataset_document_path(&good.base, "ept").unwrap();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"<html>outage</html>").unwrap();
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    let result: std::collections::BTreeMap<String, u64> = fetch_dataset_document(
        &client,
        &good.base,
        "ept",
        &format!("{}ept.json", good.base),
        super::super::super::net::world_bounds(),
    )
    .unwrap();
    assert_eq!(result.get("0-0-0-0"), Some(&42));
    assert_eq!(good.requests.load(Ordering::Relaxed), 1);
    assert_eq!(std::fs::read(path).unwrap(), br#"{"0-0-0-0":42}"#);
}

#[test]
fn dataset_metadata_retries_bad_success_responses_before_cache_admission() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let malformed = NodeServer::new(b"<html>outage</html>".to_vec());
    let wrong_type = NodeServer::new(br#"{"0-0-0-0":"not-a-count"}"#.to_vec());
    let good = NodeServer::new(br#"{"0-0-0-0":42}"#.to_vec());
    let canonical = "https://noaa-nos-coastal-lidar-pds.s3.amazonaws.com/fixture/";
    let urls = [&malformed.base, &wrong_type.base, &good.base]
        .map(|base| format!("{base}ept-hierarchy/0-0-0-0.json"));
    let client = reqwest::blocking::Client::builder()
        .no_proxy()
        .build()
        .unwrap();
    let path = super::super::super::cache::dataset_document_path(canonical, "0-0-0-0").unwrap();
    let result: std::collections::BTreeMap<String, u64> = fetch_dataset_document_urls(
        &client,
        canonical,
        "0-0-0-0",
        &urls,
        super::super::super::net::world_bounds(),
    )
    .unwrap();
    assert_eq!(result.get("0-0-0-0"), Some(&42));
    assert_eq!(malformed.requests.load(Ordering::Relaxed), 1);
    assert_eq!(wrong_type.requests.load(Ordering::Relaxed), 1);
    assert_eq!(good.requests.load(Ordering::Relaxed), 1);
    assert_eq!(std::fs::read(&path).unwrap(), br#"{"0-0-0-0":42}"#);

    let cached: std::collections::BTreeMap<String, u64> = fetch_dataset_document_urls(
        &client,
        canonical,
        "0-0-0-0",
        &[],
        super::super::super::net::world_bounds(),
    )
    .unwrap();
    assert_eq!(cached.get("0-0-0-0"), Some(&42));
    assert_eq!(good.requests.load(Ordering::Relaxed), 1);

    std::fs::remove_file(&path).unwrap();
    let invalid = &urls[..2];
    assert!(
        fetch_dataset_document_urls::<std::collections::BTreeMap<String, u64>>(
            &client,
            canonical,
            "0-0-0-0",
            invalid,
            super::super::super::net::world_bounds(),
        )
        .is_err()
    );
    assert!(
        !path.exists(),
        "failed metadata must never enter the canonical cache"
    );
}

fn seed_ept(base: &str, nodes: &[(&str, &[u8])]) {
    let header = super::super::super::cache::dataset_document_path(base, "ept").unwrap();
    std::fs::create_dir_all(header.parent().unwrap()).unwrap();
    std::fs::write(header, br#"{"bounds":[-16,-16,-16,16,16,16],"points":4,"span":16,"srs":{"authority":"EPSG","horizontal":"3857"}}"#).unwrap();
    let entries: std::collections::BTreeMap<_, _> =
        nodes.iter().map(|(key, _)| (*key, 2)).collect();
    let hierarchy = super::super::super::cache::dataset_document_path(base, "0-0-0-0").unwrap();
    std::fs::write(hierarchy, serde_json::to_vec(&entries).unwrap()).unwrap();
    for (key, bytes) in nodes {
        std::fs::write(
            super::super::super::cache::tile_path(base, key).unwrap(),
            bytes,
        )
        .unwrap();
    }
}

#[test]
fn metric_plan_geographic_detail_and_invalid_spacing() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/metric/";
    seed_ept(
        base,
        &[("0-0-0-0", b"candidate"), ("6-32-32-0", b"candidate")],
    );
    std::fs::write(super::super::super::cache::dataset_document_path(base, "ept").unwrap(),
        br#"{"bounds":[-0.005,-0.005,0,0.005,0.005,1],"points":4,"span":16,"srs":{"horizontal":"4326"}}"#).unwrap();
    let frame = LocalFrame::centered(0.0, 0.0);
    let rings = vec![vec![
        (-10.0, -10.0),
        (10.0, -10.0),
        (10.0, 10.0),
        (-10.0, 10.0),
        (-10.0, -10.0),
    ]];
    let crops = [(-10.0, 10.0, -10.0, 10.0)];
    let selected = plan_tiles(
        &format!("{base}ept.json"),
        &frame,
        &rings,
        &crops,
        1.0,
        &AtomicBool::new(false),
    )
    .unwrap();
    assert!(
        selected.tiles.iter().any(|tile| tile.key == "6-32-32-0"),
        "geographic metres must select the populated fine node"
    );
    assert!(
        plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &crops,
            0.0,
            &AtomicBool::new(false)
        )
        .is_err()
    );
}

#[test]
fn metric_plan_rejects_zero_span_before_hierarchy() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/invalid/";
    seed_ept(base, &[("0-0-0-0", b"candidate")]);
    std::fs::write(
        super::super::super::cache::dataset_document_path(base, "ept").unwrap(),
        br#"{"bounds":[-16,-16,-16,16,16,16],"points":4,"span":0,"srs":{"horizontal":"3857"}}"#,
    )
    .unwrap();
    let result = plan_tiles(
        &format!("{base}ept.json"),
        &LocalFrame::centered(0.0, 0.0),
        &[vec![
            (-10.0, -10.0),
            (10.0, -10.0),
            (10.0, 10.0),
            (-10.0, 10.0),
            (-10.0, -10.0),
        ]],
        &[(-10.0, 10.0, -10.0, 10.0)],
        1.0,
        &AtomicBool::new(false),
    );
    assert!(
        result.is_err(),
        "zero span is invalid metadata, not a one-voxel cube"
    );
}

#[test]
fn metric_plan_mercator_latitude_rotation_and_resolution() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/latitude/";
    seed_ept(base, &[("0-0-0-0", b"candidate")]);
    let ring = vec![
        (-10.0, -10.0),
        (10.0, -10.0),
        (10.0, 10.0),
        (-10.0, 10.0),
        (-10.0, -10.0),
    ];
    for lat in [0.0_f64, 45.0, 60.0] {
        let y = WGS84_A
            * (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
                .tan()
                .ln();
        let header = serde_json::json!({"bounds":[-16384.0,y-16384.0,-16384.0,16384.0,y+16384.0,16384.0],"points":1,"span":128,"srs":{"horizontal":"3857"}});
        std::fs::write(
            super::super::super::cache::dataset_document_path(base, "ept").unwrap(),
            serde_json::to_vec(&header).unwrap(),
        )
        .unwrap();
        let mut previous = 0;
        for spacing in [4.0, 2.0, 1.0, 0.5] {
            let plan = plan_tiles(
                &format!("{base}ept.json"),
                &LocalFrame::centered(lat, 0.0),
                std::slice::from_ref(&ring),
                &[(-10.0, 10.0, -10.0, 10.0)],
                spacing,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert!(plan.detail.requested_depth >= previous);
            previous = plan.detail.requested_depth;
            assert!(plan.detail.requested_source_spacing_m <= spacing);
            assert!(plan.detail.requested_source_spacing_m > spacing / 2.0);
            let rotated = plan_tiles(
                &format!("{base}ept.json"),
                &LocalFrame::aligned(lat, 0.0, 0.78),
                std::slice::from_ref(&ring),
                &[(-10.0, 10.0, -10.0, 10.0)],
                spacing,
                &AtomicBool::new(false),
            )
            .unwrap();
            assert_eq!(plan.detail.requested_depth, rotated.detail.requested_depth);
            assert_eq!(
                plan.detail.selected_source_spacing_m,
                rotated.detail.selected_source_spacing_m
            );
            if spacing == 1.0 {
                assert_eq!(plan.detail.requested_depth, if lat == 60.0 { 7 } else { 8 });
            }
        }
    }
}

#[test]
fn metric_plan_executes_frozen_metadata_and_preserves_native_report() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let server = NodeServer::new(b"metadata must not be fetched".to_vec());
    let body = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
    seed_ept(&server.base, &[("1-1-1-0", &body)]);
    let plan = plan_tiles(
        &format!("{}ept.json", server.base),
        &LocalFrame::centered(0.0, 0.0),
        &[vec![
            (-16.0, -16.0),
            (16.0, -16.0),
            (16.0, 16.0),
            (-16.0, 16.0),
            (-16.0, -16.0),
        ]],
        &[(-16.0, 16.0, -16.0, 16.0)],
        1.0,
        &AtomicBool::new(false),
    )
    .unwrap();
    for key in ["ept", "0-0-0-0"] {
        std::fs::write(
            super::super::super::cache::dataset_document_path(&server.base, key).unwrap(),
            b"changed metadata",
        )
        .unwrap();
    }
    let build = build_surfaces_from_plan(
        &plan,
        &AtomicBool::new(false),
        crate::engine::download_tracker::current_download_generation(),
    )
    .unwrap();
    assert_eq!(build.report.selected_nodes, 1);
    assert_eq!(build.report.decoded_nodes, 1);
    assert!(build.report.failed_nodes.is_empty());
    assert_eq!(build.pairs[0].obstruction().get(16, 8), Some(6.0));
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);
}

#[test]
fn metric_plan_untrusted_input_refuses_before_metadata_or_native_io() {
    let cancel = AtomicBool::new(false);
    for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
        let error = plan_tiles(
            "http://127.0.0.1:9/",
            &LocalFrame::centered(0.0, bad),
            &[],
            &[],
            1.0,
            &cancel,
        )
        .unwrap_err();
        assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
    }
    for spacing in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert_eq!(
            build_surfaces_from_laz(
                Path::new("does-not-exist.las"),
                &LocalFrame::centered(0.0, 0.0),
                None,
                spacing,
                &[],
                &[],
                &cancel
            )
            .err()
            .unwrap()
            .code,
            SurfaceErrorCode::SurfaceIncomplete
        );
    }
    for bounds in [
        [0.0, 0.0, 0.0, f64::INFINITY, 1.0, 1.0],
        [1.0, 0.0, 0.0, 0.0, 1.0, 1.0],
        [1e300, 0.0, 0.0, 1e301, 1.0, 1.0],
    ] {
        let header = EptHeader {
            bounds,
            points: 1,
            span: 128,
            srs: EptSrs {
                authority: None,
                horizontal: Some("3857".into()),
                wkt: None,
            },
        };
        assert!(header.crs().is_err());
    }
}

#[test]
fn metric_plan_utm_both_hemispheres_and_equivalent_ground_extents() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/equivalent/";
    seed_ept(base, &[("0-0-0-0", b"candidate")]);
    let rings = vec![vec![
        (-10.0, -10.0),
        (10.0, -10.0),
        (10.0, 10.0),
        (-10.0, 10.0),
        (-10.0, -10.0),
    ]];
    let crops = [(-10.0, 10.0, -10.0, 10.0)];
    for (epsg, y) in [(32631u32, 4_000_000.0), (32731, 6_000_000.0)] {
        let crs = SourceCrs::from_epsg(epsg).unwrap();
        let (lat, lon) = crs.to_wgs84(500_000.0, y);
        let frame = LocalFrame::centered(lat, lon);
        let native = serde_json::json!({"bounds":[499000.0,y-1000.0,0.0,501000.0,y+1000.0,2000.0],"span":128,"points":1,"srs":{"horizontal":epsg.to_string()}});
        std::fs::write(
            super::super::super::cache::dataset_document_path(base, "ept").unwrap(),
            serde_json::to_vec(&native).unwrap(),
        )
        .unwrap();
        let utm = plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &crops,
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(utm.detail.selected_depth, 4);
        assert!((0.95..1.0).contains(&utm.detail.selected_source_spacing_m));
        let degrees = 2000.0 / (6_371_008.8 * std::f64::consts::PI / 180.0);
        let geographic = serde_json::json!({"bounds":[lon-degrees/2.0,lat-degrees/2.0,0.0,lon+degrees/2.0,lat+degrees/2.0,degrees],"span":128,"points":1,"srs":{"horizontal":"4326"}});
        std::fs::write(
            super::super::super::cache::dataset_document_path(base, "ept").unwrap(),
            serde_json::to_vec(&geographic).unwrap(),
        )
        .unwrap();
        let wgs = plan_tiles(
            &format!("{base}ept.json"),
            &frame,
            &rings,
            &crops,
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert_eq!(utm.detail.selected_depth, wgs.detail.selected_depth);
        assert!(
            (utm.detail.selected_source_spacing_m - wgs.detail.selected_source_spacing_m).abs()
                < 0.01
        );
        assert_eq!(utm.detail.deepest_populated_depth, Some(0));
        assert!(utm.detail.finest_populated_spacing_m.unwrap() > 15.0);
    }
}

#[test]
fn metric_plan_prefetch_two_datasets_credits_only_qualified_arrivals() {
    use super::super::super::plan::{DatasetPlan, RequestTiles, TilePlan};
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let body = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
    let servers = [NodeServer::new(body.clone()), NodeServer::new(body.clone())];
    let mut tiles = TilePlan::default();
    for server in &servers {
        seed_ept(&server.base, &[("0-0-0-0", &body)]);
        let selected = plan_tiles(
            &format!("{}ept.json", server.base),
            &LocalFrame::centered(0.0, 0.0),
            &[vec![
                (-16.0, -16.0),
                (16.0, -16.0),
                (16.0, 16.0),
                (-16.0, 16.0),
                (-16.0, -16.0),
            ]],
            &[(-16.0, 16.0, -16.0, 16.0)],
            1.0,
            &AtomicBool::new(false),
        )
        .unwrap();
        std::fs::remove_file(
            super::super::super::cache::tile_path(&server.base, "0-0-0-0").unwrap(),
        )
        .unwrap();
        for document in ["ept", "0-0-0-0"] {
            std::fs::write(
                super::super::super::cache::dataset_document_path(&server.base, document).unwrap(),
                b"changed metadata",
            )
            .unwrap();
        }
        tiles.executions.push(std::sync::Arc::new(selected));
        tiles.datasets.push(DatasetPlan {
            id: server.base.clone(),
            base_url: server.base.clone(),
            cached: 0,
            missing: vec!["0-0-0-0".into()],
        });
        tiles.per_request.push(RequestTiles {
            cached: 0,
            missing: vec![format!("{}ept-data/0-0-0-0.laz", server.base)],
        });
    }
    let mut observations = Vec::new();
    super::super::super::plan::prefetch(
        &tiles,
        &std::sync::Arc::new(AtomicBool::new(false)),
        |progress| {
            observations.push((
                progress.done,
                tiles
                    .per_request
                    .iter()
                    .map(|share| share.fraction_ready(&progress.arrived))
                    .collect::<Vec<_>>(),
            ));
        },
    )
    .unwrap();
    assert!(
        observations
            .iter()
            .any(|(_, fractions)| fractions == &[1.0, 0.0]),
        "first dataset's root cannot credit the second"
    );
    assert_eq!(observations.last().unwrap().1, vec![1.0, 1.0]);
    assert!(
        servers
            .iter()
            .all(|server| server.requests.load(Ordering::Relaxed) == 1),
        "prefetch must not re-read metadata"
    );
}

#[test]
fn metric_plan_modified_public_summary_cannot_execute_under_old_identity() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let server = NodeServer::new(b"must not fetch modified plan".to_vec());
    seed_ept(&server.base, &[("0-0-0-0", b"candidate")]);
    let plan = plan_tiles(
        &format!("{}ept.json", server.base),
        &LocalFrame::centered(0.0, 0.0),
        &[vec![
            (-16.0, -16.0),
            (16.0, -16.0),
            (16.0, 16.0),
            (-16.0, 16.0),
            (-16.0, -16.0),
        ]],
        &[(-16.0, 16.0, -16.0, 16.0)],
        1.0,
        &AtomicBool::new(false),
    )
    .unwrap();
    for mutation in 0..3 {
        let mut changed = plan.clone();
        match mutation {
            0 => changed.tiles.clear(),
            1 => changed.detail.requested_grid_spacing_m = 2.0,
            _ => changed.tiles[0].key = "1-1-1-0".into(),
        }
        let error = build_surfaces_from_plan(
            &changed,
            &AtomicBool::new(false),
            crate::engine::download_tracker::current_download_generation(),
        )
        .err()
        .unwrap();
        assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
        assert!(
            warm_planned_tiles_progress(&changed, &[], &AtomicBool::new(false), None, |_| {})
                .is_err()
        );
    }
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);
}

fn extract_fixture(base: &str) -> SurfaceResult<Vec<SurfacePair>> {
    build_fixture(base).map(|build| build.pairs)
}

fn build_fixture(base: &str) -> SurfaceResult<SurfaceBuild> {
    build_surfaces_from_ept_url(
        &format!("{base}ept.json"),
        &LocalFrame::centered(0.0, 0.0),
        1.0,
        &[vec![
            (-16.0, 16.0),
            (16.0, 16.0),
            (16.0, -16.0),
            (-16.0, -16.0),
            (-16.0, 16.0),
        ]],
        &[(-16.0, 16.0, -16.0, 16.0)],
        &AtomicBool::new(false),
    )
}

#[test]
fn corrupt_cached_node_recovers_from_one_native_replacement() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let body = native_returns(&[native_return(0.0, 2), native_return(6.0, 6)], true);
    let server = NodeServer::new(body.clone());
    seed_ept(&server.base, &[("1-1-1-0", b"nonempty corrupt candidate")]);
    let pairs = extract_fixture(&server.base).expect("corrupt cached node must recover");
    assert_eq!(pairs[0].obstruction().get(16, 8), Some(6.0));
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    assert_eq!(
        std::fs::read(super::super::super::cache::tile_path(&server.base, "1-1-1-0").unwrap())
            .unwrap(),
        body
    );
    assert!(extract_fixture(&server.base).is_ok());
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
}

#[test]
fn corrupt_node_holes_and_their_donors_are_not_usable_coverage() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let good = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
    let server = NodeServer::new(b"still corrupt".to_vec());
    seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", b"corrupt")]);
    let build = build_fixture(&server.base).expect("good node survives neighbor failure");
    assert_eq!(build.report.failed_nodes.len(), 1);
    assert_eq!(build.report.failed_nodes[0].key, "1-0-1-0");
    assert_eq!(build.report.failed_nodes[0].attempts, 2);
    assert_eq!(build.report.decoded_nodes, 1);
    let pairs = build.pairs;
    assert!(
        pairs[0].support().get(14, 8).unwrap().failure_flags()
            & geometry::CellSupport::FAILED_SOURCE
            != 0
    );
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
    assert!(
        !super::super::super::cache::tile_path(&server.base, "1-0-1-0")
            .unwrap()
            .exists()
    );
}

struct RestoreDownloads(crate::engine::download_tracker::DownloadControlState);
impl Drop for RestoreDownloads {
    fn drop(&mut self) {
        use crate::engine::download_tracker::{self, DownloadControlState};
        download_tracker::set_offline(self.0 == DownloadControlState::Offline);
        if self.0 == DownloadControlState::Paused {
            download_tracker::pause_all();
        }
    }
}

#[test]
fn corrupt_cached_node_offline_is_an_explicit_fatal_refusal() {
    use crate::engine::download_tracker;
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let _downloads = RestoreDownloads(download_tracker::control_state());
    let server = NodeServer::new(Vec::new());
    seed_ept(&server.base, &[("1-1-1-0", b"corrupt cached input")]);
    download_tracker::set_offline(true);
    let error = build_fixture(&server.base)
        .err()
        .expect("offline recovery cannot succeed");
    assert_eq!(error.code, SurfaceErrorCode::DownloadsOffline);
    assert!(error.detail.contains("corrupt cached node 1-1-1-0"));
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);
}

#[test]
fn valid_empty_nodes_are_successful_and_never_retried() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let empty = native_las_returns(&[]);
    let mut rejected = native_return(99.0, 2);
    rejected.is_withheld = true;
    let filtered = native_las_returns(&[rejected]);
    let server = NodeServer::new(b"must not fetch".to_vec());
    seed_ept(&server.base, &[("1-1-1-0", &empty), ("1-0-1-0", &filtered)]);
    let build = build_fixture(&server.base).unwrap();
    assert_eq!(build.report.decoded_nodes, 2);
    assert_eq!(build.report.empty_nodes, 2);
    assert_eq!(build.report.accepted_points, 0);
    assert!(build.report.failed_nodes.is_empty());
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    assert!(
        build.pairs[0]
            .support()
            .cells
            .iter()
            .all(|cell| cell.failure_flags() == 0)
    );
}

#[test]
fn truncated_node_never_commits_earlier_returns_or_classification() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    // Failed input begins with a class-2 return below the valid minimum.
    // If even that first record committed, it would reset all candidate DTMs.
    let good = native_las_returns(&[native_return(20.0, 1)]);
    let mut corrupt = native_las_returns(&[native_return(-50.0, 2), native_return(90.0, 6)]);
    corrupt.truncate(corrupt.len() - 10);
    let server = NodeServer::new(corrupt.clone());
    seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", &corrupt)]);
    let build = build_fixture(&server.base).unwrap();
    assert_eq!(build.report.failed_nodes.len(), 1);
    let pair = &build.pairs[0];
    assert!(!pair.has_classified_ground);
    assert_eq!(pair.dsm.get(16, 8), 20.0);
    assert_eq!(pair.dtm.get(16, 8), 20.0);
    assert_eq!(pair.occupancy.total[8 * 32 + 16], 1);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
}

#[test]
fn canceled_origin_generation_cannot_retry_or_invalidate_a_cached_candidate() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let server = NodeServer::new(Vec::new());
    seed_ept(&server.base, &[("1-1-1-0", b"corrupt candidate")]);
    let generation = crate::engine::download_tracker::cancel_all_generation().wrapping_sub(1);
    let result = build_surfaces_from_ept_url_for_generation(
        &format!("{}ept.json", server.base),
        &LocalFrame::centered(0.0, 0.0),
        1.0,
        &[],
        &[(-16.0, 16.0, -16.0, 16.0)],
        &AtomicBool::new(false),
        generation,
    );
    assert_eq!(result.err().unwrap().code, SurfaceErrorCode::Canceled);
    assert_eq!(server.requests.load(Ordering::Relaxed), 0);
    assert_eq!(
        std::fs::read(super::super::super::cache::tile_path(&server.base, "1-1-1-0").unwrap())
            .unwrap(),
        b"corrupt candidate"
    );
}

#[test]
fn oversized_replacement_is_fatal_instead_of_a_partial_empty_node() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let good = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
    let server = NodeServer::with_length(
        Vec::new(),
        super::super::super::cache::MAX_TILE_BYTES as u64 + 1,
    );
    seed_ept(&server.base, &[("1-1-1-0", &good), ("1-0-1-0", b"corrupt")]);
    let error = build_fixture(&server.base)
        .err()
        .expect("oversized source is fatal");
    assert_eq!(error.code, SurfaceErrorCode::SurfaceTooLarge);
    assert_eq!(server.requests.load(Ordering::Relaxed), 1);
}

#[test]
fn a_cached_tile_is_served_without_touching_the_network() {
    // The whole point of the store: the second crop over the same ground
    // must not re-fetch. Proved by pointing the client at an address that
    // cannot resolve — if anything reaches the network this fails.
    let root = std::env::temp_dir().join(format!(
        "ridgecast-tilecache-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let _ = std::fs::remove_dir_all(&root);
    super::super::super::cache::configure(&root);

    let base = "https://invalid.invalid/dataset/";
    let path = super::super::super::cache::tile_path(base, "4-2-3-1").expect("valid key");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("tile dir");
    std::fs::write(&path, b"cached tile bytes").expect("seed the tile");

    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_millis(250))
        .build()
        .expect("client");
    let bytes = fetch_tile(
        &client,
        base,
        "4-2-3-1",
        crate::engine::terrain::RasterBounds {
            west: 0.0,
            south: 0.0,
            east: 0.0,
            north: 0.0,
        },
        "1 m",
        None,
    )
    .expect("the cached tile is returned");
    assert_eq!(bytes, b"cached tile bytes");

    // An empty file is treated as a miss rather than trusted as a tile with
    // no points, so a truncated write cannot poison the store forever.
    std::fs::write(&path, b"").expect("truncate");
    assert!(
        fetch_tile(
            &client,
            base,
            "4-2-3-1",
            crate::engine::terrain::RasterBounds {
                west: 0.0,
                south: 0.0,
                east: 0.0,
                north: 0.0
            },
            "1 m",
            None,
        )
        .is_err(),
        "an empty cached tile should fall through to the network"
    );

    let _ = std::fs::remove_dir_all(&root);
}

fn king_county_header() -> EptHeader {
    // Real USGS 3DEP WA_KingCo_1_2021 geometry: a ~109 km cube in EPSG:3857
    // with span 128.
    EptHeader {
        bounds: [
            -13_660_166.0,
            5_968_012.0,
            -55_203.0,
            -13_550_808.0,
            6_077_370.0,
            54_155.0,
        ],
        points: 1,
        span: 128,
        srs: EptSrs {
            authority: Some("EPSG".to_string()),
            horizontal: Some("3857".to_string()),
            wkt: None,
        },
    }
}

#[test]
fn an_unsupported_crs_is_a_hard_error() {
    let mut header = king_county_header();
    header.srs.horizontal = Some("999999".to_string());
    assert!(header.crs().is_err());

    assert_eq!(
        king_county_header().crs().ok(),
        Some(SourceCrs::WebMercator)
    );
}

#[test]
fn node_extent_comes_from_the_cube_not_the_span() {
    let header = king_county_header();
    assert!((header.cube_size() - 109_358.0).abs() < 1.0);

    let frame = LocalFrame::centered(47.36, -122.03);
    let root = EptNode {
        depth: 0,
        x: 0,
        y: 0,
        z: 0,
    };
    let (min_x, max_x, _, _) = root.local_bounds(&header, SourceCrs::WebMercator, &frame);
    // Reading `span` as a distance would make the root node 128 m wide.
    assert!(
        max_x - min_x > 50_000.0,
        "root node spanned only {} m",
        max_x - min_x
    );
}

#[test]
fn only_nodes_overlapping_the_crop_are_selected() {
    let header = king_county_header();
    let frame = LocalFrame::centered(47.36, -122.03);
    let crop = (-1_000.0, 1_000.0, -1_000.0, 1_000.0);
    let rings = vec![vec![
        (crop.0, crop.2),
        (crop.1, crop.2),
        (crop.1, crop.3),
        (crop.0, crop.3),
        (crop.0, crop.2),
    ]];

    // At depth 6 the cube is split 64 ways; at most a handful of those
    // ~1.7 km nodes can touch a 2 km crop centered on the frame origin.
    let overlapping = (0..64)
        .flat_map(|x| {
            (0..64).map(move |y| EptNode {
                depth: 6,
                x,
                y,
                z: 0,
            })
        })
        .filter(|node| node.overlaps_any(&header, SourceCrs::WebMercator, &frame, &rings))
        .count();
    assert!(
        (1..=9).contains(&overlapping),
        "{overlapping} depth-6 nodes overlapped a 2 km crop"
    );
}

#[test]
fn diagonal_corridor_excludes_nodes_its_envelope_would_select() {
    let corridor = vec![
        (-1_000.0, -1_100.0),
        (1_100.0, 1_000.0),
        (1_000.0, 1_100.0),
        (-1_100.0, -1_000.0),
        (-1_000.0, -1_100.0),
    ];
    let node_bounds = (-1_100.0, -900.0, 900.0, 1_100.0);

    // The node touches the corridor's enclosing box but not its buffered
    // line. Selecting by the envelope would download this EPT payload.
    assert!(node_bounds.0 <= 1_100.0 && node_bounds.1 >= -1_100.0);
    assert!(node_bounds.2 <= 1_100.0 && node_bounds.3 >= -1_100.0);
    assert!(!geometry::ring_meets_box(&corridor, node_bounds));
}

#[test]
fn fetch_depth_resolves_the_requested_ground_resolution() {
    let header = king_county_header();
    // 109,358 m cube / (128 voxels * 1 m) -> depth 10 resolves 1 m.
    assert_eq!(
        header.depth_for_resolution(
            1.0,
            SourceCrs::WebMercator,
            &LocalFrame::centered(47.36, -122.03)
        ),
        10
    );
    // A coarser target needs fewer levels, so fewer requests.
    assert!(
        header.depth_for_resolution(
            5.0,
            SourceCrs::WebMercator,
            &LocalFrame::centered(47.36, -122.03)
        ) < header.depth_for_resolution(
            1.0,
            SourceCrs::WebMercator,
            &LocalFrame::centered(47.36, -122.03)
        )
    );
}

#[test]
fn hierarchy_keys_round_trip() {
    let node = EptNode::parse("6-10-16-32").expect("valid key");
    assert_eq!((node.depth, node.x, node.y, node.z), (6, 10, 16, 32));
    assert_eq!(node.key(), "6-10-16-32");
    assert!(EptNode::parse("6-10-16").is_none());
    assert!(EptNode::parse("6-10-16-32-1").is_none());
}

#[test]
fn hierarchy_pages_use_signed_counts() {
    // The real WA_KingCo_1_2021 root page carries 1,837 of these. Parsing
    // the page as unsigned fails outright and yields no nodes at all.
    let page: HashMap<String, i64> =
        serde_json::from_str(r#"{"0-0-0-0": 7600, "6-10-16-32": -1}"#).expect("signed parse");
    assert_eq!(page.get("6-10-16-32"), Some(&-1));
    assert!(serde_json::from_str::<HashMap<String, u64>>(r#"{"6-10-16-32": -1}"#).is_err());
}

#[test]
#[ignore = "requires network access to the USGS 3DEP public EPT bucket"]
fn a_real_3dep_acquisition_produces_a_populated_surface() {
    // A 300 m suburban crop inside the WA_KingCo_1_2021 acquisition.
    let frame = LocalFrame::centered(47.361_071_3, -122.035_659_9);
    let crop = (-150.0, 150.0, -150.0, 150.0);
    let pairs = extract_surfaces_from_ept_url(
        "https://s3-us-west-2.amazonaws.com/usgs-lidar-public/WA_KingCo_1_2021/ept.json",
        &frame,
        1.0,
        &[vec![
            (crop.0, crop.2),
            (crop.1, crop.2),
            (crop.1, crop.3),
            (crop.0, crop.3),
            (crop.0, crop.2),
        ]],
        &[crop],
        &AtomicBool::new(false),
    )
    .expect("the acquisition must resolve");
    // A crop this small is well under the tiling threshold, so it must come
    // back as exactly one raster.
    assert_eq!(pairs.len(), 1);
    let pair = &pairs[0];

    let cells = pair.dsm.width * pair.dsm.height;
    assert_eq!(cells, 300 * 300);
    // The whole point: the raster must actually contain LiDAR. Before the
    // hierarchy and CRS fixes this was uniformly NODATA.
    assert!(
        pair.dsm.filled_cells() * 10 > cells * 9,
        "DSM filled only {} of {cells} cells",
        pair.dsm.filled_cells()
    );
    assert!(
        pair.dtm.filled_cells() * 10 > cells * 9,
        "DTM filled only {} of {cells} cells",
        pair.dtm.filled_cells()
    );

    // The crop sits roughly 10–140 m above the ellipsoid. The surface
    // model must reach at least the bare-earth elevation in each cell.
    let mut checked = 0usize;
    for row in 0..pair.dsm.height {
        for col in 0..pair.dsm.width {
            let (dsm, dtm) = (pair.dsm.get(col, row), pair.dtm.get(col, row));
            if dsm == NODATA || dtm == NODATA {
                continue;
            }
            assert!(
                (-20.0..300.0).contains(&dsm),
                "implausible DSM elevation {dsm} at {col},{row}"
            );
            assert!(
                dsm >= dtm - 1.0,
                "surface {dsm} fell below ground {dtm} at {col},{row}"
            );
            checked += 1;
        }
    }
    assert!(checked > 0, "no cell had both a DSM and a DTM sample");

    // Suburbia has buildings and trees, so some cells must stand clearly
    // above bare earth; an all-zero difference would mean the DSM had
    // silently collapsed onto the DTM.
    let tallest = (0..pair.dsm.height)
        .flat_map(|row| (0..pair.dsm.width).map(move |col| (col, row)))
        .filter_map(|(col, row)| {
            let (dsm, dtm) = (pair.dsm.get(col, row), pair.dtm.get(col, row));
            (dsm != NODATA && dtm != NODATA).then_some(dsm - dtm)
        })
        .fold(f32::MIN, f32::max);
    assert!(tallest > 3.0, "tallest obstruction was only {tallest} m");
    println!(
        "DSM {}/{} cells, DTM {}/{} cells, tallest obstruction {tallest:.1} m",
        pair.dsm.filled_cells(),
        cells,
        pair.dtm.filled_cells(),
        cells
    );
}

#[test]
fn tight_cache_with_overlapping_consumers_avoids_repeat_downloads_and_releases_leases() {
    let _guard = super::super::super::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let scratch = tempfile::tempdir().unwrap();
    let _root = super::super::super::cache::TestRootRestore::replace(scratch.path());
    let base = "http://127.0.0.1:9/overlapping/";
    let body = native_las_returns(&[native_return(0.0, 2), native_return(5.0, 6)]);
    seed_ept(base, &[("0-0-0-0", &body)]);

    let frame = LocalFrame::centered(0.0, 0.0);
    let rings = [vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
    let cancel = AtomicBool::new(false);
    let plan = plan_tiles(
        &format!("{base}ept.json"),
        &frame,
        &rings,
        &[(0.0, 8.0, 0.0, 8.0)],
        1.0,
        &cancel,
    )
    .unwrap();

    assert_eq!(
        crate::engine::disk_cache::active_lease_count_under(scratch.path()),
        0
    );

    // First consumer executes build_surfaces_from_plan
    let build1 = build_surfaces_from_plan(
        &plan,
        &cancel,
        crate::engine::download_tracker::cancel_all_generation(),
    )
    .unwrap();
    assert_eq!(build1.report.accepted_points, 2);

    // After completion, all leases are released
    assert_eq!(
        crate::engine::disk_cache::active_lease_count_under(scratch.path()),
        0
    );

    // Acquire an explicit lease representing an active consumer holding the tile
    let tile_path = super::super::super::cache::tile_path(base, "0-0-0-0").unwrap();
    let lease = crate::engine::disk_cache::CacheLease::acquire(&tile_path);
    assert!(crate::engine::disk_cache::is_leased(&tile_path));
    assert_eq!(
        crate::engine::disk_cache::active_lease_count_under(scratch.path()),
        1
    );

    // An overlapping second consumer builds from the same plan
    let build2 = build_surfaces_from_plan(
        &plan,
        &cancel,
        crate::engine::download_tracker::cancel_all_generation(),
    )
    .unwrap();
    assert_eq!(build2.report.accepted_points, 2);

    // Overlapping consumer finished; the explicit lease is still held
    assert!(crate::engine::disk_cache::is_leased(&tile_path));
    assert_eq!(
        crate::engine::disk_cache::active_lease_count_under(scratch.path()),
        1
    );

    // Eviction / trimming attempted under tight storage capacity will not evict the leased tile
    let _ = crate::engine::disk_cache::admit_category_storage(
        crate::engine::disk_cache::CacheCategory::PointClouds,
        1,
    );
    // Leased tile definitely still exists
    assert!(tile_path.exists());
    assert!(crate::engine::disk_cache::is_leased(&tile_path));

    // When the final consumer releases the lease
    drop(lease);
    assert!(!crate::engine::disk_cache::is_leased(&tile_path));
    assert_eq!(
        crate::engine::disk_cache::active_lease_count_under(scratch.path()),
        0
    );
}
