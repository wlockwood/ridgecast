use super::*;
use std::cell::Cell;
thread_local! { static WALKS: Cell<usize> = const { Cell::new(0) }; }
pub(super) fn record_walk() {
    WALKS.set(WALKS.get() + 1);
}
pub(super) fn fixture(label: &str) -> (PathBuf, PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("ridgecast-pb06-{label}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let terrain = root.join("terrain");
    let cover = root.join("cover");
    for (directory, _) in crate::engine::terrain::inventory::coverage_sources() {
        fs::create_dir_all(terrain.join(directory)).unwrap();
    }
    fs::create_dir_all(&cover).unwrap();
    (root, terrain, cover)
}
pub(super) fn bounds() -> RasterBounds {
    RasterBounds {
        west: -122.6,
        east: -122.4,
        south: 47.4,
        north: 47.6,
    }
}
#[test]
fn batch_inventory_exact_original_files_configuration_and_failures() {
    let (root, terrain, cover) = fixture("exact");
    let mut config = crate::engine::terrain::TerrainManagerConfig::default();
    let queries = [
        bounds(),
        RasterBounds {
            west: -100.2,
            east: -99.8,
            south: 19.2,
            north: 19.8,
        },
        RasterBounds {
            west: -180.0,
            east: 180.0,
            south: -90.0,
            north: 90.0,
        },
    ];
    for step in 0..8 {
        match step {
            1 => fs::write(terrain.join("3dep13/USGS_13_n48w123.tif"), b"first").unwrap(),
            2 => fs::write(
                terrain.join("3dep13/USGS_13_n48w123.tif"),
                b"replacement with different length",
            )
            .unwrap(),
            3 => fs::write(cover.join("nlcd_n47_w123.tif"), b"landcover").unwrap(),
            4 => fs::write(terrain.join("3dep13/USGS_13_n20w100.tif"), b"unrelated").unwrap(),
            5 => {
                fs::remove_file(terrain.join("3dep13/USGS_13_n48w123.tif")).unwrap();
            }
            6 => {
                config.enable_3dep = false;
                config.fallback_elevation_m = -0.0;
            }
            7 => {
                fs::remove_dir_all(&cover).unwrap();
            }
            _ => {}
        }
        let expected: Vec<_> = queries
            .iter()
            .map(|&q| inventory_oracle::fingerprint_files(&terrain, &cover, &config, q, || true))
            .collect();
        assert_eq!(
            fingerprint_batch_files(&terrain, &cover, &config, &queries, || true),
            expected,
            "step={step}"
        );
    }
    let _ = fs::remove_dir_all(root);
}
#[test]
fn batch_inventory_walks_once_per_checkpoint() {
    let (root, terrain, cover) = fixture("work");
    let queries = vec![bounds(); 64];
    WALKS.set(0);
    let values = fingerprint_batch_files(
        &terrain,
        &cover,
        &crate::engine::terrain::TerrainManagerConfig::default(),
        &queries,
        || true,
    );
    assert!(values.iter().all(Option::is_some));
    assert_eq!(
        WALKS.get(),
        crate::engine::terrain::inventory::coverage_sources().len() + 1,
        "directory walks for64 nodes"
    );
    let _ = fs::remove_dir_all(root);
}

thread_local! { pub(super) static STATS: Cell<usize> = const { Cell::new(0) }; }
pub(super) fn record_stat() {
    STATS.set(STATS.get() + 1);
}
#[test]
fn batch_inventory_stats_only_unique_intersections() {
    let (root, terrain, cover) = fixture("stats");
    fs::write(terrain.join("3dep13/USGS_13_n48w123.tif"), b"intersecting").unwrap();
    for lat in 1..=40 {
        for lon in 1..=10 {
            fs::write(
                terrain.join(format!("3dep13/USGS_13_n{lat:02}w{lon:03}.tif")),
                b"unrelated",
            )
            .unwrap();
        }
    }
    let queries = vec![bounds(); 64];
    let config = crate::engine::terrain::TerrainManagerConfig::default();
    let old: Vec<_> = queries
        .iter()
        .map(|&q| inventory_oracle::fingerprint_files(&terrain, &cover, &config, q, || true))
        .collect();
    WALKS.set(0);
    STATS.set(0);
    assert_eq!(
        fingerprint_batch_files(&terrain, &cover, &config, &queries, || true),
        old
    );
    assert_eq!(
        WALKS.get(),
        crate::engine::terrain::inventory::coverage_sources().len() + 1
    );
    assert_eq!(
        STATS.get(),
        1,
        "one relevant file stat across64nodes; no unrelated stats"
    );
    let _ = fs::remove_dir_all(root);
}
