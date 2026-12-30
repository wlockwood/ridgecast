use super::*;

/// A square source tile of `side` pixels per degree with `border` extra pixels on every side,
/// like the staged USGS tiles.
fn dense(
    key: (i32, i32),
    side: usize,
    border: usize,
    at: impl Fn(usize, usize) -> f32,
) -> TerrainTile {
    let total = side + 2 * border;
    let step = 1.0 / side as f64;
    let data = (0..total * total)
        .map(|i| at(i % total, i / total))
        .collect();
    TerrainTile::from_dense(
        RasterBounds {
            west: key.0 as f64 - border as f64 * step,
            east: key.0 as f64 + 1.0 + border as f64 * step,
            south: key.1 as f64 - border as f64 * step,
            north: key.1 as f64 + 1.0 + border as f64 * step,
        },
        total,
        total,
        data,
    )
}

#[test]
fn cells_average_the_source_pixels_they_cover_and_ignore_the_border() {
    // 40x40 source pixels reduced to 4x4 cells of 10x10, with a 3 pixel border of garbage.
    let source = dense((-123, 47), 40, 3, |x, y| {
        if (3..43).contains(&x) && (3..43).contains(&y) {
            (((x - 3) / 10) * 100) as f32
        } else {
            9999.0
        }
    });
    let data = build_cells(&source, (-123, 47), 4).unwrap().unwrap();
    let cells = data.cells;
    for row in 1..3 {
        for col in 1..3 {
            let value = cells[row * 4 + col];
            assert!(
                (value - col as f32 * 100.0).abs() < 60.0,
                "cell ({row},{col}) = {value}"
            );
        }
    }
    assert!(
        cells.iter().all(|v| *v < 1000.0),
        "border pixels leaked into the overview"
    );
}

#[test]
fn a_linear_slope_is_reproduced_exactly_in_the_interior() {
    // Sharpening is an unsharp mask; a plane has no curvature to exaggerate.
    let source = dense((10, 20), 120, 0, |x, y| 5.0 * x as f32 + 2.0 * y as f32);
    let cells = build_cells(&source, (10, 20), 12).unwrap().unwrap().cells;
    for row in 4..8 {
        for col in 4..8 {
            let centre_x = col as f32 * 10.0 + 4.5;
            let centre_y = row as f32 * 10.0 + 4.5;
            let expected = 5.0 * centre_x + 2.0 * centre_y;
            let value = cells[row * 12 + col];
            assert!(
                (value - expected).abs() < 0.01,
                "({row},{col}) {value} vs {expected}"
            );
        }
    }
}

#[test]
fn sharpening_raises_local_contrast_across_a_ridge() {
    let source = dense((0, 0), 120, 0, |x, _| {
        if (55..65).contains(&x) { 100.0 } else { 0.0 }
    });
    let cells = build_cells(&source, (0, 0), 12).unwrap().unwrap().cells;
    let crest = cells[6 * 12 + 5].max(cells[6 * 12 + 6]);
    assert!(crest > 50.0, "crest {crest}");
    let plain_mean = 50.0;
    assert!(
        crest > plain_mean,
        "the crest should overshoot the plain mean"
    );
    assert!(
        cells[6 * 12 + 1].abs() < 1e-3,
        "flat ground far from the ridge is untouched"
    );
}

#[test]
fn no_data_pixels_are_skipped_and_an_empty_tile_has_no_overview() {
    let partial = dense((0, 0), 20, 0, |x, _| if x < 10 { f32::NAN } else { 50.0 });
    let partial_data = build_cells(&partial, (0, 0), 2).unwrap().unwrap();
    let cells = partial_data.cells;
    assert!(
        !partial_data.complete,
        "NaN holes must mark tile incomplete"
    );
    assert!(cells[0].is_nan() && cells[2].is_nan());
    assert!((cells[1] - 50.0).abs() < 1e-3 && (cells[3] - 50.0).abs() < 1e-3);
    let empty = dense((0, 0), 20, 0, |_, _| f32::NAN);
    assert!(build_cells(&empty, (0, 0), 2).unwrap().is_none());
}

