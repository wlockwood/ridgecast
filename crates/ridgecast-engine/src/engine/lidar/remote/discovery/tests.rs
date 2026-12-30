use super::*;
use crate::engine::{download_tracker, lidar::cache};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::Duration;

struct State(download_tracker::DownloadControlState);
impl State {
    fn running() -> Self {
        let old = Self(download_tracker::control_state());
        download_tracker::resume_all();
        old
    }
}
impl Drop for State {
    fn drop(&mut self) {
        match self.0 {
            download_tracker::DownloadControlState::Running => download_tracker::resume_all(),
            download_tracker::DownloadControlState::Paused => {
                download_tracker::resume_all();
                download_tracker::pause_all();
            }
            download_tracker::DownloadControlState::Offline => download_tracker::set_offline(true),
        }
    }
}
struct Server {
    url: String,
    count: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    worker: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new(reply: impl Fn(&str, usize, &str) -> Vec<u8> + Send + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let root = url.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let count = Arc::new(AtomicUsize::new(0));
        let worker_count = count.clone();
        let worker = std::thread::spawn(move || {
            while !worker_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        socket
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .unwrap();
                        let mut bytes = Vec::new();
                        let mut chunk = [0; 1024];
                        loop {
                            if bytes.len() > 32 * 1024 {
                                break;
                            }
                            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n")
                            {
                                let length = String::from_utf8_lossy(&bytes[..end])
                                    .lines()
                                    .find_map(|line| {
                                        line.to_ascii_lowercase()
                                            .strip_prefix("content-length:")
                                            .and_then(|n| n.trim().parse::<usize>().ok())
                                    })
                                    .unwrap_or(0);
                                if bytes.len() >= end + 4 + length {
                                    break;
                                }
                            }
                            match socket.read(&mut chunk) {
                                Ok(0) | Err(_) => break,
                                Ok(n) => bytes.extend_from_slice(&chunk[..n]),
                            }
                        }
                        let index = worker_count.fetch_add(1, Ordering::AcqRel);
                        let response = reply(&String::from_utf8_lossy(&bytes), index, &root);
                        let _ = socket.write_all(&response);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            url,
            count,
            stop,
            worker: Some(worker),
        }
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let result = self.worker.take().unwrap().join();
        if !std::thread::panicking() {
            result.unwrap();
        }
    }
}
fn response(value: Value) -> Vec<u8> {
    raw_response("application/json", value.to_string().as_bytes())
}
fn raw_response(content_type: &str, body: &[u8]) -> Vec<u8> {
    let mut result=format!("HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).into_bytes();
    result.extend_from_slice(body);
    result
}
fn target(request: &str) -> &str {
    request
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
}
fn context() -> ReadContext {
    ReadContext {
        resolution_m: None,
        cancel: Arc::new(AtomicBool::new(false)),
        generation: download_tracker::cancel_all_generation(),
        bounds: crate::engine::lidar::net::world_bounds(),
    }
}
fn source() -> LidarSource {
    let catalog: Value = serde_json::from_str(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut s: LidarSource = serde_json::from_value(
        catalog["sources"]
            .as_array()
            .unwrap()
            .iter()
            .find(|source| source["id"] == "microsoft-3dep-copc")
            .unwrap()
            .clone(),
    )
    .unwrap();
    s.id = "fixture".into();
    s.integration.status = "adapter_required".into();
    s.integration.adapter = None;
    s.discovery.parameters.clear();
    s.discovery.collections.clear();
    s.discovery.asset_keys.clear();
    s.access.token_url = None;
    s.ground.matching_source_id = None;
    s.quality.horizontal_crs = "EPSG:4326".into();
    s.quality.vertical_units = "meter".into();
    s
}
fn feature(id: &str, href: &str, bounds: [f64; 4]) -> Value {
    json!({"type":"Feature","id":id,"bbox":bounds,"properties":{"3dep:usgs_id":"survey","proj:epsg":4326,"proj:shape":[10,10],"proj:transform":[1,0,0,0,-1,10,0,0,1],"datetime":"2020-01-01T00:00:00Z"},"assets":{"data":{"href":href,"type":"application/vnd.laszip+copc"}}})
}

#[test]
fn overlap_and_projection_metadata_are_conservative() {
    assert!(intersects(
        Some([1.001, 2.001, 1.002, 2.002]),
        [1., 2., 1.1, 2.1]
    ));
    assert!(!intersects(Some([4., 5., 6., 7.]), [1., 2., 2., 3.]));
    assert!(valid_bounds([5., 2., 1., 3.]).is_none());
    let item = json!({"properties":{"proj:projjson":{"type":"CompoundCRS","components":[{"type":"ProjectedCRS","id":{"authority":"EPSG","code":26910}},{"type":"VerticalCRS","id":{"authority":"EPSG","code":5703}}]},"raster:bands":{"unit":"metre"}}});
    assert_eq!(epsg(&item), Some(26910));
    assert_eq!(vertical_datum(&item).as_deref(), Some("EPSG:5703"));
    assert_eq!(raster_units(&item), Some(1.0));
    assert_eq!(
        geometry_bbox(
            &json!({"geography":{"geography":{"coordinateSystemId":4326,"wellKnownText":"POLYGON ((1 2, 3 2, 3 4, 1 2))"}}})
        ),
        Some([1., 2., 3., 4.])
    );
}

#[test]
fn stac_post_pagination_keeps_all_intersecting_assets_and_relative_bases() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, index, _| {
        if index == 0 {
            assert!(target(request).starts_with("/api/search?"));
            response(
                json!({"type":"FeatureCollection","features":[feature("tiny","tile1.copc.laz",[1.001,2.001,1.002,2.002])],"links":[{"rel":"next","href":"pages/second","method":"POST","body":{"cursor":"two"}}]}),
            )
        } else {
            assert!(request.starts_with("POST /api/pages/second "));
            assert!(request.ends_with("{\"cursor\":\"two\"}"));
            response(
                json!({"features":[feature("second","tile2.copc.laz",[1.01,2.01,1.02,2.02]),feature("outside","outside.copc.laz",[5.,6.,7.,8.])]}),
            )
        }
    });
    let mut s = source();
    s.discovery.r#type = "stac_api".into();
    s.discovery.url = format!("{}/api", server.url);
    let result = discover(&s, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 2);
    assert_eq!(
        result.assets[0].surface.url,
        format!("{}/api/tile1.copc.laz", server.url)
    );
    assert_eq!(
        result.assets[1].surface.url,
        format!("{}/api/pages/tile2.copc.laz", server.url)
    );
}
#[test]
fn static_stac_recurses_all_items_and_respects_item_document_base() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, _| match target(request) {
        "/catalog.json" => response(
            json!({"type":"Catalog","links":[{"rel":"child","href":"sub/collection.json"}]}),
        ),
        "/sub/collection.json" => response(
            json!({"type":"Collection","links":[{"rel":"item","href":"one.json"},{"rel":"item","href":"two.json"}]}),
        ),
        "/sub/one.json" => response(feature("one", "../one.copc.laz", [1., 2., 1.01, 2.01])),
        "/sub/two.json" => response(feature("two", "../two.copc.laz", [1.02, 2.02, 1.03, 2.03])),
        _ => panic!("unexpected static STAC request"),
    });
    let mut s = source();
    s.discovery.r#type = "static_stac".into();
    s.discovery.url = format!("{}/catalog.json", server.url);
    let result = discover(&s, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert_eq!(result.assets.len(), 2);
    assert!(
        result
            .assets
            .iter()
            .all(|asset| asset.surface.url.starts_with(&server.url))
    );
}
#[test]
fn stac_cross_collection_pairs_require_same_survey_grid() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|_, _, _| {
        let mut dsm = feature("surface", "dsm.tif", [1., 2., 1.1, 2.1]);
        dsm["collection"] = json!("surface");
        dsm["assets"]["data"]["type"] = json!("image/tiff; application=geotiff");
        let mut dtm = dsm.clone();
        dtm["id"] = json!("ground");
        dtm["collection"] = json!("ground");
        dtm["assets"]["data"]["href"] = json!("dtm.tif");
        let mut wrong = dtm.clone();
        wrong["id"] = json!("wrong-survey");
        wrong["properties"]["3dep:usgs_id"] = json!("other-survey");
        response(json!({"features":[dsm,dtm,wrong]}))
    });
    let mut s = source();
    s.product = "dsm".into();
    s.discovery.r#type = "stac_api".into();
    s.discovery.collections = vec!["surface".into()];
    s.discovery.url = format!("{}/api", server.url);
    let mut g = s.clone();
    g.product = "dtm".into();
    g.discovery.collections = vec!["ground".into()];
    let ctx = context();
    let result =
        stac::discover_with_ground(&s, Some(&g), [1., 2., 1.1, 2.1], &mut Session::new(&ctx))
            .unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert!(
        result.assets[0]
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/dtm.tif")
    );
}

