use super::*;
use crate::engine::lidar::surface::{DecodedPoint, NODATA};

/// Builds a compiler on the adapter named by `RIDGECAST_BENCH_ADAPTER`; panics if unavailable
/// so the ignored qualification tests cannot pass silently without hardware.
fn compiler() -> GpuSurfaceCompiler {
    let wanted = std::env::var("RIDGECAST_BENCH_ADAPTER").unwrap_or_default();
    let engine = crate::engine::gpu::GpuEngine::new_for_adapter(&wanted)
        .expect("requested GPU unavailable; this explicit qualification did not pass");
    assert!(
        engine
            .identity()
            .to_lowercase()
            .contains(&wanted.to_lowercase())
    );
    GpuSurfaceCompiler::new(engine.compute_device()).expect("initialize surface compiler")
}

/// 1 m grid with a ground and a surface return per cell, skipping every 7th column and 9th row
/// so gap filling has holes to bridge. `classified` toggles class-2 ground vs unclassified.
fn fixture(width: usize, height: usize, classified: bool) -> SurfacePair {
    let mut pair = SurfacePair::new((0.0, width as f64, 0.0, height as f64), 1.0);
    pair.has_classified_ground = classified;
    let mut points = Vec::new();
    for row in 0..height {
        for col in 0..width {
            if col % 7 == 3 || row % 9 == 4 {
                continue;
            }
            let ground = -12.0 + col as f64 * 0.13 + row as f64 * 0.27;
            for (z, classification) in
                [(ground, if classified { 2 } else { 1 }), (ground + 23.0, 6)]
            {
                points.push(DecodedPoint {
                    x: col as f64 + 0.5,
                    y: height as f64 - row as f64 - 0.5,
                    z,
                    class: classification,
                });
            }
        }
    }
    pair.ingest(&points);
    pair
}

