use super::*;

#[test]
fn cpu_finish_honors_native_cancel_flag() {
    let pair = surface_pairs_for_crops(&[(0.0, 8.0, 0.0, 8.0)], 1.0)
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(
        pair.finish_cpu_cancellable(&AtomicBool::new(true))
            .err()
            .unwrap()
            .code,
        SurfaceErrorCode::Canceled
    );
}

#[test]
fn raster_memory_ground_block_uses_the_crop_corner_tiepoint() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("ground.tif");
    let mut source = SurfaceRaster::new(0.0, 8.0, 0.0, 8.0, 1.0);
    source.data.fill(100.0);
    write_geotiff(&path, &source.decimated()).unwrap();
    let bytes = crate::engine::terrain::blob::read(&path).unwrap();
    let mut decoder = tiff::decoder::Decoder::new(std::io::Cursor::new(bytes)).unwrap();
    assert_eq!(
        decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelTiepointTag)
            .unwrap(),
        [0.0, 0.0, 0.0, 0.0, 8.0, 0.0]
    );
    assert_eq!(
        decoder
            .get_tag_f64_vec(tiff::tags::Tag::ModelPixelScaleTag)
            .unwrap(),
        [8.0, 8.0, 0.0]
    );
    let ground = geometry::read_raster(&path, 8.0).unwrap();
    assert_eq!((ground.origin_x, ground.origin_y), (4.0, 4.0));
    let (column, row) = ground.cell_at(6.0, 2.0).expect("inside the crop");
    assert_eq!(ground.get(column, row), Some(100.0));
}

#[test]
fn raster_memory_partial_ground_blocks_preserve_rf_registration() {
    let directory = tempfile::tempdir().unwrap();
    let mut pair = SurfacePair::new((0.0, 10.0, 0.0, 9.0), 1.0);
    for row in 0..9 {
        for col in 0..10 {
            let height = 100.0 + (col / 8 + 2 * (row / 8)) as f32 * 10.0;
            pair.dtm.set(col, row, height);
            pair.dsm.set(col, row, height + 12.0);
        }
    }
    pair.dtm.set(8, 8, NODATA);
    pair.dsm.set(8, 8, NODATA);
    let gnd_path = directory.path().join("ground.tif");
    let obs_path = directory.path().join("height.tif");
    let obstruction = pair.obstruction();
    write_geotiff(&gnd_path, &pair.dtm.decimated()).unwrap();
    write_obstruction_geotiff(&obs_path, &obstruction).unwrap();
    let ground = geometry::read_raster(&gnd_path, 8.0).unwrap();
    let reloaded = geometry::read_obstruction_raster(&obs_path, 1.0).unwrap();
    assert_eq!((ground.origin_x, ground.origin_y), (4.0, 5.0));
    assert_eq!(ground.values, [100.0, 110.0, 120.0, 130.0]);
    assert_eq!(reloaded.levels, obstruction.levels);
    for (x, y, expected) in [
        (6.0, 3.0, 100.0),
        (9.5, 3.0, 110.0),
        (6.0, 0.5, 120.0),
        (9.5, 0.5, 130.0),
    ] {
        let (col, row) = ground.cell_at(x, y).expect("partial edge block");
        assert_eq!(ground.get(col, row), Some(expected));
        let (col, row) = reloaded.cell_at(x, y).unwrap();
        assert_eq!(reloaded.get(col, row), Some(12.0));
    }
}

#[test]
fn invalid_and_oversized_crops_fail_before_allocation() {
    let Err(invalid) = surface_pairs_for_crops(&[(0.0, f64::INFINITY, 0.0, 1.0)], 1.0) else {
        panic!("non-finite bounds must be rejected");
    };
    assert_eq!(invalid.code, SurfaceErrorCode::SurfaceIncomplete);

    let Err(oversized) = surface_pairs_for_crops(&[(0.0, 100_000.0, 0.0, 100_000.0)], 1.0) else {
        panic!("an unbounded raster must be refused, not allocated");
    };
    assert_eq!(oversized.code, SurfaceErrorCode::SurfaceTooLarge);
}