#[test]
fn stac_canelevation_pairs_numeric_cogs_not_virtual_rasters() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|_, _, _base| {
        response(json!({"features":[{
            "type":"Feature", "id":"QC-project-2018-1m", "collection":"hrdem-lidar",
            "bbox":[-71.3,45.3,-71.0,45.6],
            "properties":{"proj:epsg":3979,"datetime":"2018-08-24T12:00:00Z"},
            "assets":{
                "dsm":{"href":"https://canelevation-dem.s3.ca-central-1.amazonaws.com/hrdem-lidar/project-dsm.tif","type":"image/tiff; application=geotiff; profile=cloud-optimized"},
                "dtm":{"href":"https://canelevation-dem.s3.ca-central-1.amazonaws.com/hrdem-lidar/project-dtm.tif","type":"image/tiff; application=geotiff; profile=cloud-optimized"},
                "dtm-vrt":{"href":"https://canelevation-dem.s3.ca-central-1.amazonaws.com/hrdem-lidar/project-dtm.vrt","type":"application/xml"},
                "dsm-vrt":{"href":"https://canelevation-dem.s3.ca-central-1.amazonaws.com/hrdem-lidar/project-dsm.vrt","type":"application/xml"}
            }
        }]}))
    });
    let mut s = source();
    s.product = "dsm".into();
    s.discovery.r#type = "stac_api".into();
    s.discovery.url = format!("{}/stac/api", server.url);
    s.discovery.collections = vec!["hrdem-lidar".into()];
    s.discovery.asset_keys = vec!["dsm".into()];
    s.quality.horizontal_crs = "EPSG:3979".into();
    s.quality.vertical_datum = "CGVD2013".into();
    let result = discover(&s, [-71.21, 45.40, -71.20, 45.41], &context()).unwrap();
    assert!(result.complete, "{:?}", result.notes);
    assert_eq!(result.assets.len(), 1);
    let asset = &result.assets[0];
    assert!(asset.surface.url.ends_with("/project-dsm.tif"));
    assert!(
        asset
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/project-dtm.tif")
    );
    assert_eq!(asset.surface.epsg, Some(3979));
    assert_eq!(asset.surface.vertical_datum.as_deref(), Some("CGVD2013"));
}

