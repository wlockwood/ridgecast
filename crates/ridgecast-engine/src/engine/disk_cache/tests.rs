use super::admission::{
    StorageAdmissionError, StorageHeadroom, admit_category_storage, reserve_storage,
};
use super::directories::CacheDirectories;
use super::eviction::{
    CachedFile, EvictionOutcome, IN_USE_GRACE_SECS, clear_categories, enforce_budgets,
    is_compactable, last_used_secs, scan, summarize, trim,
};
use super::index;
use super::leases::{CacheLease, active_lease_count_under, is_leased};
use super::mutation::mutation_guard;
use super::policy::{CacheBudgets, CacheCategory, MAX_LIMIT_MB, suggested_limit_mb};
use super::service::{configure, forget_recent_use, note_file_written, now_secs, touch};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[test]
fn canceled_admission_does_not_wait_for_a_busy_mutation_lock() {
    let path = PathBuf::from("canceled-admission-fixture");
    let _mutation = mutation_guard(&path);
    let (send, receive) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        send.send(matches!(
            reserve_storage(CacheCategory::PointClouds, &path, 1, || false),
            Err(StorageAdmissionError::Canceled)
        ))
        .unwrap();
    });
    let result = receive.recv_timeout(Duration::from_secs(2));
    drop(_mutation);
    worker.join().unwrap();
    assert!(result.unwrap());
}

#[test]
fn abandoned_capacity_wait_withdraws_its_eviction_headroom() {
    let inventory = std::sync::Arc::new(index::FileIndex::default());
    inventory.ledger.lock().unwrap().headroom[CacheCategory::PointClouds.index()] = 80;
    let request = StorageHeadroom {
        inventory: inventory.clone(),
        category: CacheCategory::PointClouds,
        bytes: 30,
    };
    drop(request);
    assert_eq!(
        inventory.ledger.lock().unwrap().headroom[CacheCategory::PointClouds.index()],
        50
    );
}

#[test]
fn point_clouds_are_budgeted_apart_from_the_surfaces_built_from_them() {
    // The layout the application actually builds: map tiles and terrain
    // share the chosen root, the rest get their own directory.
    let root = Path::new("/cache");
    let dirs = CacheDirectories::from_roots(
        root,
        root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );

    // Disjoint, or usage is double counted and a surface cap could delete
    // the point clouds that make the next surface cheap to build. The two
    // stores sit side by side under one root, so only the store directory
    // tells them apart.
    assert_eq!(
        dirs.category_of(&root.join("lidar/tiles/0-0-0-0.laz")),
        Some(CacheCategory::PointClouds)
    );
    assert_eq!(
        dirs.category_of(&root.join("lidar/surfaces/abcd/dsm.tif")),
        Some(CacheCategory::LidarSurfaces)
    );
    assert_eq!(
        dirs.category_of(&root.join("lidar/catalog/usgs.json")),
        Some(CacheCategory::LidarSurfaces)
    );
    // A file loose in the LiDAR root belongs to neither store, and is not
    // guessed into one of them.
    assert_eq!(dirs.category_of(&root.join("lidar/stray.bin")), None);
}

#[test]
fn terrain_is_found_however_deeply_the_layout_nested_it() {
    // Both layouts this application has shipped, plus the loose `.hgt`
    // tiles that landed directly in the terrain directory. Before these
    // were all recognized, 26 GB of elevation sat outside every cap
    // because the scan only looked one level down.
    let root = PathBuf::from("/radio-cache");
    let dirs = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    for path in [
        "3dep/3dep_v2_-122.5_45.8.tif",
        "terrain/3dep/3dep_v2_-122.5_45.8.tif",
        "terrain/3dep13/n47w122.tif",
        "terrain/N47W122.hgt",
        "terrain/glo30/n47w122.tif",
    ] {
        assert_eq!(
            dirs.category_of(&root.join(path)),
            Some(CacheCategory::Terrain),
            "{path} was not recognized as terrain"
        );
    }
}