#[test]
fn malformed_sources_are_errors_not_panics() {
    let mut source = dense((0, 0), 20, 0, |_, _| 1.0);
    source.storage = TerrainStorage::Dense(vec![0.0; 3]);
    assert!(build_cells(&source, (0, 0), 2).is_err());
    let unit = |west, east| RasterBounds {
        west,
        east,
        south: 0.0,
        north: 1.0,
    };
    let empty = TerrainTile::from_dense(unit(0.0, 1.0), 0, 0, Vec::new());
    assert!(build_cells(&empty, (0, 0), 2).is_err());
    let inverted = TerrainTile::from_dense(unit(1.0, 0.0), 2, 2, vec![1.0; 4]);
    assert!(build_cells(&inverted, (0, 0), 2).is_err());
}

#[test]
fn stored_overviews_round_trip_and_reject_a_changed_source() {
    let directory = tempfile::tempdir().unwrap();
    let source = directory.path().join("USGS_13_n48w123.tif");
    std::fs::write(&source, b"first").unwrap();
    let stamp = SourceStamp::of(&source).unwrap();
    let path = directory.path().join("ovr").join("USGS_13_n48w123.ovr");
    let cells: Vec<f32> = (0..16).map(|i| i as f32 * 1.5 - 4.0).collect();
    let data = OverviewData {
        cells: cells.clone(),
        exact_min: Some(-4.0),
        complete: true,
        min_grid: Some(MinElevationGrid {
            bounds: RasterBounds {
                west: -123.0,
                south: 47.0,
                east: -122.0,
                north: 48.0,
            },
            cols: 2,
            rows: 2,
            mins: vec![-4.0, -1.0, 2.0, 5.0],
        }),
    };
    write_file(&path, stamp, &data);
    let stored = read_file(&path, (-123, 47), stamp).unwrap();
    assert_eq!(stored.cells, cells);
    assert_eq!(stored.exact_min, Some(-4.0));
    assert!(stored.complete);
    assert_eq!(
        stored.min_grid.as_ref().unwrap().mins,
        vec![-4.0, -1.0, 2.0, 5.0]
    );

    std::fs::write(&source, b"second, longer").unwrap();
    let changed = SourceStamp::of(&source).unwrap();
    assert!(read_file(&path, (-123, 47), changed).is_none());

    // Truncation and garbage are rejected instead of panicking.
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    assert!(read_file(&path, (-123, 47), stamp).is_none());
    std::fs::write(&path, b"RCOV").unwrap();
    assert!(read_file(&path, (-123, 47), stamp).is_none());
    assert!(read_file(&directory.path().join("missing.ovr"), (-123, 47), stamp).is_none());
}

#[test]
fn lookup_without_a_source_tile_is_unavailable_and_starts_no_work() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(OverviewStore::new(directory.path().join("ovr")));
    let missing = directory.path().join("USGS_13_n48w123.tif");
    assert!(matches!(
        store.lookup((-123, 47), &missing),
        OverviewLookup::Unavailable
    ));
    assert_eq!(store.generation(), 0);
}