#[test]
#[ignore = "requires public NRCan STAC and COG range access"]
fn live_canelevation_stac_pair_plans_and_builds_small_crop() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let directory = tempfile::tempdir().unwrap();
    let _restore = cache::TestRootRestore::replace(directory.path());
    let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let source = catalog.source("canada-canelevation-hrdem-lidar").unwrap();
    let area = crate::engine::lidar::geometry::RequestGeometry {
        frame: crate::engine::lidar::geometry::LocalFrame::centered(45.454, -71.15),
        rings: vec![vec![(-5., -5.), (5., -5.), (5., 5.), (-5., 5.), (-5., -5.)]],
        crops: vec![(-5., 5., -5., 5.)],
    };
    let bounds = super::super::area_bounds(&area);
    let ctx = ReadContext {
        resolution_m: None,
        cancel: Arc::new(AtomicBool::new(false)),
        generation: download_tracker::cancel_all_generation(),
        bounds,
    };
    let found = discover_in_catalog(
        source,
        &catalog,
        [bounds.west, bounds.south, bounds.east, bounds.north],
        &ctx,
    )
    .unwrap();
    assert!(
        !found.assets.is_empty(),
        "no public survey overlaps test crop"
    );
    let asset = &found.assets[0];
    assert!(asset.ground.is_some());
    let plan =
        super::super::rasters::plan_assets(std::slice::from_ref(asset), &area, 2., &ctx).unwrap();
    assert_eq!(plan.planning_failures(), 0, "{plan:?}");
    let crops = super::super::rasters::build_planned(&plan, asset, &area, 2., &ctx).unwrap();
    assert!(
        crops
            .iter()
            .any(|crop| crop.height.tile.has_any_valid_data())
    );
}
#[test]
fn arcgis_root_and_id_pagination_keep_all_tiles() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target.starts_with("/MapServer?") {
            return response(json!({"layers":[{"id":0,"subLayerIds":null}]}));
        }
        if target.starts_with("/MapServer/0?") {
            return response(json!({"maxRecordCount":1,"objectIdField":"OBJECTID"}));
        }
        if target.contains("returnIdsOnly=true") {
            return response(json!({"objectIds":[1,2]}));
        }
        let id = if target.contains("objectIds=1") { 1 } else { 2 };
        response(
            json!({"features":[{"attributes":{"OBJECTID":id,"DIRECT_DL":format!("{base}/tile{id}.las")},"geometry":{"rings":[[[1.,2.],[1.1,2.],[1.1,2.1],[1.,2.]]]}}]}),
        )
    });
    let mut s = source();
    s.discovery.r#type = "arcgis_map_server".into();
    s.discovery.url = format!("{}/MapServer", server.url);
    s.discovery
        .parameters
        .insert("asset_url_field".into(), json!("DIRECT_DL"));
    let result = discover(&s, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 2);
}

#[test]
fn arcgis_canelevation_preserves_project_and_skips_unidentified_surveys() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target.starts_with("/MapServer/1?") {
            return response(json!({"maxRecordCount":50000,"objectIdField":"OBJECTID"}));
        }
        if target.contains("returnIdsOnly=true") {
            return response(json!({"objectIds":[1,2,3]}));
        }
        response(json!({"features":[
            {"attributes":{"OBJECTID":1,"provider":"NRCan","project":"survey-A","url":format!("{base}/a.copc.laz")},"geometry":{"rings":[[[1.,2.],[1.1,2.],[1.1,2.1],[1.,2.]]]}},
            {"attributes":{"OBJECTID":2,"provider":"NRCan","project":"survey-B","url":format!("{base}/b.copc.laz")},"geometry":{"rings":[[[1.,2.],[1.1,2.],[1.1,2.1],[1.,2.]]]}},
            {"attributes":{"OBJECTID":3,"provider":"NRCan","project":"","url":format!("{base}/c.copc.laz")},"geometry":{"rings":[[[1.,2.],[1.1,2.],[1.1,2.1],[1.,2.]]]}}
        ]}))
    });
    let mut s = source();
    s.discovery.r#type = "arcgis_map_server".into();
    s.discovery.url = format!("{}/MapServer/1", server.url);
    s.discovery
        .parameters
        .insert("asset_url_field".into(), json!("url"));
    s.discovery
        .parameters
        .insert("acquisition_fields".into(), json!(["provider", "project"]));
    let result = discover(&s, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert!(!result.complete);
    assert_eq!(result.assets.len(), 2);
    assert_eq!(result.assets[0].acquisition_id, "[\"NRCan\",\"survey-A\"]");
    assert_eq!(result.assets[1].acquisition_id, "[\"NRCan\",\"survey-B\"]");
}