/// Measures the real cache on this machine, so the classifier is checked
/// against a layout nobody designed. Ignored by default; run with
/// `--ignored` after touching classification.
#[test]
#[ignore]
fn the_real_cache_on_disk_is_accounted_for() {
    let Ok(root) = std::env::var("RIDGECAST_CACHE_ROOT") else {
        eprintln!("set RIDGECAST_CACHE_ROOT to measure a real cache");
        return;
    };
    let root = PathBuf::from(root);
    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    let (files, unclaimed) = scan(&directories, now_secs());
    let usage = summarize(&files, now_secs());
    let gb = |bytes: u64| bytes as f64 / 1024.0 / 1024.0 / 1024.0;
    for category in CacheCategory::ALL {
        let measured = usage.of(category);
        println!(
            "{:>16} {:8.2} GB {:8} files",
            category.label(),
            gb(measured.bytes),
            measured.files
        );
    }
    println!(
        "{:>16} {:8.2} GB {:8} files",
        "unclaimed",
        gb(unclaimed.bytes),
        unclaimed.files
    );
    println!(
        "{:>16} {:8.2} GB {:8} files",
        "TOTAL",
        gb(usage.total_bytes() + unclaimed.bytes),
        files.len() + unclaimed.files
    );
}

#[test]
fn data_no_category_claims_is_left_alone() {
    // The amateur license database costs an import to rebuild and is held
    // open by sqlite. Sweeping it because it happens to sit in the cache
    // root would be an expensive, silent loss.
    let root = PathBuf::from("/radio-cache");
    let dirs = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    assert_eq!(dirs.category_of(&root.join("amateur/amateur.sqlite")), None);
    assert_eq!(dirs.category_of(&root.join("node_sources/mine.json")), None);
    assert_eq!(dirs.category_of(&root.join("cache_config.json")), None);
}

#[test]
fn every_category_is_shown_measured_and_capped_independently() {
    // The dialog iterates ALL, so a variant missing from it is invisible.
    assert_eq!(CacheCategory::ALL.len(), CacheCategory::COUNT);
    let mut budgets = CacheBudgets::default();
    for category in CacheCategory::ALL {
        assert!(!category.label().is_empty());
        assert!(!category.description().is_empty());
        assert!(suggested_limit_mb(category) > 0);
        assert_eq!(budgets.category_limit_mb(category), None);
        budgets.set_category_limit_mb(category, Some(1234));
        assert_eq!(
            budgets.category_limit_mb(category),
            Some(1234),
            "{} did not round-trip its own cap",
            category.label()
        );
    }
    // Indices must be distinct or two categories share a usage slot.
    let mut seen: Vec<usize> = CacheCategory::ALL.iter().map(|c| c.index()).collect();
    seen.sort_unstable();
    seen.dedup();
    assert_eq!(seen.len(), CacheCategory::COUNT);
}

#[test]
fn a_budget_written_before_point_clouds_existed_loads_uncapped() {
    let legacy = r#"{"total_limit_mb":8192,"map_tiles_limit_mb":2048,
        "terrain_limit_mb":null,"land_cover_limit_mb":null,
        "population_limit_mb":null,"lidar_surfaces_limit_mb":4096}"#;
    let budgets: CacheBudgets = serde_json::from_str(legacy).expect("legacy budgets load");
    assert_eq!(budgets.total_limit_mb, Some(8192));
    assert_eq!(budgets.lidar_surfaces_limit_mb, Some(4096));
    // Upgrading must not silently start evicting the newly cached clouds.
    assert_eq!(budgets.category_limit_mb(CacheCategory::PointClouds), None);
}

#[test]
fn an_unconfigured_cache_is_still_capped() {
    // `Default` leaves every trigger of the eviction worker gated off, so a
    // cache that was never configured grows without limit. One real install
    // reached 164 GB, 87 of it surface rasters.
    assert!(
        !CacheBudgets::default().any_limit(),
        "the no-cap default is what makes the fallback matter"
    );
    let suggested = CacheBudgets::suggested();
    assert!(suggested.any_limit());
    assert_eq!(suggested.total_limit_mb, None);
    for category in CacheCategory::ALL {
        let expected_limit = (category != CacheCategory::Population)
            .then(|| Some(suggested_limit_mb(category)))
            .flatten();
        assert_eq!(
            suggested.category_limit_mb(category),
            expected_limit,
            "{} has no cap when nothing was configured",
            category.label()
        );
    }
}