#[test]
fn a_pair_is_stored_as_the_height_between_its_two_surfaces() {
    // The subtraction the read path used to do on every sample now happens
    // once, here, and only the difference is kept.
    let mut pair = SurfacePair::new((0.0, 4.0, 0.0, 4.0), 1.0);
    for col in 0..pair.dsm.width {
        for row in 0..pair.dsm.height {
            pair.dsm.set(col, row, 112.0);
            pair.dtm.set(col, row, 100.0);
        }
    }
    // One cell where the ground is known but nothing stands on it, and one
    // where the surface returned nothing at all.
    pair.dsm.set(0, 0, 100.0);
    pair.dsm.set(1, 0, NODATA);

    let obstruction = pair.obstruction();
    assert_eq!(obstruction.get(2, 2), Some(12.0));
    assert_eq!(obstruction.get(0, 0), Some(0.0), "measured open ground");
    assert_eq!(obstruction.get(1, 0), None, "no surface return");

    // A DSM return below the ground beneath it is an artefact, not a pit.
    let mut sunken = SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0);
    sunken.dsm.set(0, 0, 99.5);
    sunken.dtm.set(0, 0, 100.0);
    assert_eq!(sunken.obstruction().get(0, 0), Some(0.0));
}

#[test]
fn a_density_raster_survives_the_geotiff_round_trip() {
    let directory = std::env::temp_dir().join(format!(
        "ridgecast-density-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("test directory");
    let path = directory.join("den-0-0.tif");

    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    let mut points = returns(3, 0.5, 1.5, 20.0, 5);
    points.extend(returns(1, 0.5, 1.5, 0.0, GROUND_CLASS));
    ingest_into_tiles(&mut pairs, &points);
    let written = pairs[0].density();

    write_density_geotiff(&path, &written).expect("write");
    let read = geometry::read_density_raster(&path, 1.0).expect("read");

    assert_eq!(read.width, written.width);
    assert_eq!(read.height, written.height);
    assert_eq!(read.percent, written.percent);
    assert!((read.origin_x - written.origin_x).abs() < 1e-6);
    assert!((read.origin_y - written.origin_y).abs() < 1e-6);
    assert_eq!(read.get(0, 0), Some(75));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn the_stored_height_keeps_everything_the_clamp_would_have_kept() {
    use super::super::super::geometry::{
        OBSTRUCTION_CEILING_M, OBSTRUCTION_STEP_M, dequantize_obstruction, quantize_obstruction,
    };
    // `class_aware_surface_height` clamps at 150 m to keep tall trees and
    // high-rise structures while rejecting impossible spikes. The byte has
    // to reach at least that far or the quantisation, not the clamp, would
    // be deciding what counts as a building.
    const { assert!(OBSTRUCTION_CEILING_M >= 150.0) };
    for height in [0.0, 0.6, 3.0, 12.0, 30.0, 149.4] {
        let round_tripped =
            dequantize_obstruction(quantize_obstruction(height)).expect("a measured height");
        assert!(
            (round_tripped - height).abs() <= OBSTRUCTION_STEP_M / 2.0,
            "{height} m came back as {round_tripped} m"
        );
    }
    // Above the ceiling it saturates rather than wrapping into the sentinel.
    let saturated =
        dequantize_obstruction(quantize_obstruction(400.0)).expect("saturation is a height");
    assert_eq!(saturated, OBSTRUCTION_CEILING_M);
    // Open ground and "nothing measured" must stay distinguishable.
    assert_eq!(dequantize_obstruction(quantize_obstruction(0.0)), Some(0.0));
    assert_eq!(
        dequantize_obstruction(super::super::super::geometry::OBSTRUCTION_NODATA),
        None
    );
}

#[test]
fn decimating_the_ground_averages_the_block_it_stands_for() {
    use super::super::super::geometry::GROUND_DECIMATION as STEP;
    let mut ground = SurfaceRaster::new(0.0, STEP as f64 * 2.0, 0.0, STEP as f64 * 2.0, 1.0);
    // One block of a constant slope, one block with a single ditch in it,
    // and one block with nothing measured at all.
    for col in 0..ground.width {
        for row in 0..ground.height {
            ground.set(col, row, 100.0);
        }
    }
    ground.set(0, 0, 100.0 - (STEP * STEP) as f32);
    for col in STEP..ground.width {
        for row in 0..STEP {
            ground.set(col, row, NODATA);
        }
    }

    let decimated = ground.decimated();
    assert_eq!(decimated.width, 2);
    assert_eq!(decimated.height, 2);
    assert_eq!(decimated.resolution_m, STEP as f64);
    // The ditch is averaged across its block rather than becoming its value.
    assert!(
        (decimated.get(0, 0) - 99.0).abs() < 1e-3,
        "{}",
        decimated.get(0, 0)
    );
    // A block with no measured cell stays unmeasured.
    assert_eq!(decimated.get(1, 0), NODATA);
    // The corner is unchanged, so the decimated grid still starts where the
    // crop does.
    assert_eq!(decimated.min_x, ground.min_x);
    assert_eq!(decimated.max_y, ground.max_y);
}

#[test]
fn an_obstruction_raster_survives_the_geotiff_round_trip() {
    let directory = std::env::temp_dir().join(format!(
        "ridgecast-obstruction-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("test directory should be created");
    let path = directory.join("obs-0-0.tif");

    let mut pair = SurfacePair::new((-16.0, 16.0, -16.0, 16.0), 1.0);
    for col in 0..pair.dsm.width {
        for row in 0..pair.dsm.height {
            pair.dtm.set(col, row, 50.0);
            pair.dsm.set(col, row, 50.0 + (col % 13) as f32 * 0.6);
        }
    }
    pair.dsm.set(3, 4, NODATA);
    let written = pair.obstruction();
    write_obstruction_geotiff(&path, &written).expect("an obstruction raster should be written");

    let stored = std::fs::read(&path).expect("the file should exist");
    assert!(
        crate::engine::terrain::blob::is_compressed(&stored),
        "a byte raster this regular must be worth wrapping"
    );

    let read = super::super::super::geometry::read_obstruction_raster(&path, 1.0)
        .expect("a stored obstruction raster should decode");
    assert_eq!(read.width, written.width);
    assert_eq!(read.height, written.height);
    assert_eq!(
        read.levels, written.levels,
        "levels must round-trip exactly"
    );
    assert!((read.resolution_m - 1.0).abs() < 1e-9);
    // Georeferencing is what lets a reloaded surface land on the same
    // ground it was cut from.
    assert!((read.origin_x - written.origin_x).abs() < 1e-6);
    assert!((read.origin_y - written.origin_y).abs() < 1e-6);
    assert_eq!(read.get(3, 4), None, "the unmeasured cell stays unmeasured");

    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn a_surface_raster_survives_being_stored_compressed() {
    // Written through the blob writer and read back through the blob
    // reader, including the georeferencing tags: `read_raster` recovers the
    // local-frame origin from them, and a surface that loses them anchors
    // at the wrong place on the ground rather than failing outright.
    let directory = std::env::temp_dir().join(format!(
        "ridgecast-surface-blob-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("test directory should be created");
    let path = directory.join("dsm-0-0.tif");

    let mut raster = SurfaceRaster::new(0.0, 64.0, 0.0, 64.0, 1.0);
    for (index, value) in raster.data.iter_mut().enumerate() {
        // Smoothly varying, like real ground: a constant raster would
        // compress no matter how the bytes were laid out and prove nothing.
        *value = (index as f32) * 0.25;
    }
    raster.min_x = -32.0;
    raster.max_y = 32.0;
    write_geotiff(&path, &raster).expect("a surface raster should be written");

    let stored = std::fs::read(&path).expect("the file should exist");
    assert!(
        crate::engine::terrain::blob::is_compressed(&stored),
        "a float raster this regular must be worth wrapping"
    );
    assert!(
        (stored.len() as f64) < (raster.data.len() * 4) as f64 * 0.9,
        "stored {} bytes for {} samples",
        stored.len(),
        raster.data.len()
    );

    let read = super::super::super::geometry::read_raster(&path, 1.0)
        .expect("a compressed surface raster should decode");
    assert_eq!(read.width, raster.width);
    assert_eq!(read.height, raster.height);
    assert_eq!(read.values, raster.data, "samples must round-trip exactly");
    assert!((read.resolution_m - 1.0).abs() < 1e-9);
    // Half a cell out from the stored corner, matching the write path.
    assert!(
        (read.origin_x - (raster.min_x + raster.resolution_m / 2.0)).abs() < 1e-6,
        "{}",
        read.origin_x
    );
    assert!(
        (read.origin_y - (raster.max_y - raster.resolution_m / 2.0)).abs() < 1e-6,
        "{}",
        read.origin_y
    );

    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn a_surface_written_by_an_older_build_still_reads() {
    // Uncompressed rasters are already on disk everywhere. The wrapper is
    // detected from the file's own bytes, so a plain TIFF must decode with
    // no migration and no second extension to thread through the paths.
    let directory = std::env::temp_dir().join(format!(
        "ridgecast-surface-legacy-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("test directory should be created");
    let compressed = directory.join("new.tif");
    let plain = directory.join("old.tif");

    let mut raster = SurfaceRaster::new(0.0, 32.0, 0.0, 32.0, 1.0);
    for (index, value) in raster.data.iter_mut().enumerate() {
        *value = (index % 17) as f32;
    }
    write_geotiff(&compressed, &raster).expect("a surface raster should be written");

    // The same TIFF stored verbatim, as every build before compression did.
    let unwrapped =
        crate::engine::terrain::blob::read(&compressed).expect("the raster should unwrap");
    std::fs::write(&plain, &unwrapped).expect("the legacy file should be written");
    assert!(!crate::engine::terrain::blob::is_compressed(&unwrapped));

    let read = super::super::super::geometry::read_raster(&plain, 1.0)
        .expect("an uncompressed surface raster must still decode");
    assert_eq!(read.values, raster.data);

    let _ = std::fs::remove_dir_all(directory);
}

#[test]
fn raster_binning_correctly_updates_max_and_min() {
    let mut raster = SurfaceRaster::new(-10.0, 10.0, -10.0, 10.0, 1.0);

    // DSM mode: max height
    raster.update_point(0.5, 0.5, 10.0, Surface::Dsm);
    raster.update_point(0.5, 0.5, 25.0, Surface::Dsm);
    raster.update_point(0.5, 0.5, 15.0, Surface::Dsm);

    let val = raster.get(10, 9); // col 10 (0..1), row 9 (0..1)
    assert_eq!(val, 25.0);

    // DTM mode: min height
    let mut dtm_raster = SurfaceRaster::new(-10.0, 10.0, -10.0, 10.0, 1.0);
    dtm_raster.update_point(0.5, 0.5, 25.0, Surface::Dtm);
    dtm_raster.update_point(0.5, 0.5, 10.0, Surface::Dtm);
    dtm_raster.update_point(0.5, 0.5, 15.0, Surface::Dtm);

    let dtm_val = dtm_raster.get(10, 9);
    assert_eq!(dtm_val, 10.0);
}

#[test]
fn raster_gap_filling_fills_empty_cells() {
    let mut raster = SurfaceRaster::new(-5.0, 5.0, -5.0, 5.0, 1.0);
    raster.set(0, 0, 10.0);
    raster.set(2, 0, 20.0);
    assert_eq!(raster.get(1, 0), NODATA);

    raster.fill_gaps(1, 1).expect("fill test raster");
    assert_eq!(raster.get(1, 0), 15.0);
}

#[test]
fn repeated_passes_close_a_void_wider_than_the_window() {
    let mut raster = SurfaceRaster::new(0.0, 9.0, 0.0, 1.0, 1.0);
    raster.set(0, 0, 10.0);
    raster.set(8, 0, 10.0);
    // One radius-1 pass cannot reach the middle of a seven-cell void.
    let mut single = raster.clone();
    single.fill_gaps(1, 1).expect("fill test raster");
    assert_eq!(single.get(4, 0), NODATA);

    raster.fill_gaps(1, 4).expect("fill test raster");
    assert_ne!(raster.get(4, 0), NODATA);
}

#[test]
fn directional_interpolation_crosses_a_large_building_footprint() {
    let mut raster = SurfaceRaster::new(0.0, 41.0, 0.0, 41.0, 1.0);
    for row in 0..41 {
        for column in 0..41 {
            raster.set(column, row, 100.0 + column as f32 * 0.2 + row as f32 * 0.1);
        }
    }
    for row in 5..36 {
        for column in 5..36 {
            raster.set(column, row, NODATA);
        }
    }

    raster
        .interpolate_enclosed_gaps(40)
        .expect("fill test raster");

    assert!((raster.get(20, 20) - 106.0).abs() < 1e-4);
    assert_eq!(raster.get(10, 10), 103.0);
}

#[test]
fn directional_interpolation_does_not_cross_an_unbounded_or_oversized_gap() {
    let mut oversized = SurfaceRaster::new(0.0, 20.0, 0.0, 1.0, 1.0);
    oversized.set(0, 0, 10.0);
    oversized.set(19, 0, 20.0);
    oversized
        .interpolate_enclosed_gaps(10)
        .expect("fill test raster");
    assert_eq!(oversized.get(10, 0), NODATA);

    let mut open = SurfaceRaster::new(0.0, 5.0, 0.0, 5.0, 1.0);
    open.set(4, 2, 10.0);
    open.interpolate_enclosed_gaps(10)
        .expect("fill test raster");
    assert_eq!(open.get(2, 2), NODATA);
}

#[test]
fn georeferencing_survives_the_geotiff_round_trip() {
    let directory = std::env::temp_dir().join(format!(
        "ridgecast-geotiff-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    std::fs::create_dir_all(&directory).expect("temp dir");
    let path = directory.join("dsm.tif");

    let mut raster = SurfaceRaster::new(-400.0, -200.0, 150.0, 300.0, 2.0);
    raster.set(0, 0, 42.0);
    write_geotiff(&path, &raster).expect("write");

    let reloaded = super::super::super::geometry::read_raster(&path, 2.0).expect("read");
    assert_eq!(reloaded.width, raster.width);
    assert_eq!(reloaded.height, raster.height);
    assert_eq!(reloaded.resolution_m, 2.0);
    assert!(
        (reloaded.origin_x - (raster.min_x + raster.resolution_m / 2.0)).abs() < 1e-6,
        "origin_x was {} not {}",
        reloaded.origin_x,
        raster.min_x
    );
    assert!(
        (reloaded.origin_y - (raster.max_y - raster.resolution_m / 2.0)).abs() < 1e-6,
        "origin_y was {} not {}",
        reloaded.origin_y,
        raster.max_y
    );
    // The upper-left sample must be readable at the coordinate it was
    // written at, which is exactly what the missing tags used to break.
    assert_eq!(
        reloaded.cell_at(
            raster.min_x + raster.resolution_m / 2.0,
            raster.max_y - raster.resolution_m / 2.0
        ),
        Some((0usize, 0usize))
    );
    assert_eq!(reloaded.get(0, 0), Some(42.0));
    let _ = std::fs::remove_dir_all(&directory);
}

/// End-to-end against the live USGS 3DEP bucket. Ignored by default so the
/// suite stays offline; run with `--ignored` to re-verify the whole chain
/// after touching hierarchy paging, CRS handling, or node bounds.

#[test]
fn decimation_and_obstruction_respect_cancellation() {
    let raster = SurfaceRaster::new(0.0, 100.0, 0.0, 100.0, 1.0);
    let cancel = AtomicBool::new(true);
    let decimated_err = raster.try_decimated_cancellable(&cancel);
    assert!(
        decimated_err.is_err(),
        "decimation should cancel immediately when token is set"
    );

    let pair = SurfacePair::try_new((0.0, 100.0, 0.0, 100.0), 1.0).unwrap();
    let obstruction_err = pair.try_obstruction_cancellable(&cancel);
    assert!(
        obstruction_err.is_err(),
        "obstruction should cancel immediately when token is set"
    );

    // When cancel is false, they should succeed
    let not_canceled = AtomicBool::new(false);
    assert!(raster.try_decimated_cancellable(&not_canceled).is_ok());
    assert!(pair.try_obstruction_cancellable(&not_canceled).is_ok());
}