#[test]
#[ignore = "requires public NRCan ArcGIS and COPC range access"]
fn live_canelevation_point_cloud_discovers_and_builds_small_crop() {
    use crate::engine::lidar::{
        geometry::{LocalFrame, RequestGeometry},
        surface::remote_points,
    };
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let directory = tempfile::tempdir().unwrap();
    let _restore = cache::TestRootRestore::replace(directory.path());
    let catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let source = catalog.source("canada-canelevation-point-cloud").unwrap();
    let area = RequestGeometry {
        frame: LocalFrame::centered(43.2125, -79.985),
        rings: vec![vec![(-5., -5.), (5., -5.), (5., 5.), (-5., 5.), (-5., -5.)]],
        crops: vec![(-5., 5., -5., 5.)],
    };
    let bounds = super::super::area_bounds(&area);
    let ctx = ReadContext {
        resolution_m: None,
        cancel: Arc::new(AtomicBool::new(false)),
        generation: download_tracker::cancel_all_generation(),
        bounds,
    };
    let found = discover_in_catalog(
        source,
        &catalog,
        [bounds.west, bounds.south, bounds.east, bounds.north],
        &ctx,
    )
    .unwrap();
    let first = found
        .assets
        .first()
        .expect("known Ontario point-cloud coverage");
    assert_eq!(first.kind, AssetKind::Copc);
    assert!(first.acquisition_id.contains("Hamilton_Niagara_2021_2"));
    let same_project: Vec<_> = found
        .assets
        .iter()
        .filter(|asset| asset.acquisition_id == first.acquisition_id)
        .cloned()
        .collect();
    let plan = remote_points::plan_assets(&same_project, &area, 2., &ctx).unwrap();
    assert_eq!(plan.planning_failures(), 0, "{plan:?}");
    let built = remote_points::build_planned(&plan, &area, 2., &ctx).unwrap();
    assert!(built.report.failed_nodes.is_empty(), "{:?}", built.report);
    assert!(built.report.accepted_points > 0, "{:?}", built.report);
}
#[test]
fn mosaic_locks_pair_named_acquisitions_instead_of_whole_statewide_mosaics() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, _| {
        let target = target(request);
        if !target.contains("/query?") {
            return response(json!({"maxRecordCount":1000,"objectIdField":"OBJECTID"}));
        }
        if target.contains("returnIdsOnly=true") {
            return response(json!({"objectIds":[1]}));
        }
        response(
            json!({"features":[{"attributes":{"OBJECTID":if target.contains("/ground/"){21}else{11},"GroupName":"Survey_2020"},"geometry":{"rings":[[[1.,2.],[1.01,2.],[1.01,2.01],[1.,2.]]]}}]}),
        )
    });
    let mut s = source();
    s.product = "dsm".into();
    let surface = AssetSpec::new(format!("{}/surface/ImageServer", server.url));
    let ground = AssetSpec::new(format!("{}/ground/ImageServer", server.url));
    let ctx = context();
    let result = indexes::mosaic_pairs(
        &s,
        surface,
        ground,
        [1., 2., 1.1, 2.1],
        &mut Session::new(&ctx),
    )
    .unwrap();
    assert_eq!(result.assets.len(), 1);
    for (spec, id) in [
        (&result.assets[0].surface, 11),
        (result.assets[0].ground.as_ref().unwrap(), 21),
    ] {
        let url = reqwest::Url::parse(&spec.url).unwrap();
        let rule = url
            .query_pairs()
            .find(|(key, _)| key == "mosaicRule")
            .unwrap()
            .1
            .into_owned();
        let rule: Value = serde_json::from_str(&rule).unwrap();
        assert_eq!(rule["lockRasterIds"], json!([id]));
        assert_eq!(
            spec.bbox,
            Some([1., 2., 1.01, 2.01]),
            "a tiny corner hit must not become the full requested AOI"
        );
    }
}
fn las_tile() -> Vec<u8> {
    let mut builder = las::Builder::from((1, 4));
    builder.point_format = las::point::Format::new(6).unwrap();
    builder.transforms.x.scale = 1e-8;
    builder.transforms.y.scale = 1e-8;
    let mut writer = las::Writer::new(
        std::io::Cursor::new(Vec::new()),
        builder.into_header().unwrap(),
    )
    .unwrap();
    for (x, y) in [(1.001, 2.001), (1.002, 2.002)] {
        writer
            .write_point(las::Point {
                x,
                y,
                z: 5.,
                gps_time: Some(0.),
                return_number: 1,
                number_of_returns: 1,
                ..Default::default()
            })
            .unwrap();
    }
    writer.into_inner().unwrap().into_inner()
}
fn range_response(request: &str, bytes: &[u8]) -> Vec<u8> {
    let lower = request.to_ascii_lowercase();
    let range = lower
        .lines()
        .find_map(|line| line.strip_prefix("range: bytes="))
        .unwrap()
        .trim();
    let (start, end) = range.split_once('-').unwrap();
    let start: usize = start.parse().unwrap();
    let end: usize = end.parse().unwrap();
    let mut response=format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-{end}/{}\r\nETag: \"tile\"\r\nConnection: close\r\n\r\n",end-start+1,bytes.len()).into_bytes();
    response.extend_from_slice(&bytes[start..=end]);
    response
}
#[test]
fn s3_v2_normalizes_index_html_paginates_and_spatially_indexes_headers() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let tile = las_tile();
    let server = Server::new(move |request, _, _| {
        let target = target(request);
        if target.starts_with("/bucket?") || target.starts_with("/bucket/?") {
            assert!(target.contains("list-type=2"));
            assert!(target.contains("prefix=survey%2F"));
            let second = target.contains("continuation-token=two");
            let body = if second {
                "<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>survey/tile2.las</Key></Contents></ListBucketResult>"
            } else {
                "<ListBucketResult><IsTruncated>true</IsTruncated><NextContinuationToken>two</NextContinuationToken><Contents><Key>survey/tile1.las</Key></Contents></ListBucketResult>"
            };
            raw_response("application/xml", body.as_bytes())
        } else {
            range_response(request, &tile)
        }
    });
    let mut s = source();
    s.discovery.r#type = "s3_compatible".into();
    s.discovery.url = format!("{}/bucket/index.html?prefix=survey/", server.url);
    let result = discover(&s, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert!(result.complete, "{:?}", result.notes);
    assert_eq!(result.assets.len(), 2);
    assert!(result.assets.iter().all(|asset| asset.bbox.is_some()));
    assert!(server.count.load(Ordering::Acquire) >= 6);
}
#[test]
fn project_portal_pairs_only_numerical_products_from_same_project() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, _| {
        if target(request) == "/project" {
            response(
                json!([{"name":"Survey 2024","datasets":[{"XMin":1.,"YMin":2.,"XMax":1.1,"YMax":2.1}]}]),
            )
        } else {
            assert!(request.starts_with("POST /query "));
            response(
                json!([{"project_name":"Survey 2024","dataset_name":"DSM","dataset_id":2,"files":1},{"project_name":"Survey 2024","dataset_name":"DTM","dataset_id":3,"files":1},{"project_name":"Survey 2024","dataset_name":"DSM Hillshade","dataset_id":4,"files":1},{"project_name":"Survey 2024","dataset_name":"Point Cloud","dataset_id":5,"files":1}]),
            )
        }
    });
    let mut s = source();
    s.product = "dsm".into();
    s.discovery.url = format!("{}/project", server.url);
    s.discovery.parameters.insert(
        "aoi_query_endpoint".into(),
        json!(format!("{}/query", server.url)),
    );
    let ctx = context();
    let result =
        providers::project_portal(&s, [1., 2., 1.1, 2.1], &mut Session::new(&ctx), false).unwrap();
    assert_eq!(result.assets.len(), 1);
    assert_eq!(result.assets[0].year, 2024);
    assert!(result.assets[0].surface.url.contains("ids=2"));
    assert!(
        result.assets[0]
            .ground
            .as_ref()
            .unwrap()
            .url
            .contains("ids=3")
    );
}
#[test]
fn colorado_uuid_inventory_uses_post_tile_summaries_and_selects_las_format() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let g = json!({"geography":{"geography":{"coordinateSystemId":4326,"wellKnownText":"POLYGON ((1 2,1.1 2,1.1 2.1,1 2))"}}});
    let server = Server::new(move |request, _, _| match target(request) {
        "/api/lidar/datasets" => {
            let mut value = g.clone();
            value["model"] = json!({"title":"Survey 2022"});
            response(json!({"survey":value}))
        }
        "/api/lidar/formats" => response(json!({"las":{"name":"LAS"},"img":{"name":"IMG"}})),
        "/api/lidar/tileSummaries" => {
            assert!(request.starts_with("POST "));
            assert!(request.ends_with("[\"survey\"]"));
            let mut tile = g.clone();
            tile["model"] = json!({"fileSummaries":[{"format":"las"},{"format":"img"}]});
            response(json!({"survey":{"tile":tile}}))
        }
        _ => panic!("unexpected Colorado route"),
    });
    let mut s = source();
    s.discovery.url = format!("{}/api/lidar/datasets", server.url);
    let ctx = context();
    let result = providers::colorado(&s, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    assert_eq!(result.assets.len(), 1);
    assert!(
        result.assets[0]
            .surface
            .url
            .ends_with("/api/lidar/files/tile/las")
    );
    assert_eq!(result.assets[0].year, 2022);
}
#[test]
fn texas_joins_spatial_areas_to_all_paginated_point_resources() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target.starts_with("/wfs?") {
            return response(
                json!({"features":[{"properties":{"area_type_id":"area","download":"survey"},"geometry":{"type":"Polygon","coordinates":[[[1.,2.],[1.1,2.],[1.1,2.1],[1.,2.]]]}}]}),
            );
        }
        let second = target.contains("offset=1");
        let next = if second {
            Value::Null
        } else {
            json!(format!("{base}/resources?offset=1&area_type_id=area"))
        };
        response(
            json!({"results":[{"area_type_id":"area","resource_type_abbreviation":"SM-LPC","collection_id":"survey","resource_id":if second{"b"}else{"a"},"resource":format!("{base}/{}.zip",if second{"b"}else{"a"})}],"next":next}),
        )
    });
    let mut s = source();
    s.discovery.url = format!("{}/resources", server.url);
    s.discovery.parameters.insert(
        "spatial_index_url".into(),
        json!(format!("{}/wfs", server.url)),
    );
    let ctx = context();
    let result = providers::texas(&s, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    assert_eq!(result.assets.len(), 2);
    assert!(result.complete);
}
#[test]
fn json_pagination_cycles_and_discovery_budgets_never_certify_gaps() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|_, _, base| {
        response(json!({"features":[],"next":format!("{base}/inventory")}))
    });
    let mut s = source();
    s.discovery.r#type = "custom_json".into();
    s.discovery.url = format!("{}/inventory", server.url);
    let ctx = context();
    let result = indexes::inventory(&s, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    assert!(!result.complete);
    let mut session = Session::new(&ctx);
    session.pages = MAX_PAGES;
    assert_eq!(
        session.json(&s.discovery.url).unwrap_err().code,
        SurfaceErrorCode::SurfaceTooLarge
    );
}
#[test]
fn unbound_portals_and_proprietary_or_groundless_rasters_are_not_registered() {
    let mut s = source();
    s.discovery.r#type = "portal".into();
    s.discovery.url = "https://example.test/map".into();
    assert!(adapter(&s).is_none());
    assert!(unsupported_reason(&s).unwrap().contains("no bound"));
    s.discovery.r#type = "arcgis_image_server".into();
    s.product = "dsm".into();
    assert!(adapter(&s).is_none());
    assert!(
        unsupported_reason(&s)
            .unwrap()
            .contains("terrain companion")
    );
}

