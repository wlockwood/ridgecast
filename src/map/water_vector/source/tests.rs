use super::*;
use std::cell::Cell;

#[test]
fn failed_tile_cache_write_reports_the_operation_path_and_os_error() {
    let directory = tempfile::tempdir().unwrap();
    let blocked = directory.path().join("file-instead-of-directory");
    std::fs::write(&blocked, b"block directory creation").unwrap();
    let path = blocked.join("6/2/3.mvt");
    let error = write_tile(&path, b"complete payload", &|| false).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("create cache directory"), "{message}");
    assert!(message.contains(&path.display().to_string()), "{message}");
    assert!(message.contains("os error"), "{message}");
}

#[test]
fn failed_sidecar_publication_reports_the_sidecar_path() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("water.mvt");
    let sidecar = path.with_extension("mvt.json");
    std::fs::create_dir(&sidecar).unwrap();
    let error = write_tile(&path, b"complete payload", &|| false).unwrap_err();
    assert!(
        matches!(&error, CacheWriteError::Io { operation: "publish cache file", path, error } if path == &sidecar && error.raw_os_error().is_some())
    );
    assert!(error.to_string().contains(&sidecar.display().to_string()));
    assert!(read_tile(&path, &|| false).is_err());
}

#[test]
fn canceled_tile_replacement_preserves_the_previous_integrity_checked_payload() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("water.mvt");
    write_tile(&path, b"previous complete payload", &|| false).unwrap();

    // The first checkpoint hashes the replacement; the second starts its
    // preparation. Cancellation at the final publication checkpoint must
    // leave both files from the previous usable tile intact.
    let checkpoints = Cell::new(0);
    let canceled = || {
        checkpoints.set(checkpoints.get() + 1);
        checkpoints.get() >= 3
    };
    assert!(matches!(
        write_tile(&path, b"replacement complete payload", &canceled),
        Err(CacheWriteError::Canceled)
    ));
    assert_eq!(
        read_tile(&path, &|| false).unwrap(),
        b"previous complete payload"
    );
}

fn metadata(template: &str, max_zoom: u8) -> serde_json::Value {
    serde_json::json!({
        "tilejson": "3.0.0",
        "tiles": [template],
        "minzoom": 0,
        "maxzoom": max_zoom,
        "scheme": "xyz",
        "attribution": "OpenMapTiles © OpenStreetMap contributors"
    })
}

#[test]
fn metadata_accepts_only_the_configured_https_provider_and_valid_zoom_ranges() {
    let approved = "https://tiles.openfreemap.org/planet/fixture/{z}/{x}/{y}.pbf";
    assert!(parse(metadata(approved, 14), 1).is_ok());
    for template in [
        "http://tiles.openfreemap.org/planet/{z}/{x}/{y}",
        "https://example.org/{z}/{x}/{y}",
        "https://tiles.openfreemap.org.example.org/{z}/{x}/{y}",
        "https://user:secret@tiles.openfreemap.org/{z}/{x}/{y}",
        "https://tiles.openfreemap.org:8443/{z}/{x}/{y}",
        "https://tiles.openfreemap.org/{z}/{x}/{unknown}",
    ] {
        assert!(
            parse(metadata(template, 14), 1).is_err(),
            "accepted {template}"
        );
    }
    assert!(parse(metadata(approved, 5), 1).is_err());
    assert!(parse(metadata(approved, 23), 1).is_err());
    let mut invalid = metadata(approved, 14);
    invalid["minzoom"] = 15.into();
    assert!(parse(invalid, 1).is_err());
    let mut invalid = metadata(approved, 14);
    invalid["scheme"] = "tms".into();
    assert!(parse(invalid, 1).is_err());
}

#[test]
fn changed_template_uses_a_new_namespace_and_stale_metadata_survives_restart() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("metadata.json");
    let old = parse(
        metadata("https://tiles.openfreemap.org/planet/old/{z}/{x}/{y}", 14),
        1,
    )
    .unwrap();
    save_metadata(&path, &old).unwrap();
    let loaded = load_metadata(&path).unwrap();
    assert_eq!(
        loaded.fetched, 1,
        "cache age must not prevent offline loading"
    );
    assert_eq!(loaded.namespace, old.namespace);
    assert_eq!(loaded.template, old.template);
    let new = parse(
        metadata("https://tiles.openfreemap.org/planet/new/{z}/{x}/{y}", 14),
        1,
    )
    .unwrap();
    assert_ne!(new.namespace, old.namespace);
    let changed_detail = parse(metadata(&old.template, 13), 1).unwrap();
    assert_ne!(changed_detail.namespace, old.namespace);
}