#[test]
fn an_unreadable_source_fails_once_and_is_remembered_until_it_changes() {
    let directory = tempfile::tempdir().unwrap();
    let store = Arc::new(OverviewStore::new(directory.path().join("ovr")));
    let source = directory.path().join("USGS_13_n48w123.tif");
    std::fs::write(&source, b"not a tiff").unwrap();
    assert!(matches!(
        store.lookup((-123, 47), &source),
        OverviewLookup::Pending
    ));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while store.generation() == 0 {
        assert!(std::time::Instant::now() < deadline, "build never finished");
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    assert!(matches!(
        store.lookup((-123, 47), &source),
        OverviewLookup::Unavailable
    ));
    assert_eq!(store.generation(), 1, "a remembered failure must not retry");
}

#[test]
fn v3_min_grid_and_v1_v2_compatibility() {
    let directory = tempfile::tempdir().unwrap();
    let store = OverviewStore::new(directory.path().join("ovr"));
    let source = directory.path().join("USGS_13_n48w123.tif");
    std::fs::write(&source, b"tile-payload").unwrap();
    let stamp = SourceStamp::of(&source).unwrap();
    let path = directory.path().join("ovr").join("USGS_13_n48w123.ovr");
    let cells: Vec<f32> = (0..16).map(|i| i as f32 + 123.5).collect();
    let grid = MinElevationGrid {
        bounds: RasterBounds {
            west: -123.0,
            south: 47.0,
            east: -122.0,
            north: 48.0,
        },
        cols: 2,
        rows: 2,
        mins: vec![123.5, 200.0, 300.0, 400.0],
    };
    write_file(
        &path,
        stamp,
        &OverviewData {
            cells: cells.clone(),
            exact_min: Some(123.5),
            complete: true,
            min_grid: Some(grid.clone()),
        },
    );
    assert_eq!(store.exact_min_cached((-123, 47), &source), Some(123.5));
    let loaded_grid = store.min_grid_cached((-123, 47), &source).unwrap();
    assert_eq!(loaded_grid.mins, grid.mins);
    assert_eq!(loaded_grid.min_at(47.75, -122.75), Some(123.5));
    assert_eq!(loaded_grid.min_at(47.25, -122.25), Some(400.0));

    // Incomplete tile (has NaN hole) must return None for exact_min_cached, while valid
    // cells in its min_grid remain usable and NaN cells return None.
    let mut partial_grid = grid.clone();
    partial_grid.mins[0] = f32::NAN;
    write_file(
        &path,
        stamp,
        &OverviewData {
            cells: cells.clone(),
            exact_min: Some(200.0),
            complete: false,
            min_grid: Some(partial_grid),
        },
    );
    assert_eq!(store.exact_min_cached((-123, 47), &source), None);
    let partial_loaded = store.min_grid_cached((-123, 47), &source).unwrap();
    assert_eq!(partial_loaded.min_at(47.75, -122.75), None);
    assert_eq!(partial_loaded.min_at(47.25, -122.25), Some(400.0));

    // Legacy v2 files remain readable by read_file and exact_min_cached, and return None for min_grid.
    let mut v2 = Vec::new();
    v2.extend_from_slice(&MAGIC);
    v2.extend_from_slice(&FORMAT_VERSION_V2.to_le_bytes());
    v2.extend_from_slice(&4u32.to_le_bytes());
    v2.extend_from_slice(&stamp.len.to_le_bytes());
    v2.extend_from_slice(&stamp.secs.to_le_bytes());
    v2.extend_from_slice(&stamp.nanos.to_le_bytes());
    v2.extend_from_slice(&123.5f32.to_le_bytes());
    v2.extend_from_slice(&FLAG_COMPLETE_NO_NODATA.to_le_bytes());
    for value in &cells {
        v2.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&path, &v2).unwrap();
    let loaded_v2 = read_file(&path, (-123, 47), stamp).unwrap();
    assert_eq!(loaded_v2.cells, cells);
    assert!(loaded_v2.complete);
    assert!(loaded_v2.min_grid.is_none());
    assert_eq!(store.exact_min_cached((-123, 47), &source), Some(123.5));
    assert!(store.min_grid_cached((-123, 47), &source).is_none());

    // Legacy v1 files remain readable by read_file and return None for exact_min_cached.
    let mut v1 = Vec::new();
    v1.extend_from_slice(&MAGIC);
    v1.extend_from_slice(&FORMAT_VERSION_V1.to_le_bytes());
    v1.extend_from_slice(&4u32.to_le_bytes());
    v1.extend_from_slice(&stamp.len.to_le_bytes());
    v1.extend_from_slice(&stamp.secs.to_le_bytes());
    v1.extend_from_slice(&stamp.nanos.to_le_bytes());
    for value in &cells {
        v1.extend_from_slice(&value.to_le_bytes());
    }
    std::fs::write(&path, &v1).unwrap();
    let loaded_v1 = read_file(&path, (-123, 47), stamp).unwrap();
    assert_eq!(loaded_v1.cells, cells);
    assert!(!loaded_v1.complete);
    assert_eq!(store.exact_min_cached((-123, 47), &source), None);

    // `build_cells` populates a halo-safe `min_grid` on full-coverage tiles.
    let mut src_tile = dense((-123, 47), 20, 0, |x, _| if x == 10 { 5.0 } else { 500.0 });
    let built = build_cells(&src_tile, (-123, 47), 4).unwrap().unwrap();
    let mg = built.min_grid.unwrap();
    // Pixel x=10 sits right at the boundary between cell col 1 and col 2, so its bilinear
    // halo reaches both cols 1 and 2, leaving col 0 and col 3 at 500 m.
    assert_eq!(mg.min_at(47.5, -122.9), Some(500.0));
    assert_eq!(mg.min_at(47.5, -122.52), Some(5.0));
    assert_eq!(mg.min_at(47.5, -122.48), Some(5.0));
    assert_eq!(mg.min_at(47.5, -122.1), Some(500.0));
    src_tile.bounds.east = -122.5;
    assert!(
        build_cells(&src_tile, (-123, 47), 4)
            .unwrap()
            .unwrap()
            .min_grid
            .is_none()
    );
}