#[test]
fn state_feature_pairs_explicit_dsm_and_dtm_fields_with_uuid_file_names() {
    let mut source = source();
    source.product = "dsm".into();
    let feature = json!({"properties":{"OBJECTID":21,"DSM_URL":"https://example.test/a123.tif","DTM_URL":"https://example.test/b456.tif","HILLSHADE_URL":"https://example.test/pretty.tif","Year":2021},"bbox":[1.,2.,1.1,2.1]});
    let mut assets = Vec::new();
    indexes::collect_urls(
        &source,
        &feature,
        "https://example.test/",
        None,
        &mut assets,
    )
    .unwrap();
    assert_eq!(assets.len(), 1);
    assert_eq!(assets[0].year, 2021);
    assert!(assets[0].surface.url.ends_with("a123.tif"));
    assert!(assets[0].ground.as_ref().unwrap().url.ends_with("b456.tif"));
}

#[test]
fn catalog_clutter_registration_report() {
    let catalog: Value = serde_json::from_str(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut registered = 0;
    let mut blocked = 0;
    for value in catalog["sources"].as_array().unwrap() {
        let source: LidarSource = serde_json::from_value(value.clone()).unwrap();
        if !source.provides_surface_clutter() {
            continue;
        }
        if let Some(adapter) = adapter(&source) {
            registered += 1;
            println!("REGISTERED\t{}\t{}", source.id, adapter)
        } else {
            blocked += 1;
            let reason = unsupported_reason(&source)
                .unwrap_or_else(|| panic!("{} has no registration or concrete blocker", source.id));
            println!("BLOCKED\t{}\t{}", source.id, reason)
        }
    }
    println!(
        "TOTAL\tregistered={registered}\tblocked={blocked}\tclutter={}",
        registered + blocked
    );
    assert!(registered > 0);
    assert!(blocked > 0);
}

#[test]
fn catalog_registration_requires_concrete_bound_public_routes() {
    let catalog: Value = serde_json::from_str(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let source = |id: &str| -> LidarSource {
        serde_json::from_value(
            catalog["sources"]
                .as_array()
                .unwrap()
                .iter()
                .find(|value| value["id"] == id)
                .unwrap()
                .clone(),
        )
        .unwrap()
    };
    for (id, expected) in [
        ("la-lsu-atlas-raw-points", "louisiana"),
        ("mt-msl-dsm", "montana"),
        ("vt-vcgi-open-elevation", "vermont"),
        ("nd-dwr-lidar", "north_dakota"),
        ("sd-geological-survey-lidar", "south_dakota"),
        ("mn-mntopo-original-pointcloud", "minnesota"),
        ("oh-ogrip-geodata", "ohio"),
    ] {
        assert_eq!(adapter(&source(id)), Some(expected), "{id}");
    }
    for (id, reason) in [
        ("id-ilc-project-pointcloud", "Globus"),
        ("in-iu-isdp-point-cloud", "My Downloads"),
        ("in-iu-isdp-dsm", "My Downloads"),
        ("nc-ncem-sdd-point-cloud", "registered-account"),
        ("ky-dgi-first-return-dsm", "HTTP 400"),
        ("nh-granit-dsm", "2022"),
    ] {
        let source = source(id);
        assert!(adapter(&source).is_none(), "{id}");
        assert!(
            unsupported_reason(&source).unwrap().contains(reason),
            "{id}"
        );
    }
}

#[test]
fn metadata_reuse_keeps_cursor_pages_distinct_and_honors_cancellation_offline() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, _| {
        let page = if request.starts_with("POST ") {
            if request.contains(r#""cursor":"first""#) {
                3
            } else {
                4
            }
        } else if target(request).contains("token=one") {
            1
        } else {
            2
        };
        response(json!({"page":page}))
    });
    let ctx = context();
    let one = format!("{}/search?token=one", server.url);
    let two = format!("{}/search?token=two", server.url);
    assert_eq!(Session::new(&ctx).json(&one).unwrap()["page"], 1);
    assert_eq!(Session::new(&ctx).json(&one).unwrap()["page"], 1);
    assert_eq!(Session::new(&ctx).json(&two).unwrap()["page"], 2);
    assert_eq!(server.count.load(Ordering::Acquire), 2);
    let post = format!("{}/search", server.url);
    let first = json!({"cursor":"first"});
    let second = json!({"cursor":"second"});
    assert_eq!(
        Session::new(&ctx).post_json(&post, &first).unwrap()["page"],
        3
    );
    assert_eq!(
        Session::new(&ctx).post_json(&post, &first).unwrap()["page"],
        3
    );
    assert_eq!(
        Session::new(&ctx).post_json(&post, &second).unwrap()["page"],
        4
    );
    assert_eq!(server.count.load(Ordering::Acquire), 4);
    download_tracker::set_offline(true);
    assert_eq!(Session::new(&ctx).json(&one).unwrap()["page"], 1);
    assert_eq!(
        Session::new(&ctx).post_json(&post, &first).unwrap()["page"],
        3
    );
    assert_eq!(
        Session::new(&ctx)
            .json(&format!("{}/uncached", server.url))
            .unwrap_err()
            .code,
        SurfaceErrorCode::DownloadsOffline
    );
    ctx.cancel.store(true, Ordering::Release);
    assert_eq!(
        Session::new(&ctx).json(&one).unwrap_err().code,
        SurfaceErrorCode::Canceled
    );
    assert_eq!(server.count.load(Ordering::Acquire), 4);
}
#[test]
fn frozen_catalog_ground_binding_does_not_read_a_new_global_catalog() {
    let catalog: Value = serde_json::from_str(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut catalog: crate::engine::lidar::sources::SourceCatalog =
        serde_json::from_value(catalog).unwrap();
    let surface = catalog
        .sources
        .iter_mut()
        .find(|source| source.id == "microsoft-3dep-dsm")
        .unwrap();
    surface.discovery.r#type = "direct_raster".into();
    surface.discovery.url = "https://captured.example/dsm.tif".into();
    let source = surface.clone();
    let ground_id = source.ground.matching_source_id.as_deref().unwrap();
    let ground = catalog
        .sources
        .iter_mut()
        .find(|source| source.id == ground_id)
        .unwrap();
    ground.discovery.url = "https://captured.example/dtm.tif".into();
    let result = discover_in_catalog(&source, &catalog, [1., 2., 1.1, 2.1], &context()).unwrap();
    assert_eq!(
        result.assets[0].ground.as_ref().unwrap().url,
        "https://captured.example/dtm.tif"
    );
}

#[test]
fn direct_tiff_override_of_england_source_uses_the_raster_adapter() {
    let mut catalog = crate::engine::lidar::sources::SourceCatalog::parse(include_str!(concat!(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../.."),
        "/resources/sources/lidar_sources.json"
    )))
    .unwrap();
    let mut source = catalog.source("uk-england-ea-lidar").unwrap().clone();
    let area = [-0.13, 51.50, -0.12, 51.51];
    let context = context();
    let official = discover_in_catalog(&source, &catalog, area, &context).unwrap();
    assert_eq!(official.assets[0].kind, AssetKind::WcsPair);

    source.discovery.url = "https://example.test/dsm.tif".into();
    catalog
        .sources
        .iter_mut()
        .find(|entry| Some(entry.id.as_str()) == source.ground.matching_source_id.as_deref())
        .unwrap()
        .discovery
        .url = "https://example.test/dtm.tif".into();
    let replacement = discover_in_catalog(&source, &catalog, area, &context).unwrap();
    let asset = &replacement.assets[0];
    assert_eq!(asset.kind, AssetKind::RasterPair);
    assert_eq!(asset.surface.url, "https://example.test/dsm.tif");
    assert_eq!(
        asset.ground.as_ref().unwrap().url,
        "https://example.test/dtm.tif"
    );
}

#[test]
fn north_dakota_anonymous_cookie_and_form_session_yields_permanent_las_urls() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let frame = crate::engine::lidar::remote::crs::Transform::new(2266).unwrap();
    let (x, y) = frame.to_source(-100., 47.).unwrap();
    let bounds = format!("{},{},{},{}", x - 100., y - 100., x + 100., y + 100.);
    let server = Server::new(move |request, index, _| match index {
        0 => {
            let body = b"<script>var tstr = \"goop=anonymous\";</script>";
            let mut response=format!("HTTP/1.1 200 OK\r\nSet-Cookie: PHPSESSID=fixture-session; HttpOnly\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",body.len()).into_bytes();
            response.extend_from_slice(body);
            response
        }
        1 => {
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("cookie: phpsessid=fixture-session")
            );
            assert!(request.contains("getall=true"));
            response(json!({"stat":"NICE","token":"next","projects":[]}))
        }
        2 => {
            assert!(request.contains("mapext="));
            response(
                json!({"stat":"NICE","token":"selected","projects":[{"project":"Survey 2020","status":"Completed","v_datum":"NAVD88 Units-meters","start_date":"2020-01-01"}]}),
            )
        }
        3 => {
            assert!(target(request).ends_with("/downloadAerial.php"));
            assert!(request.contains("LAS%2CLAS_Classified"));
            response(
                json!({"stat":"NICE","project":[{"httpPath":"/data","files":[{"file":"tile.las","bounds":bounds}]}]}),
            )
        }
        _ => panic!("unexpected ND request"),
    });
    let mut source = source();
    source
        .discovery
        .parameters
        .insert("portal_url".into(), json!(format!("{}/", server.url)));
    let ctx = context();
    let result = providers::north_dakota(
        &source,
        [-100.01, 46.99, -99.99, 47.01],
        &mut Session::new(&ctx),
    )
    .unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert!(result.assets[0].surface.url.ends_with("/data/tile.las"));
    assert!(!result.assets[0].surface.url.contains("anonymous"));
    assert_eq!(result.assets[0].year, 2020);
    assert_eq!(server.count.load(Ordering::Acquire), 4);
}
#[test]
fn louisiana_quarter_quad_binding_pairs_raw_and_edited_csv_with_declared_units() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|_, _, _| {
        response(
            json!({"features":[{"properties":{"QUAD":"2908901","QQ":"nw","TASK":"05"},"bbox":[1.,2.,1.1,2.1]}]}),
        )
    });
    let mut source = source();
    source.discovery.url = format!("{}/index.json", server.url);
    let ctx = context();
    let result =
        providers::louisiana(&source, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    let asset = &result.assets[0];
    assert_eq!(asset.kind, AssetKind::CsvPair);
    assert!(
        asset
            .surface
            .url
            .ends_with("/la_lidar_points_raw/2908901nw_raw.zip")
    );
    assert!(
        asset
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/la_lidar_points_edited/2908901nw_edited.zip")
    );
    assert_eq!(asset.surface.epsg, Some(26915));
    assert_eq!(asset.surface.vertical_scale_m, Some(0.3048));
}
#[test]
fn montana_project_layer_binds_actual_dsm_and_hfdem_mosaic_archives() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target == "/project/" {
            return raw_response("text/html", br#"<a href="Mosaics/">Mosaics</a>"#);
        }
        if target == "/project/Mosaics/" {
            return raw_response("text/html",br#"<a href="DSM.zip">DSM</a><a href="HFDEM.zip">DEM</a><a href="Hillshade.zip">HS</a>"#);
        }
        if target.contains("returnIdsOnly=true") {
            return response(json!({"objectIds":[1]}));
        }
        if target.contains("/query?") {
            return response(
                json!({"features":[{"properties":{"DSM":"Available for Download","ProjectName":"Survey2020","ProjectDownload":format!("{base}/project"),"NativeProjectedCoordSys":"6514","NativeVerticalDatum":"NAVD88","NativeVerticalUnits":"meters","Year_Collected":2020},"bbox":[1.,2.,1.1,2.1]}]}),
            );
        }
        response(json!({"maxRecordCount":1000}))
    });
    let mut source = source();
    source.product = "dsm".into();
    source.discovery.url = format!("{}/MapServer", server.url);
    let ctx = context();
    let result = providers::montana(&source, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert!(result.assets[0].surface.url.ends_with("/Mosaics/DSM.zip"));
    assert!(
        result.assets[0]
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/Mosaics/HFDEM.zip")
    );
    assert_eq!(result.assets[0].surface.epsg, Some(6514));
}
#[test]
fn vermont_uses_spatial_indexes_and_exact_tilenum_pairs() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target.starts_with("/MapServer?") {
            return response(
                json!({"layers":[{"id":10,"name":"Index_ElevationOther_DSMFR0p35M2023"},{"id":20,"name":"Index_ElevationDEM_DEMHF0p35M2023"},{"id":30,"name":"Index_ElevationOther_NDSM0p35M2023"}]}),
            );
        }
        if target.contains("returnIdsOnly=true") {
            return response(json!({"objectIds":[1]}));
        }
        if target.contains("/query?") {
            return response(
                json!({"features":[{"properties":{"TILENUM":"T1","DOWNLOAD_G":format!("{base}/{}.tif",if target.contains("/10/"){"surface"}else{"ground"})},"bbox":[1.,2.,1.1,2.1]}]}),
            );
        }
        response(json!({"maxRecordCount":1000}))
    });
    let mut source = source();
    source.product = "dsm".into();
    source.discovery.parameters.insert(
        "tile_index_url".into(),
        json!(format!("{}/MapServer", server.url)),
    );
    let ctx = context();
    let result = providers::vermont(&source, [1., 2., 1.1, 2.1], &mut Session::new(&ctx)).unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert_eq!(result.assets[0].year, 2023);
    assert!(
        result.assets[0]
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/ground.tif")
    );
}
#[test]
fn utah_path_tile_extension_schema_constructs_and_pairs_numerical_archive_urls() {
    let mut source = source();
    source.product = "dsm".into();
    let mut found = Discovery {
        complete: true,
        ..Default::default()
    };
    for product in ["DSMs", "DEMs"] {
        indexes::collect_urls(&source,&json!({"PATH":format!("https://example.test/utah2020/{product}/"),"TILE":"11SQC6127","EXT":".zip","TILE_INDEX":"LiDAR2020_SouthernUtah"}),"https://example.test/",Some([1.,2.,1.1,2.1]),&mut found.assets).unwrap();
    }
    indexes::pair_rasters(&source, &mut found);
    assert_eq!(found.assets.len(), 1);
    assert_eq!(found.assets[0].year, 2020);
    assert!(found.assets[0].surface.url.ends_with("/DSMs/11SQC6127.zip"));
    assert!(
        found.assets[0]
            .ground
            .as_ref()
            .unwrap()
            .url
            .ends_with("/DEMs/11SQC6127.zip")
    );
}

