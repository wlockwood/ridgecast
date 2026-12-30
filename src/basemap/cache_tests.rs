use super::{
    BaseMap,
    cache::{TileCache, inspect, tiles},
};
use crate::engine::{download_tracker as tracker, terrain::RasterBounds};
use crate::export_job::ExportControl;
use crate::offline_task::Status;
use http_cache::HttpResponse;
use std::time::Duration;

#[test]
fn normal_cache_entry_requires_a_decodable_tile_from_the_selected_provider() {
    use walkers::Tiles;
    let _offline = tracker::TestOfflineScope::new();
    let dir = tempfile::tempdir().unwrap();
    let bounds = RasterBounds {
        west: 1.,
        east: 1.1,
        south: 1.,
        north: 1.1,
    };
    let source = BaseMap::Topographic;
    let tile = tiles(bounds, [3, 3]).unwrap()[0];
    let cache = TileCache::new(dir.path(), source).unwrap();
    let url = source.url(tile);
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::new(256, 256)
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    let report = |source, zooms| {
        inspect(
            dir.path(),
            source,
            zooms,
            bounds,
            false,
            &Default::default(),
        )
        .unwrap()
    };
    assert_eq!(report(source, [3, 3]).status, Status::Missing);
    for (body, expected) in [
        (b"damaged".to_vec(), Status::Missing),
        (png.into_inner(), Status::Ready),
    ] {
        let mut headers = http::HeaderMap::new();
        headers.insert("cache-control", "public, max-age=3600".parse().unwrap());
        cache
            .store_fixture(
                &url,
                HttpResponse {
                    body,
                    headers: (&headers).into(),
                    status: 200,
                    url: url.parse().unwrap(),
                    version: http_cache::HttpVersion::Http11,
                    metadata: None,
                },
            )
            .unwrap();
        assert_eq!(report(source, [3, 3]).status, expected);
    }
    let mut map =
        crate::map::tiles::MapManager::new(Default::default(), Some(dir.path().to_owned()), source);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(piece) = map.topographic_tiles.at(walkers::TileId {
            x: tile.x,
            y: tile.y,
            zoom: tile.zoom,
        }) {
            assert_eq!(piece.uv, crate::map::tiles::whole_tile_uv());
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "cold offline map did not restore the prepared tile"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(report(source, [3, 4]).status, Status::Partial);
    assert_eq!(report(BaseMap::Road, [3, 3]).status, Status::Missing);
    assert_eq!(report(source, [17, 18]).status, Status::Unsupported);
    assert_eq!(report(BaseMap::Satellite, [19, 23]).status, Status::Capped);
    let cancel = ExportControl::default();
    cancel.cancel();
    assert!(inspect(dir.path(), source, [3, 3], bounds, false, &cancel).is_err());
}