#[test]
fn cache_integrity_rejects_a_valid_but_truncated_protobuf_prefix_and_same_length_corruption() {
    use crate::map::water_vector::{decode, test_utils::EMPTY_WATER};
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("water.mvt");
    let mut raw = EMPTY_WATER.to_vec();
    raw.extend_from_slice(&[0x08, 0x01]);
    write_tile(&path, &raw, &|| false).unwrap();
    assert_eq!(read_tile(&path, &|| false).unwrap(), raw);
    assert!(
        decode::decode(EMPTY_WATER, &|| false)
            .unwrap()
            .polygons
            .is_empty()
    );
    std::fs::write(&path, EMPTY_WATER).unwrap();
    assert!(read_tile(&path, &|| false).is_err());
    *raw.last_mut().unwrap() = 2;
    std::fs::write(&path, &raw).unwrap();
    assert!(read_tile(&path, &|| false).is_err());
    std::fs::remove_file(path.with_extension("mvt.json")).unwrap();
    assert!(read_tile(&path, &|| false).is_err());
}

#[test]
fn completed_atomic_writes_leave_only_the_payload_and_integrity_sidecar() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("water.mvt");
    write_tile(&path, b"complete payload", &|| false).unwrap();
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    assert_eq!(read_tile(&path, &|| false).unwrap(), b"complete payload");
    write_tile(&path, b"second complete payload", &|| false).unwrap();
    assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    assert_eq!(
        read_tile(&path, &|| false).unwrap(),
        b"second complete payload"
    );
}

#[test]
fn bounded_cache_reads_and_gzip_expansion_reject_oversized_input() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("oversized");
    std::fs::write(&path, [0u8; 257]).unwrap();
    assert!(read_bounded(&path, 256).is_err());
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(&[0u8; 512]).unwrap();
    let compressed = encoder.finish().unwrap();
    assert!(compressed.len() < 256);
    assert!(decompress_limit(&compressed, 256, &|| false).is_err());
    assert!(decompress_limit(&compressed, 512, &|| true).is_err());
    assert_eq!(
        decompress_limit(&compressed, 512, &|| false).unwrap(),
        [0u8; 512]
    );
}

#[test]
fn work_offline_sends_zero_metadata_or_tile_requests_even_on_cache_misses() {
    let _scope = download_tracker::TestOfflineScope::new();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let proxy =
        reqwest::Proxy::https(format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let client = Client::builder()
        .proxy(proxy)
        .timeout(Duration::from_secs(2))
        .build()
        .unwrap();
    let source = parse(
        metadata(
            "https://tiles.openfreemap.org/planet/fixture/{z}/{x}/{y}",
            14,
        ),
        1,
    )
    .unwrap();
    let generation = download_tracker::cancel_all_generation();
    assert!(fetch_metadata(&client, generation, &|| false).is_err());
    assert!(
        fetch_tile(
            &client,
            &source,
            TileId {
                x: 2,
                y: 3,
                zoom: 14
            },
            generation,
            &|| false
        )
        .is_err()
    );
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[test]
fn payload_sidecar_and_metadata_are_charged_to_the_map_tiles_budget() {
    use crate::engine::disk_cache::{
        CacheCategory, CacheDirectories, CacheLease, total_leased_bytes,
    };
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    let water = root.join("water_vector");
    let metadata_path = water.join("metadata.json");
    let source = parse(
        metadata(
            "https://tiles.openfreemap.org/planet/fixture/{z}/{x}/{y}",
            14,
        ),
        1,
    )
    .unwrap();
    save_metadata(&metadata_path, &source).unwrap();
    let path = water.join(&source.namespace).join("14/2/3.mvt");
    write_tile(&path, b"complete payload", &|| false).unwrap();
    let paths = [metadata_path, path.clone(), path.with_extension("mvt.json")];
    let expected: u64 = paths
        .iter()
        .map(|path| std::fs::metadata(path).unwrap().len())
        .sum();
    let _leases: Vec<_> = paths
        .iter()
        .map(|path| CacheLease::acquire(path.clone()))
        .collect();
    let directories = CacheDirectories::from_roots(
        root,
        &root.join("terrain"),
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    assert_eq!(
        total_leased_bytes(CacheCategory::MapTiles, &directories),
        expected
    );
    assert_eq!(total_leased_bytes(CacheCategory::Terrain, &directories), 0);
}