#[test]
fn south_dakota_spatial_county_selection_follows_only_public_point_archives() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let server = Server::new(|request, _, base| {
        let target = target(request);
        if target.starts_with("/counties/query?") {
            if target.contains("returnIdsOnly=true") {
                return response(json!({"objectIds":[1,2]}));
            }
            return response(json!({"features":[
                {"properties":{"STATE":"46","BASENAME":"Harding"},"bbox":[-104.,45.,-103.,46.]},
                {"properties":{"STATE":"30","BASENAME":"Carter"},"bbox":[-104.,45.,-103.,46.]}
            ]}));
        }
        if target.starts_with("/counties?") {
            return response(json!({"maxRecordCount":1000}));
        }
        let html = if target == "/statewide/" {
            "<a href='harding/'>Harding</a><a href='other/'>Other</a>"
        } else if target == "/statewide/harding/" {
            "<a href='../'>Parent</a><a href='2019_survey/'>Survey</a>"
        } else if target == "/statewide/harding/2019_survey/" {
            "<a href='LAZ.zip'>Points</a><a href='DEM.zip'>Ground</a><a href='Tile_Index.zip'>Index</a><a href='Dataset%20Metadata/'>Metadata</a>"
        } else {
            panic!("unexpected SD route {base}{target}")
        };
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        )
        .into_bytes()
    });
    let mut source = source();
    source.discovery.parameters.insert(
        "county_index_url".into(),
        json!(format!("{}/counties", server.url)),
    );
    source.discovery.parameters.insert(
        "archive_url".into(),
        json!(format!("{}/statewide/", server.url)),
    );
    let ctx = context();
    let result = providers::south_dakota(
        &source,
        [-103.9, 45.1, -103.8, 45.2],
        &mut Session::new(&ctx),
    )
    .unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert_eq!(result.assets[0].year, 2019);
    assert_eq!(
        result.assets[0].surface.bbox,
        Some([-104., 45., -103., 46.])
    );
    assert!(
        result.assets[0]
            .surface
            .url
            .ends_with("/harding/2019_survey/LAZ.zip")
    );
}