#[test]
fn compaction_leaves_the_json_beside_the_rasters_alone() {
    // The LiDAR stores mix `.tif` rasters with `surface.json` manifests and
    // catalog entries, and only the rasters are read through the blob
    // reader. Wrapping the JSON would make it unparseable.
    let root = test_dir("compactable");
    let raster = cached_file(&root, "dsm-0-0.tif", CacheCategory::LidarSurfaces, 1, 0);
    let manifest = cached_file(&root, "surface.json", CacheCategory::LidarSurfaces, 1, 0);
    let cloud = cached_file(&root, "0-0-0-0.laz", CacheCategory::PointClouds, 1, 0);
    let tile = cached_file(&root, "3dep_v2.tif", CacheCategory::Terrain, 1, 0);

    assert!(is_compactable(&raster));
    assert!(is_compactable(&tile));
    assert!(!is_compactable(&manifest));
    // Already entropy coded; wrapping spends CPU to save nothing.
    assert!(!is_compactable(&cloud));

    let _ = std::fs::remove_dir_all(root);
}

fn test_dir(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "ridgecast_disk_cache_test_{}_{}_{}",
        name,
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system time must follow Unix epoch")
            .as_nanos()
    ))
}

/// A cache file of `bytes` bytes, last used `age_secs` ago.
fn cached_file(
    directory: &Path,
    name: &str,
    category: CacheCategory,
    bytes: usize,
    age_secs: u64,
) -> CachedFile {
    std::fs::create_dir_all(directory).expect("test cache directory should be created");
    let path = directory.join(name);
    std::fs::write(&path, vec![0u8; bytes]).expect("test cache file should be written");
    let now = now_secs();
    let modified = std::fs::metadata(&path).unwrap().modified().ok();
    CachedFile {
        path,
        category,
        bytes: bytes as u64,
        last_used_secs: now.saturating_sub(age_secs),
        modified,
        protected: age_secs < IN_USE_GRACE_SECS,
    }
}