/// Runs `pair` through the GPU and `expected` through the CPU path; support and quantized
/// levels must match exactly, elevations within the 1 mm envelope.
fn parity(mut pair: SurfacePair, mut expected: SurfacePair) {
    expected = expected.finish_cpu().unwrap();
    compiler()
        .finish(&mut pair, &AtomicBool::new(false))
        .unwrap();
    assert_eq!(pair.support.cells, expected.support.cells);
    assert_eq!(
        pair.try_density().unwrap().percent,
        expected.try_density().unwrap().percent
    );
    assert_eq!(
        pair.try_obstruction().unwrap().levels,
        expected.try_obstruction().unwrap().levels
    );
    for (gpu, cpu) in pair
        .dsm
        .data
        .iter()
        .zip(&expected.dsm.data)
        .chain(pair.dtm.data.iter().zip(&expected.dtm.data))
    {
        assert_eq!(*gpu == NODATA, *cpu == NODATA);
        if *cpu != NODATA {
            assert!((gpu - cpu).abs() <= 0.001, "{gpu} vs {cpu}");
        }
    }
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_support_and_density_match_cpu() {
    parity(fixture(41, 31, true), fixture(41, 31, true));
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_retains_unclassified_minimum_return_fallback() {
    parity(fixture(19, 17, false), fixture(19, 17, false));
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_failed_regions_and_donors_match_cpu() {
    let make = || {
        let mut pair = fixture(47, 39, true);
        pair.mark_failed_region((2.0, 15.0, 10.0, 29.0), &AtomicBool::new(false))
            .unwrap();
        pair
    };
    parity(make(), make());
}

#[test]
fn gpu_precision_or_limits_refuse_before_allocation() {
    let mut pair = fixture(5, 5, true);
    let limits = wgpu::Limits::default();
    assert!(validate_pair(&pair, &limits).is_ok());
    pair.dsm.data[0] = f32::NAN;
    assert_eq!(
        validate_pair(&pair, &limits),
        Err(SurfaceGpuFailure::Precision)
    );
    pair.dsm.data[0] = 2048.0;
    assert_eq!(
        validate_pair(&pair, &limits),
        Err(SurfaceGpuFailure::Precision)
    );
    pair.dsm.data[0] = 0.0;
    let tiny = wgpu::Limits {
        max_buffer_size: 64,
        ..limits
    };
    assert_eq!(validate_pair(&pair, &tiny), Err(SurfaceGpuFailure::Limits));
}

#[test]
fn gpu_quantization_threshold_repairs_submillimeter_differences() {
    let cpu = [300.30002_f32, 300.0];
    let gpu = [300.3_f32, 300.0];
    assert!((cpu[0] - gpu[0]).abs() < 0.001);
    let quantize = crate::engine::lidar::geometry::quantize_obstruction;
    assert_ne!(
        quantize(f64::from(cpu[0] - cpu[1])),
        quantize(f64::from(gpu[0] - gpu[1]))
    );
    assert_eq!(preserve_quantized_obstruction(gpu, cpu), cpu);
    assert_eq!(
        preserve_quantized_obstruction([20.0, 10.0], [20.00001, 10.0]),
        [20.0, 10.0]
    );
    assert_eq!(
        preserve_quantized_obstruction([NODATA, 10.0], [NODATA, 10.0]),
        [NODATA, 10.0]
    );
    assert_eq!(
        preserve_quantized_obstruction([-1024.0, -1024.0], [-1024.0, -1024.0]),
        [-1024.0, -1024.0]
    );
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_preserves_missing_cells_when_there_are_no_returns() {
    parity(
        SurfacePair::new((0.0, 27.0, 0.0, 19.0), 1.0),
        SurfacePair::new((0.0, 27.0, 0.0, 19.0), 1.0),
    );
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_cancellation_leaves_input_unchanged() {
    let mut pair = fixture(21, 19, true);
    let dsm = pair.dsm.data.clone();
    let dtm = pair.dtm.data.clone();
    let support = pair.support.cells.clone();
    let mut compiler = compiler();
    assert_eq!(
        compiler.finish(&mut pair, &AtomicBool::new(true)),
        Err(SurfaceGpuFailure::Canceled)
    );
    assert_eq!(pair.dsm.data, dsm);
    assert_eq!(pair.dtm.data, dtm);
    assert_eq!(pair.support.cells, support);
    // An invalid crop also leaves the input untouched and compiler reusable.
    pair.dsm.data[0] = 4096.0;
    assert_eq!(
        compiler.finish(&mut pair, &AtomicBool::new(false)),
        Err(SurfaceGpuFailure::Precision)
    );
    assert_eq!(pair.dtm.data, dtm);
    assert_eq!(pair.support.cells, support);
    pair.dsm.data[0] = dsm[0];
    compiler.finish(&mut pair, &AtomicBool::new(false)).unwrap();
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_precision_envelope_extremes_and_fractional_donor_distances() {
    let make = || {
        let mut pair = SurfacePair::new((0.0, 53.9496, 0.0, 42.0624), 0.9144);
        for row in 0..pair.dsm.height {
            for col in 0..pair.dsm.width {
                if (row + col) % 7 == 0 {
                    continue;
                }
                let i = row * pair.dsm.width + col;
                let z = [-1024.0, 1024.0, -1023.9999, 1023.9999, 0.0, 0.00001][i % 6];
                pair.dsm.data[i] = z;
                pair.dtm.data[i] = z;
                pair.support.cells[i].observe_surface();
                pair.support.cells[i].observe_ground(true);
            }
        }
        pair
    };
    parity(make(), make());
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_brackets_enclosed_ground_gaps_and_obeys_span_limit() {
    let make = |size: usize| {
        let mut pair = SurfacePair::new((0.0, size as f64, 0.0, size as f64), 1.0);
        pair.has_classified_ground = true;
        for row in 0..size {
            for col in 0..size {
                let i = row * size + col;
                pair.dsm.data[i] = 90.0;
                pair.support.cells[i].observe_surface();
                if row == 0 || row == size - 1 || col == 0 || col == size - 1 {
                    pair.dtm.data[i] = (10.0 + row as f64 * 0.03 + col as f64 * 0.01) as f32;
                    pair.support.cells[i].observe_ground(true);
                }
            }
        }
        pair
    };
    for size in [49, 101] {
        parity(make(size), make(size));
    }
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_native_classification_noise_sentinels_and_sidecar_roundtrip() {
    use crate::engine::lidar::surface::{SourceCrs, decode_points, ingest_into_tiles};
    let make = || {
        let mut builder = las::Builder::from((1, 4));
        builder.point_format = las::point::Format::new(6).unwrap();
        builder.point_format.is_compressed = true;
        let mut writer = las::Writer::new(
            std::io::Cursor::new(Vec::new()),
            builder.into_header().unwrap(),
        )
        .unwrap();
        for (z, class, withheld) in [
            (-12.0, 2, false),
            (6.0, 6, false),
            (400.0, 7, false),
            (-400.0, 18, false),
            (-900.0, 2, true),
            (-9999.0, 2, false),
        ] {
            writer
                .write_point(las::Point {
                    x: 0.5,
                    y: 7.5,
                    z,
                    classification: las::point::Classification::new(class).unwrap(),
                    is_withheld: withheld,
                    gps_time: Some(0.0),
                    return_number: 1,
                    number_of_returns: 1,
                    ..Default::default()
                })
                .unwrap();
        }
        let bytes = writer.into_inner().unwrap().into_inner();
        let mut reader = las::Reader::new(std::io::Cursor::new(bytes)).unwrap();
        let points = decode_points(
            &mut reader,
            &crate::engine::lidar::geometry::LocalFrame::centered(0.0, 0.0),
            SourceCrs::WebMercator,
            &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
        )
        .unwrap();
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_into_tiles(&mut pairs, &points);
        pairs.pop().unwrap()
    };
    parity(make(), make());
    let mut pair = make();
    compiler()
        .finish(&mut pair, &AtomicBool::new(false))
        .unwrap();
    let directory = tempfile::tempdir().unwrap();
    let support_path = directory.path().join("support.sup");
    let obstruction_path = directory.path().join("obstruction.tif");
    let density_path = directory.path().join("density.tif");
    let obstruction = pair.try_obstruction().unwrap();
    let density = pair.try_density().unwrap();
    crate::engine::lidar::geometry::write_support_raster(&support_path, &pair.support).unwrap();
    crate::engine::lidar::surface::write_obstruction_geotiff(&obstruction_path, &obstruction)
        .unwrap();
    crate::engine::lidar::surface::write_density_geotiff(&density_path, &density).unwrap();
    let restored =
        crate::engine::lidar::geometry::read_support_raster(&support_path, &obstruction).unwrap();
    assert_eq!(restored, pair.support);
    let restored_obstruction =
        crate::engine::lidar::geometry::read_obstruction_raster(&obstruction_path, 1.0).unwrap();
    let restored_density =
        crate::engine::lidar::geometry::read_density_raster(&density_path, 1.0).unwrap();
    assert_eq!(restored_obstruction.levels, obstruction.levels);
    assert_eq!(restored_density.percent, density.percent);
    assert_eq!(pair.support.cells[0].surface_returns, 2);
    assert_eq!(pair.support.cells[0].ground_returns, 1);
}

#[test]
#[ignore = "explicit hardware qualification; unavailable adapter is a failure"]
fn gpu_device_loss_releases_buffers_and_preserves_retry_input() {
    let mut compiler = compiler();
    compiler.compute.device.destroy();
    let mut pair = fixture(21, 19, true);
    let dsm = pair.dsm.data.clone();
    let dtm = pair.dtm.data.clone();
    let support = pair.support.cells.clone();
    assert_eq!(
        compiler.finish(&mut pair, &AtomicBool::new(false)),
        Err(SurfaceGpuFailure::Device)
    );
    assert!(compiler.buffers.is_none());
    assert_eq!(pair.dsm.data, dsm);
    assert_eq!(pair.dtm.data, dtm);
    assert_eq!(pair.support.cells, support);
}