#[test]
fn indiana_calibrates_published_grid_and_queries_only_intersecting_prefixes() {
    let _guard = cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let _state = State::running();
    let frame = crate::engine::lidar::remote::crs::Transform::new(2968).unwrap();
    let (lon, lat) = frame.to_wgs84(2657500., 967500.).unwrap();
    let area = [lon - 0.00001, lat - 0.00001, lon + 0.00001, lat + 0.00001];
    let server = Server::new(move |request, _, base| {
        let target = target(request);
        if target.starts_with("/acquisition/query?") {
            return if target.contains("returnIdsOnly=true") {
                response(json!({"objectIds":[1]}))
            } else {
                response(json!({"features":[{"properties":{"field4":1577836800000i64}}]}))
            };
        }
        if target.starts_with("/acquisition?") {
            return response(json!({"maxRecordCount":1000}));
        }
        if target.ends_with(".copc.metadata.json") {
            return response(
                json!({"metadata":{"minx":2655000.,"miny":965000.,"maxx":2659999.99,"maxy":969999.99,"srs":{"horizontal":"AUTHORITY[\"EPSG\",\"2968\"]","vertical":"NAVD88","units":{"horizontal":"US survey foot","vertical":"US survey foot"}}}}),
            );
        }
        if target.ends_with(".copc_footprint.geojson") {
            return response(json!({"type":"FeatureCollection","features":[{"bbox":area}]}));
        }
        let parsed = reqwest::Url::parse(&format!("{base}{target}")).unwrap();
        let prefix = parsed
            .query_pairs()
            .find(|(key, _)| key == "prefix")
            .unwrap()
            .1
            .into_owned();
        let (element, field, value) = match prefix.as_str() {
            "copc/statewide/" => ("CommonPrefixes", "Prefix", "copc/statewide/2020/"),
            "copc/statewide/2020/" => ("CommonPrefixes", "Prefix", "copc/statewide/2020/SPW/"),
            "copc/statewide/2020/SPW/" => {
                ("CommonPrefixes", "Prefix", "copc/statewide/2020/SPW/ql2/")
            }
            "copc/statewide/2020/SPW/ql2/" => {
                assert!(
                    target.contains("max-keys=1"),
                    "unbounded statewide branch scan"
                );
                (
                    "Contents",
                    "Key",
                    "copc/statewide/2020/SPW/ql2/IN2020_26550965_12.copc.laz",
                )
            }
            "copc/statewide/2020/SPW/ql2/IN2020_26550965_" => (
                "Contents",
                "Key",
                "copc/statewide/2020/SPW/ql2/IN2020_26550965_12.copc.laz",
            ),
            _ => panic!("unexpected spatial prefix {prefix}"),
        };
        let xml = format!(
            "<ListBucketResult><IsTruncated>false</IsTruncated><{element}><{field}>{value}</{field}></{element}></ListBucketResult>"
        );
        raw_response("application/xml", xml.as_bytes())
    });
    let mut source = source();
    source
        .discovery
        .parameters
        .insert("bucket_url".into(), json!(format!("{}/", server.url)));
    source.discovery.parameters.insert(
        "acquisition_index_url".into(),
        json!(format!("{}/acquisition", server.url)),
    );
    let result = indiana::discover(&source, area, &mut Session::new(&context())).unwrap();
    assert!(result.complete);
    assert_eq!(result.assets.len(), 1);
    assert_eq!(result.assets[0].year, 2020);
    assert_eq!(result.assets[0].surface.epsg, Some(2968));
    assert_eq!(result.assets[0].surface.bbox, Some(area));
    assert_eq!(server.count.load(Ordering::Acquire), 10);
}