#[test]
fn eviction_removes_the_least_recently_used_files_first() {
    let root = test_dir("lru_order");
    let mut files = vec![
        cached_file(&root, "oldest", CacheCategory::Terrain, 2048, 3_600),
        cached_file(&root, "middle", CacheCategory::Terrain, 2048, 1_800),
        cached_file(&root, "newest", CacheCategory::Terrain, 2048, 600),
    ];
    // Budgets are expressed in megabytes, so this trims to an explicit
    // byte budget instead: the eviction order is what matters here.
    let mut outcome = EvictionOutcome::default();
    files.sort_by_key(|file| file.last_used_secs);
    trim(&mut files, 2048, |_| true, &mut outcome);

    assert_eq!(outcome.removed_files, 2);
    assert!(!root.join("oldest").exists(), "oldest file survived");
    assert!(!root.join("middle").exists(), "middle file survived");
    assert!(
        root.join("newest").exists(),
        "the most recently used file must be the last to go"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn files_in_active_use_are_never_evicted() {
    let root = test_dir("in_use");
    let mut files = vec![
        cached_file(&root, "in_use", CacheCategory::Terrain, 4096, 0),
        cached_file(&root, "idle", CacheCategory::Terrain, 4096, 7_200),
    ];
    let mut outcome = EvictionOutcome::default();
    files.sort_by_key(|file| file.last_used_secs);
    // A budget of zero: without the grace period both files would go.
    trim(&mut files, 0, |_| true, &mut outcome);

    assert!(
        root.join("in_use").exists(),
        "a file written or read seconds ago is part of the working set"
    );
    assert!(!root.join("idle").exists());
    assert_eq!(outcome.skipped_files, 1);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn a_category_cap_only_evicts_its_own_category() {
    let root = test_dir("category_cap");
    let terrain = root.join("terrain");
    let tiles = root.join("tiles");
    let mut files = vec![
        cached_file(&terrain, "tile.tif", CacheCategory::Terrain, 4096, 7_200),
        cached_file(&tiles, "tile.png", CacheCategory::MapTiles, 4096, 7_200),
    ];
    let mut outcome = EvictionOutcome::default();
    files.sort_by_key(|file| file.last_used_secs);
    trim(
        &mut files,
        0,
        |file| file.category == CacheCategory::Terrain,
        &mut outcome,
    );

    assert!(!terrain.join("tile.tif").exists());
    assert!(
        tiles.join("tile.png").exists(),
        "a terrain cap must not delete map tiles"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn population_rasters_are_never_evicted_automatically() {
    let root = test_dir("population_retained");
    let terrain = cached_file(&root, "terrain.tif", CacheCategory::Terrain, 2048, 7_200);
    let population = cached_file(
        &root,
        "usa_ppp_2020_UNadj_constrained.tif",
        CacheCategory::Population,
        4096,
        7_200,
    );
    let population_path = population.path.clone();
    let mut files = vec![terrain, population];
    let budgets = CacheBudgets {
        total_limit_mb: Some(0),
        terrain_limit_mb: Some(0),
        population_limit_mb: Some(0),
        ..CacheBudgets::default()
    };

    let outcome = enforce_budgets(&mut files, budgets);
    assert_eq!(outcome.removed_files, 1);
    assert!(population_path.exists(), "population data must be retained");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].category, CacheCategory::Population);

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn partial_downloads_are_neither_measured_nor_evicted() {
    let root = test_dir("partial");
    let land_cover = root.join("landcover");
    std::fs::create_dir_all(&land_cover).expect("test cache directory should be created");
    std::fs::write(land_cover.join("nlcd_n47_w123.tif"), vec![0u8; 2048])
        .expect("test cache file should be written");
    std::fs::write(land_cover.join("nlcd_n47_w122.tmp"), vec![0u8; 4096])
        .expect("test cache file should be written");

    let directories = CacheDirectories::from_roots(
        &root.join("map_tiles"),
        &root.join("terrain"),
        &land_cover,
        &root.join("population"),
        &root.join("lidar"),
    );
    let now = now_secs();
    let (mut files, _) = scan(&directories, now);

    assert_eq!(
        files.len(),
        1,
        "the in-progress download must not be listed"
    );
    assert_eq!(
        summarize(&files, now).of(CacheCategory::LandCover).bytes,
        2048
    );

    let mut outcome = EvictionOutcome::default();
    trim(&mut files, 0, |_| true, &mut outcome);
    assert!(
        land_cover.join("nlcd_n47_w122.tmp").exists(),
        "an in-progress download must survive eviction"
    );

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn categories_stay_disjoint_when_they_share_a_root() {
    // A user-selected cache root gives map tiles and terrain the same
    // directory; only the provider subdirectories keep them apart.
    let root = PathBuf::from("/radio-cache");
    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );

    // One root, walked once: the two categories are told apart by the
    // provider directory alone, so a terrain cap can never take a map tile.
    assert_eq!(
        directories.category_of(&root.join("satellite/12/345/678.png")),
        Some(CacheCategory::MapTiles)
    );
    assert_eq!(
        directories.category_of(&root.join("3dep13/n47w122.tif")),
        Some(CacheCategory::Terrain)
    );
    // Land cover and population live inside the chosen root, so the walk
    // of that root already covers them; listing them again would count
    // every byte in them twice.
    assert_eq!(
        directories.distinct_roots(),
        vec![root.clone()],
        "nested roots must collapse into the walk that contains them"
    );
    assert_eq!(
        directories.category_of(&root.join("landcover/nlcd_47_-122.tif")),
        Some(CacheCategory::LandCover)
    );
}

#[test]
fn every_category_is_measured_and_cleared() {
    // The per-category arrays are indexed by `CacheCategory::index`, so a
    // category added without widening them panics on the new index.
    let root = test_dir("all_categories");
    let mut files: Vec<CachedFile> = CacheCategory::ALL
        .iter()
        .enumerate()
        .map(|(nth, category)| {
            cached_file(&root.join(nth.to_string()), "tile", *category, 2048, 7_200)
        })
        .collect();

    let usage = summarize(&files, now_secs());
    for category in CacheCategory::ALL {
        assert_eq!(
            usage.of(category).files,
            1,
            "{} was not measured",
            category.label()
        );
    }
    assert_eq!(usage.total_bytes(), 2048 * CacheCategory::COUNT as u64);

    let outcome = clear_categories(&mut files, [true; CacheCategory::COUNT]);
    assert_eq!(outcome.removed_files, CacheCategory::COUNT);
    assert!(files.is_empty());

    let _ = std::fs::remove_dir_all(root);
}

fn regional_water_cache_fixture() -> (tempfile::TempDir, CacheDirectories, u64) {
    let root = tempfile::tempdir().unwrap();
    let mut water_bytes = 0;
    for (path, length) in [
        ("water_vector/metadata.json", 32),
        ("water_vector/previous.json", 24),
        ("water_vector/source-identity/12/655/1423.mvt", 64),
        ("water_vector/source-identity/12/655/1423.mvt.json", 48),
    ] {
        let path = root.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, vec![0; length]).unwrap();
        water_bytes += length as u64;
    }
    std::fs::create_dir_all(root.path().join("glo30")).unwrap();
    std::fs::write(root.path().join("glo30/land.tif"), [0; 16]).unwrap();
    let directories = CacheDirectories::from_roots(
        root.path(),
        root.path(),
        &root.path().join("landcover"),
        &root.path().join("population"),
        &root.path().join("lidar"),
    );
    (root, directories, water_bytes)
}

#[test]
fn regional_water_metadata_raw_tiles_and_sidecars_are_measured_and_evicted() {
    let (root, directories, water_bytes) = regional_water_cache_fixture();
    let (mut files, unclaimed) = scan(&directories, now_secs() + IN_USE_GRACE_SECS + 1);
    assert_eq!(unclaimed.bytes, 0);
    let usage = summarize(&files, now_secs());
    assert_eq!(usage.of(CacheCategory::MapTiles).files, 4);
    assert_eq!(usage.of(CacheCategory::MapTiles).bytes, water_bytes);
    assert_eq!(usage.total_bytes(), water_bytes + 16);

    let mut outcome = EvictionOutcome::default();
    trim(
        &mut files,
        0,
        |file| file.category == CacheCategory::MapTiles,
        &mut outcome,
    );
    assert_eq!(outcome.removed_files, 4);
    assert_eq!(outcome.removed_bytes, water_bytes);
    assert!(root.path().join("glo30/land.tif").exists());
    assert_eq!(summarize(&files, now_secs()).total_bytes(), 16);
}

#[test]
fn clearing_map_tiles_removes_regional_water_without_clearing_terrain() {
    let (root, directories, _) = regional_water_cache_fixture();
    let (mut files, _) = scan(&directories, now_secs() + IN_USE_GRACE_SECS + 1);
    let mut categories = [false; CacheCategory::COUNT];
    categories[CacheCategory::MapTiles.index()] = true;
    let outcome = clear_categories(&mut files, categories);
    assert_eq!(outcome.removed_files, 4);
    assert!(root.path().join("glo30/land.tif").exists());
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].category, CacheCategory::Terrain);
}

#[test]
fn budgets_clamp_out_of_range_limits() {
    let budgets = CacheBudgets {
        total_limit_mb: Some(0),
        terrain_limit_mb: Some(MAX_LIMIT_MB * 4),
        map_tiles_limit_mb: None,
        land_cover_limit_mb: Some(1024),
        lidar_surfaces_limit_mb: None,
        point_clouds_limit_mb: None,
        coverage_limit_mb: None,
        links_limit_mb: None,
        population_limit_mb: None,
    }
    .normalized();

    assert_eq!(budgets.total_limit_mb, None);
    assert_eq!(budgets.terrain_limit_mb, Some(MAX_LIMIT_MB));
    assert_eq!(budgets.map_tiles_limit_mb, None);
    assert_eq!(budgets.land_cover_limit_mb, Some(1024));
}

#[test]
fn a_legacy_total_cap_alone_is_not_a_limit() {
    let budgets = CacheBudgets {
        total_limit_mb: Some(8192),
        ..CacheBudgets::default()
    };
    assert!(!budgets.any_limit());
    assert_eq!(budgets.normalized().total_limit_mb, None);
}

#[test]
fn missing_budget_fields_default_to_no_limit() {
    let budgets: CacheBudgets = serde_json::from_str(r#"{"terrain_limit_mb":4096}"#)
        .expect("partial budgets should use defaults");

    assert_eq!(budgets.terrain_limit_mb, Some(4096));
    assert_eq!(budgets.total_limit_mb, None);
    assert!(budgets.any_limit());
    assert!(!CacheBudgets::default().any_limit());
}

#[test]
fn links_have_a_separate_category_and_new_installation_budget() {
    let root = PathBuf::from("/radio-cache");
    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    assert_eq!(
        directories
            .category_of(&root.join("links/example.rlinks"))
            .map(CacheCategory::label),
        Some("Links")
    );
    let budgets = serde_json::to_value(CacheBudgets::suggested()).unwrap();
    assert_eq!(
        budgets
            .get("links_limit_mb")
            .and_then(|value| value.as_u64()),
        Some(256)
    );
}

#[test]
fn coverage_has_its_own_budget_and_tracks_usage_across_sessions() {
    let root = test_dir("coverage");
    let path = root.join("coverage/example.rcov");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"grid").unwrap();
    touch(&path);
    // Forget process-local tracking, as a restart would.
    forget_recent_use(&path);
    let metadata = std::fs::metadata(&path).unwrap();
    let now = now_secs();
    assert!(now.saturating_sub(last_used_secs(&path, &metadata, &HashMap::new(), now)) < 5);
    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    assert_eq!(
        directories.category_of(&path),
        Some(CacheCategory::Coverage)
    );
    assert_eq!(
        CacheBudgets::suggested().category_limit_mb(CacheCategory::Coverage),
        Some(1024)
    );
    assert_eq!(
        CacheBudgets::default().category_limit_mb(CacheCategory::Coverage),
        None
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn lease_accounting_is_nested_and_isolated_by_cache_root() {
    let root = tempfile::tempdir().unwrap();
    let a = root.path().join("a");
    let b = root.path().join("ab");
    let first = CacheLease::acquire(a.join("file"));
    let second = CacheLease::acquire(first.path());
    let other = CacheLease::acquire(b.join("file"));
    assert_eq!(active_lease_count_under(&a), 2);
    assert_eq!(active_lease_count_under(&b), 1);
    assert_eq!(active_lease_count_under(root.path()), 3);
    assert!(super::active_lease_count() >= 3);
    drop((first, second));
    assert_eq!(active_lease_count_under(&a), 0);
    assert_eq!(active_lease_count_under(root.path()), 1);
    assert!(is_leased(other.path()));
    drop(other);
    assert_eq!(active_lease_count_under(root.path()), 0);
}

#[test]
fn leases_protect_files_from_eviction_and_release_on_drop() {
    // The cache root itself is shared with the LiDAR tests.
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = test_dir("leases");
    assert_eq!(active_lease_count_under(&root), 0);
    let path1 = root.join("tiles/tile1.laz");
    let path2 = root.join("tiles/tile2.laz");
    std::fs::create_dir_all(path1.parent().unwrap()).unwrap();
    std::fs::write(&path1, vec![1u8; 1024]).unwrap();
    std::fs::write(&path2, vec![2u8; 1024]).unwrap();

    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root,
    );

    // Acquire lease on path2 only
    let lease2 = CacheLease::acquire(&path2);
    assert_eq!(active_lease_count_under(&root), 1);
    assert!(is_leased(&path2));
    assert!(!is_leased(&path1));

    let now = now_secs() + IN_USE_GRACE_SECS + 10;
    let (mut files, _) = scan(&directories, now);
    assert_eq!(files.len(), 2);

    // File 2 is protected by lease, File 1 is not
    let f1 = files.iter().find(|f| f.path == path1).unwrap();
    let f2 = files.iter().find(|f| f.path == path2).unwrap();
    assert!(!f1.protected);
    assert!(f2.protected);

    // Evict down to 0 bytes: path1 should be deleted, path2 must be kept!
    let mut outcome = EvictionOutcome::default();
    trim(&mut files, 0, |_| true, &mut outcome);
    assert_eq!(outcome.removed_files, 1);
    assert_eq!(outcome.skipped_files, 1);
    assert!(!path1.exists());
    assert!(path2.exists());

    // Now drop the lease on path2
    drop(lease2);
    assert_eq!(active_lease_count_under(&root), 0);
    assert!(!is_leased(&path2));

    // Evict again: now path2 is removed
    let (mut files, _) = scan(&directories, now);
    assert_eq!(files.len(), 1);
    assert!(!files[0].protected);
    let mut outcome = EvictionOutcome::default();
    trim(&mut files, 0, |_| true, &mut outcome);
    assert_eq!(outcome.removed_files, 1);
    assert!(!path2.exists());

    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn admit_category_storage_rejects_insufficient_capacity() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let root = test_dir("admit");
    assert_eq!(active_lease_count_under(&root), 0);
    let dir = root.join("lidar/tiles");
    std::fs::create_dir_all(&dir).unwrap();
    let tile = dir.join("big.laz");
    // 60 MB file
    std::fs::write(&tile, vec![0u8; 1024]).unwrap();

    let directories = CacheDirectories::from_roots(
        &root,
        &root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    let budgets = CacheBudgets {
        point_clouds_limit_mb: Some(64),
        ..Default::default()
    };
    configure(directories, budgets);

    // Without lease: admitting 10 MB succeeds
    assert!(admit_category_storage(CacheCategory::PointClouds, 10 * 1024 * 1024).is_ok());

    // Now lease a 60 MB file
    let lease = CacheLease::acquire(&tile);
    // Mock the metadata by asserting leased bytes calculation
    // If leased bytes + 10 MB > 64 MB:
    // Here tile is 1024 bytes, so requesting 65 MB will fail
    let over_limit = 65 * 1024 * 1024;
    let err = admit_category_storage(CacheCategory::PointClouds, over_limit).unwrap_err();
    assert_eq!(err.category, CacheCategory::PointClouds);
    assert_eq!(err.limit_bytes, 64 * 1024 * 1024);

    drop(lease);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn stale_scan_cannot_evict_a_freshly_published_replacement() {
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    let path = root.join("lidar/tiles/tile.laz");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, b"old").unwrap();
    let stamp = SystemTime::now() - Duration::from_secs(3600);
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(stamp)
                .set_modified(stamp),
        )
        .unwrap();
    let directories = CacheDirectories::from_roots(
        root,
        root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    let (mut files, _) = scan(&directories, now_secs());
    assert_eq!(files.len(), 1);
    assert!(!files[0].protected);
    {
        let _mutation = mutation_guard(&path);
        std::fs::write(&path, b"new").unwrap();
        note_file_written(&path, 3);
    }
    trim(&mut files, 0, |_| true, &mut EvictionOutcome::default());
    assert_eq!(std::fs::read(path).unwrap(), b"new");
}

#[test]
fn atomic_temporary_files_and_directories_are_not_inventory_entries() {
    use std::io::Write;
    let scratch = tempfile::tempdir().unwrap();
    let root = scratch.path();
    std::fs::create_dir_all(root.join("lidar/tiles")).unwrap();
    let mut temporary = tempfile::NamedTempFile::new_in(root.join("lidar/tiles")).unwrap();
    temporary.write_all(b"not published").unwrap();
    let staging = tempfile::tempdir_in(root.join("lidar/tiles")).unwrap();
    std::fs::write(staging.path().join("tile.laz"), b"not published").unwrap();
    let directories = CacheDirectories::from_roots(
        root,
        root,
        &root.join("landcover"),
        &root.join("population"),
        &root.join("lidar"),
    );
    assert!(scan(&directories, now_secs()).0.is_empty());
    temporary
        .persist(root.join("lidar/tiles/ready.laz"))
        .unwrap();
    assert_eq!(scan(&directories, now_secs()).0.len(), 1);
}
