use super::requests::unlabeled_request as request;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// End-to-end against the real USGS catalog and octree index. Ignored by
/// default; run with `--ignored` after touching planning.
/// Proves the fetch half actually reaches the network and lands on disk.
///
/// Runs entirely in a scratch cache so the real store is neither read nor
/// written, which also means every tile the plan names is genuinely
/// missing and the download path is exercised rather than short-circuited.
#[test]
#[ignore = "downloads a few real point-cloud tiles"]
fn prefetch_downloads_missing_tiles_into_the_store() {
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let scratch = std::env::temp_dir().join(format!(
        "ridgecast-prefetch-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    crate::engine::lidar::cache::configure(&scratch);

    let settings = crate::engine::propagation::ItmDsmSettings {
        catalog_source_id: None,
        link_corridors: true,
        ..Default::default()
    };
    let requests = vec![request(
        ("a".to_string(), 47.362_215_8, -122.016_665_9),
        ("b".to_string(), 47.362_773_6, -122.050_693_4),
        settings.link_half_width_m,
        Vec::new(),
        &settings,
    )];
    let cancel = Arc::new(AtomicBool::new(false));
    let survey = crate::engine::lidar::plan::plan(&requests, &cancel).expect("plan");
    let dataset = survey.datasets.first().expect("a dataset").clone();
    assert!(
        dataset.cached == 0 && !dataset.missing.is_empty(),
        "a scratch store should hold nothing yet"
    );

    // A handful is enough; these are live downloads.
    let keys: Vec<String> = dataset.missing.iter().take(3).cloned().collect();
    let plan = crate::engine::lidar::plan::TilePlan {
        datasets: vec![crate::engine::lidar::plan::DatasetPlan {
            id: dataset.id.clone(),
            base_url: dataset.base_url.clone(),
            cached: 0,
            missing: keys.clone(),
        }],
        ..survey.clone()
    };
    let mut last = (0, 0);
    let fetched = crate::engine::lidar::plan::prefetch(&plan, &cancel, |progress| {
        last = (progress.done, progress.total)
    })
    .expect("prefetch resolves");

    println!("fetched {fetched} of {} into a scratch store", keys.len());
    assert_eq!(fetched, keys.len(), "every named tile should arrive");
    assert_eq!(
        last,
        (keys.len(), keys.len()),
        "progress must reach its total"
    );
    for key in &keys {
        let path =
            crate::engine::lidar::cache::tile_path(&dataset.base_url, key).expect("valid key");
        assert!(path.is_file(), "{key} was fetched but not stored");
    }

    // Re-planning now sees them, which is the loop the whole design rests
    // on: fetched once, then free.
    let again = crate::engine::lidar::plan::plan(&requests, &cancel).expect("re-plan");
    assert_eq!(
        again.datasets.first().expect("a dataset").cached,
        keys.len(),
        "tiles just fetched should plan as cached"
    );

    let _ = std::fs::remove_dir_all(&scratch);
}

#[test]
#[ignore = "needs network access and RIDGECAST_CACHE_ROOT set to a cache directory"]
fn plans_a_real_network_without_downloading_point_clouds() {
    // Pointed at a real store through the environment rather than a path
    // baked into the source, so this measures whatever machine runs it.
    let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let Ok(root) = std::env::var("RIDGECAST_CACHE_ROOT") else {
        eprintln!("set RIDGECAST_CACHE_ROOT to a cache directory to run this");
        return;
    };
    crate::engine::lidar::cache::configure(std::path::Path::new(&root));
    let settings = crate::engine::propagation::ItmDsmSettings {
        catalog_source_id: None,
        land_cover_blobs: true,
        link_corridors: true,
        ..Default::default()
    };
    let n1 = ("node_1".to_string(), 47.362_215_8, -122.016_665_9);
    let n2 = ("node_2".to_string(), 47.362_773_6, -122.050_693_4);
    let n3 = ("node_3".to_string(), 47.376_053_2, -122.054_041_9);

    let requests = vec![
        request(
            (n1.0.clone(), n1.1, n1.2),
            (n2.0.clone(), n2.1, n2.2),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        ),
        request(
            (n2.0.clone(), n2.1, n2.2),
            (n3.0.clone(), n3.1, n3.2),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        ),
        request(
            (n1.0.clone(), n1.1, n1.2),
            (n3.0.clone(), n3.1, n3.2),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        ),
    ];

    let cancel = Arc::new(AtomicBool::new(false));
    let plan = crate::engine::lidar::plan::plan(&requests, &cancel).expect("plan resolves");
    let mean = crate::engine::lidar::plan::mean_cached_tile_bytes(&plan);
    println!(
        "3 corridors -> {} tiles total, {} cached, {} to download, mean tile {:?} bytes",
        plan.total_tiles(),
        plan.cached_tiles(),
        plan.missing_tiles(),
        mean
    );
    for dataset in &plan.datasets {
        println!(
            "   {}: {} cached, {} missing",
            dataset.id,
            dataset.cached,
            dataset.missing.len()
        );
    }
    assert!(plan.total_tiles() > 0, "three real corridors need tiles");
    assert!(
        plan.bounds.east > plan.bounds.west,
        "the plan must know the ground it covers"
    );

    // Deliberately does not prefetch: this test reads a plan, and
    // fetching "whatever is missing" would make an unbounded download out
    // of a read-only check. The scratch test below covers the fetch, three
    // tiles at a time.
    let mut reports = Vec::new();
    if plan.missing_tiles() == 0 {
        let fetched = crate::engine::lidar::plan::prefetch(&plan, &cancel, |progress| {
            reports.push((progress.done, progress.total))
        })
        .expect("prefetch resolves");
        assert_eq!(fetched, 0, "a fully cached plan must not reach the network");
        assert!(reports.is_empty());
    }

    assert_eq!(
        plan.cached_tiles() + plan.missing_tiles(),
        plan.total_tiles()
    );
}
