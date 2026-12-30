use super::*;

#[test]
fn raster_memory_local_snapshot_seals_allocation_metadata_before_native_reader() {
    use std::io::{Seek, SeekFrom, Write};
    let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
    let bytes = native_las_returns(&[native_return(0.0, 2), native_return(6.0, 6)]);
    std::fs::write(file.path(), &bytes).unwrap();
    let path = file.path().to_owned();
    native::AFTER_VALIDATION.with(|hook| {
        hook.replace(Some(Box::new(move || {
            let mut original = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            // Change an actual allocation-driving VLR count after the
            // prevalidation, before las::Reader re-reads the LAS header.
            original.seek(SeekFrom::Start(100)).unwrap();
            original.write_all(&100_u32.to_le_bytes()).unwrap();
            original.flush().unwrap();
        })));
    });
    let build = build_surfaces_from_laz(
        file.path(),
        &LocalFrame::centered(0.0, 0.0),
        Some(SourceCrs::WebMercator),
        1.0,
        &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
        &[(0.0, 8.0, 0.0, 8.0)],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(build.report.accepted_points, 2);
    assert_eq!(build.pairs[0].dsm.data[0], 6.0);
    let changed = std::fs::read(file.path()).unwrap();
    assert_eq!(&changed[100..104], &100_u32.to_le_bytes());
    assert!(native::reader(std::io::Cursor::new(changed)).is_err());
}

#[test]
fn raster_memory_small_local_source_succeeds_with_256_mib() {
    let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
    std::fs::write(file.path(), native_las_returns(&[native_return(0.0, 2)])).unwrap();
    let build = memory::with_available(256 * 1024 * 1024, || {
        build_surfaces_from_laz(
            file.path(),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
            &AtomicBool::new(false),
        )
    })
    .unwrap();
    assert_eq!(build.report.accepted_points, 1);
}

#[test]
fn raster_memory_rejected_stream_cancellation_does_not_wait_for_a_full_chunk() {
    use std::io::{Read, Seek};
    use std::sync::Arc;
    struct CancelRead {
        bytes: std::io::Cursor<Vec<u8>>,
        cancel: Arc<AtomicBool>,
        trigger: u64,
    }
    impl Read for CancelRead {
        fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
            let count = self.bytes.read(out)?;
            if self.bytes.position() >= self.trigger {
                self.cancel.store(true, Ordering::Relaxed);
            }
            Ok(count)
        }
    }
    impl Seek for CancelRead {
        fn seek(&mut self, to: std::io::SeekFrom) -> std::io::Result<u64> {
            self.bytes.seek(to)
        }
    }
    let mut rejected = native_return(0.0, 2);
    rejected.is_withheld = true;
    let bytes = native_las_returns(&vec![rejected; 10_000]);
    let header = las::raw::Header::read_from(bytes.as_slice()).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let mut reader = Reader::new(CancelRead {
        bytes: std::io::Cursor::new(bytes),
        cancel: cancel.clone(),
        trigger: u64::from(header.offset_to_point_data)
            + 2000 * u64::from(header.point_data_record_length),
    })
    .unwrap();
    let frame = LocalFrame::centered(0.0, 0.0);
    let result = decode_point_chunks(
        &mut reader,
        DecodeArea {
            frame: &frame,
            crs: SourceCrs::WebMercator,
            rings: &[],
            crops: &[],
        },
        &cancel,
        |_| panic!("withheld returns must not reach ingestion"),
    );
    assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
    assert!(reader.seek(10_000).is_ok());
}

#[test]
fn raster_memory_native_small_clouds_and_saturated_tallies_are_chunk_independent() {
    let frame = LocalFrame::centered(0.0, 0.0);
    let crops = [(0.0, 8.0, 0.0, 8.0)];
    let rings = vec![vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]];
    for classified in [false, true] {
        for count in [17, 65_537] {
            let mut returns = vec![native_return(12.0, 6); count];
            returns[0] = native_return(0.0, if classified { 2 } else { 6 });
            returns[1] = native_return(0.0, 9);
            let bytes = native_returns(&returns, true);
            let mut expected = None;
            for chunk in [2, 7, 64, 4096] {
                let mut pairs = surface_pairs_for_crops(&crops, 1.0).unwrap();
                let mut reader = native::reader(std::io::Cursor::new(bytes.clone())).unwrap();
                TEST_CHUNK_POINTS.with(|size| size.set(chunk));
                let result = decode_point_chunks(
                    &mut reader,
                    DecodeArea {
                        frame: &frame,
                        crs: SourceCrs::WebMercator,
                        rings: &rings,
                        crops: &crops,
                    },
                    &AtomicBool::new(false),
                    |points| {
                        ingest_into_tiles(&mut pairs, points);
                        Ok(())
                    },
                );
                TEST_CHUNK_POINTS.with(|size| size.set(memory::CHUNK_POINTS));
                assert_eq!(result.unwrap(), count as u64);
                let pair = pairs.pop().unwrap().finish().unwrap();
                assert_eq!(pair.occupancy.total[0], count.min(u16::MAX as usize) as u16);
                let actual = (
                    pair.dsm.data.clone(),
                    pair.dtm.data.clone(),
                    pair.support.cells.clone(),
                    pair.occupancy.total.clone(),
                    pair.occupancy.bare.clone(),
                    pair.density().percent,
                    pair.obstruction().levels,
                );
                if let Some(expected) = &expected {
                    assert_eq!(&actual, expected);
                } else {
                    expected = Some(actual);
                }
            }
        }
    }
}

#[test]
fn raster_memory_native_chunks_preserve_all_planes_across_crop_resets() {
    let mut returns = Vec::new();
    for index in 0..10_003 {
        let mut point = native_return(
            (index % 31) as f64 + 80.0,
            if index == 10_002 { 2 } else { 6 },
        );
        point.x = if index % 3 == 0 { 20.5 } else { 4.5 };
        point.is_synthetic = index % 7 == 0;
        point.is_overlap = index % 11 == 0;
        returns.push(point);
    }
    let scratch = tempfile::tempdir().unwrap();
    let path = scratch.path().join("many.laz");
    std::fs::write(&path, native_returns(&returns, true)).unwrap();
    let frame = LocalFrame::centered(0.0, 0.0);
    let rings = vec![vec![
        (0.0, 0.0),
        (28.0, 0.0),
        (28.0, 8.0),
        (0.0, 8.0),
        (0.0, 0.0),
    ]];
    let crops = [
        (0.0, 8.0, 0.0, 8.0),
        (4.0, 12.0, 0.0, 8.0),
        (20.0, 28.0, 0.0, 8.0),
    ];
    let mut expected = None;
    for chunk in [4096, 1, 2, 7, 64, 513] {
        TEST_CHUNK_POINTS.with(|size| size.set(chunk));
        let build = build_surfaces_from_laz(
            &path,
            &frame,
            Some(SourceCrs::WebMercator),
            1.0,
            &rings,
            &crops,
            &AtomicBool::new(false),
        );
        TEST_CHUNK_POINTS.with(|size| size.set(memory::CHUNK_POINTS));
        let build = build.unwrap();
        assert_eq!(build.report.accepted_points, 10_003);
        let actual: Vec<_> = build
            .pairs
            .iter()
            .map(|p| {
                (
                    p.dsm.data.clone(),
                    p.dtm.data.clone(),
                    p.occupancy.total.clone(),
                    p.occupancy.bare.clone(),
                    p.support.cells.clone(),
                    p.obstruction().levels,
                    p.density().percent,
                )
            })
            .collect();
        if let Some(expected) = &expected {
            assert_eq!(&actual, expected, "chunk size {chunk}");
        } else {
            expected = Some(actual);
        }
    }
}

#[test]
fn raster_memory_late_decode_failure_rolls_back_every_crop_and_counter() {
    let frame = LocalFrame::centered(0.0, 0.0);
    let rings = vec![vec![
        (0.0, 0.0),
        (28.0, 0.0),
        (28.0, 8.0),
        (0.0, 8.0),
        (0.0, 0.0),
    ]];
    let crops = [(0.0, 8.0, 0.0, 8.0), (20.0, 28.0, 0.0, 8.0)];
    let mut pairs = surface_pairs_for_crops(&crops, 1.0).unwrap();
    ingest_into_tiles(
        &mut pairs,
        &[
            DecodedPoint {
                x: 0.5,
                y: 7.5,
                z: 100.0,
                class: 1,
            },
            DecodedPoint {
                x: 20.5,
                y: 7.5,
                z: 90.0,
                class: 1,
            },
        ],
    );
    let before: Vec<_> = pairs
        .iter()
        .map(|p| {
            (
                p.dsm.data.clone(),
                p.dtm.data.clone(),
                p.occupancy.total.clone(),
                p.occupancy.bare.clone(),
                p.support.cells.clone(),
                p.has_classified_ground,
            )
        })
        .collect();
    let mut returns = vec![native_return(-20.0, 2); 8193];
    returns[8192].x = 20.5;
    let mut bytes = native_las_returns(&returns);
    bytes.truncate(bytes.len() - 5);
    // Exercise the actual streaming error after two consumed chunks. The
    // production metadata pass catches this simple truncation even earlier.
    let mut reader = Reader::new(std::io::Cursor::new(bytes)).unwrap();
    let mut journal = memory::NodeJournal::new(&pairs).unwrap();
    journal.begin(&pairs);
    let mut consumed = 0;
    let cancel = AtomicBool::new(false);
    let result = decode_point_chunks(
        &mut reader,
        DecodeArea {
            frame: &frame,
            crs: SourceCrs::WebMercator,
            rings: &rings,
            crops: &crops,
        },
        &cancel,
        |chunk| {
            consumed += chunk.len();
            journal.ingest(&mut pairs, chunk, &cancel)
        },
    );
    assert_eq!(consumed, 8192);
    assert!(result.is_err());
    journal.finish(&mut pairs, false);
    let after: Vec<_> = pairs
        .iter()
        .map(|p| {
            (
                p.dsm.data.clone(),
                p.dtm.data.clone(),
                p.occupancy.total.clone(),
                p.occupancy.bare.clone(),
                p.support.cells.clone(),
                p.has_classified_ground,
            )
        })
        .collect();
    assert_eq!(before, after);
    // Reusing the cleared journal commits a successful replacement exactly once.
    journal.begin(&pairs);
    journal
        .ingest(
            &mut pairs,
            &[DecodedPoint {
                x: 0.5,
                y: 7.5,
                z: 80.0,
                class: 2,
            }],
            &cancel,
        )
        .unwrap();
    journal.finish(&mut pairs, true);
    assert!(pairs.iter().all(|p| p.has_classified_ground));
    assert_eq!(pairs[0].occupancy.total[0], 2);
    assert!(pairs[1].dtm.data.iter().all(|&z| z == NODATA));
}

#[test]
fn raster_memory_native_chunk_and_layer_claims_are_preflighted() {
    let bytes = native_returns(&[native_return(1.0, 2)], true);
    let header = las::raw::Header::read_from(bytes.as_slice()).unwrap();
    let point = header.offset_to_point_data as usize;
    let table = i64::from_le_bytes(bytes[point..point + 8].try_into().unwrap()) as usize;
    let mut forged = bytes.clone();
    forged[table + 4..table + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        native::reader(std::io::Cursor::new(forged))
            .err()
            .unwrap()
            .code,
        SurfaceErrorCode::SurfaceTooLarge
    );
    let mut forged = bytes;
    let first_layer = point + 8 + header.point_data_record_length as usize + 4;
    forged[first_layer..first_layer + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        native::reader(std::io::Cursor::new(forged))
            .err()
            .unwrap()
            .code,
        SurfaceErrorCode::SurfaceTooLarge
    );
}

#[test]
fn raster_memory_native_decode_does_not_retain_the_whole_cloud() {
    let returns: Vec<_> = (0..20_001)
        .map(|i| native_return((i % 11) as f64, if i == 20_000 { 2 } else { 6 }))
        .collect();
    let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
    std::fs::write(file.path(), native_las_returns(&returns)).unwrap();
    DECODED_POINT_HIGH_WATER.with(|mark| mark.set(0));
    let build = build_surfaces_from_laz(
        file.path(),
        &LocalFrame::centered(0.0, 0.0),
        Some(SourceCrs::WebMercator),
        1.0,
        &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
        &[(0.0, 8.0, 0.0, 8.0)],
        &AtomicBool::new(false),
    )
    .unwrap();
    assert_eq!(build.report.accepted_points, 20_001);
    assert_eq!(build.pairs[0].occupancy.total[0], 20_001);
    assert!(
        DECODED_POINT_HIGH_WATER.with(|mark| mark.get()) <= 4096,
        "whole native cloud retained"
    );
}

#[test]
fn raster_memory_refuses_full_working_set_before_allocating_planes() {
    TEST_WORKING_LIMIT.with(|limit| limit.set(Some(1024 * 1024)));
    let result = surface_pairs_for_crops(&[(0.0, 512.0, 0.0, 512.0)], 1.0);
    TEST_WORKING_LIMIT.with(|limit| limit.set(None));
    assert_eq!(
        result.err().map(|error| error.code),
        Some(SurfaceErrorCode::SurfaceTooLarge)
    );
}

#[test]
fn raster_memory_exact_admission_boundary_and_combined_crops() {
    let crop = (0.0, 8.0, 0.0, 8.0);
    let required = memory::WorkingSet::for_crops(&[crop], 1.0).unwrap();
    assert!(
        memory::with_available(required.peak, || surface_pairs_for_crops(&[crop], 1.0)).is_ok()
    );
    assert_eq!(
        memory::with_available(required.peak - 1, || surface_pairs_for_crops(&[crop], 1.0))
            .err()
            .unwrap()
            .code,
        SurfaceErrorCode::SurfaceTooLarge
    );
    assert_eq!(
        memory::with_available(required.peak, || surface_pairs_for_crops(
            &[crop, crop],
            1.0
        ))
        .err()
        .unwrap()
        .code,
        SurfaceErrorCode::SurfaceTooLarge
    );
    assert!(memory::WorkingSet::for_crops(&[(0.0, f64::MAX, 0.0, f64::MAX)], 1.0).is_err());
    // Native file opening must not happen when admission has already failed.
    let result = memory::with_available(required.peak - 1, || {
        build_surfaces_from_laz(
            Path::new("absent-admission-fixture.las"),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 0.0), (8.0, 0.0), (8.0, 8.0), (0.0, 8.0)]],
            &[crop],
            &AtomicBool::new(false),
        )
    });
    assert_eq!(
        result.err().unwrap().code,
        SurfaceErrorCode::SurfaceTooLarge
    );
}

#[test]
fn raster_memory_forged_native_metadata_is_refused_before_reader_allocation() {
    let mut evlr = native_las_returns(&[native_return(0.0, 2)]);
    let end = evlr.len() as u64;
    evlr[235..243].copy_from_slice(&end.to_le_bytes());
    evlr[243..247].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(
        native::reader(std::io::Cursor::new(evlr))
            .err()
            .unwrap()
            .code,
        SurfaceErrorCode::SurfaceTooLarge
    );
    for (offset, vlrs) in [(64 * 1024 * 1024, 0), (227, u32::MAX)] {
        let header = las::raw::Header {
            offset_to_point_data: offset,
            number_of_variable_length_records: vlrs,
            number_of_point_records: 1,
            ..Default::default()
        };
        let mut bytes = Vec::new();
        header.write_to(&mut bytes).unwrap();
        let file = tempfile::NamedTempFile::with_suffix(".las").unwrap();
        std::fs::write(file.path(), bytes).unwrap();
        let result = build_surfaces_from_laz(
            file.path(),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
            &AtomicBool::new(false),
        );
        assert_eq!(
            result.err().map(|error| error.code),
            Some(SurfaceErrorCode::SurfaceTooLarge)
        );
    }
}

#[test]
fn native_builder_preserves_scoped_generation_before_any_input_work() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let old = crate::engine::download_tracker::cancel_all_generation().wrapping_sub(1);
    crate::engine::download_tracker::with_download_generation(old, || {
        let result = build_surfaces_from_ept_url(
            "http://127.0.0.1:9/ept.json",
            &LocalFrame::centered(0.0, 0.0),
            1.0,
            &[],
            &[],
            &AtomicBool::new(false),
        );
        // The former recapture returned a successful empty build here.
        // Stale work must be refused even before crop/header processing.
        assert_eq!(result.err().unwrap().code, SurfaceErrorCode::Canceled);
    });
}

#[test]
fn native_las_withheld_returns_cannot_raise_the_surface_or_lower_ground() {
    for (z, class) in [(100.0, 6), (-100.0, GROUND_CLASS)] {
        let mut withheld = native_return(z, class);
        withheld.is_withheld = true;
        let bytes = native_las_returns(&[
            native_return(0.0, GROUND_CLASS),
            native_return(6.0, 6),
            withheld,
        ]);
        let file = tempfile::NamedTempFile::with_suffix(".las").expect("LAS fixture");
        std::fs::write(file.path(), bytes).expect("write LAS fixture");
        let pairs = extract_surfaces_from_laz(
            file.path(),
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
            &[(0.0, 8.0, 0.0, 8.0)],
        )
        .expect("reconstruct native LAS fixture");
        assert_eq!(pairs[0].dsm.get(0, 0), 6.0, "withheld class {class}");
        assert_eq!(pairs[0].dtm.get(0, 0), 0.0, "withheld class {class}");
        assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
        assert_eq!(pairs[0].occupancy.total[0], 2);
        assert_eq!(pairs[0].occupancy.bare[0], 1);
        assert_eq!(pairs[0].density().get(0, 0), Some(50));
    }
}

#[test]
fn native_las_keeps_synthetic_and_overlap_returns_but_filters_noise() {
    let mut synthetic = native_return(6.0, 6);
    synthetic.is_synthetic = true;
    let mut overlap = native_return(9.0, 6);
    overlap.is_overlap = true;
    let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
    ingest_native_las(
        &mut pairs,
        native_las_returns(&[
            native_return(0.0, GROUND_CLASS),
            synthetic,
            overlap,
            native_return(-100.0, 7),
            native_return(100.0, 18),
        ]),
        SourceCrs::WebMercator,
    );
    assert_eq!(pairs[0].dsm.get(0, 0), 9.0);
    assert_eq!(pairs[0].dtm.get(0, 0), 0.0);
    assert_eq!(pairs[0].occupancy.total[0], 3);
    assert_eq!(pairs[0].occupancy.bare[0], 1);
    assert_eq!(pairs[0].density().get(0, 0), Some(67));
}

/// The normal LAS writer refuses malformed coordinates. Encode raw LAS
/// records so the reader still exercises the actual scale/offset decoding.

#[test]
fn native_las_invalid_elevations_do_not_affect_extrema_or_return_counts() {
    for z in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e39, -1e39] {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            malformed_native_las(2, 1.0, z, 0),
            SourceCrs::WebMercator,
        );
        assert_eq!(pairs[0].occupancy.total[0], 0, "invalid Z {z}");
        assert!(!pairs[0].has_classified_ground, "invalid Z {z}");
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(0.0, GROUND_CLASS), native_return(6.0, 6)]),
            SourceCrs::WebMercator,
        );
        let pair = pairs
            .pop()
            .expect("surface pair")
            .finish()
            .expect("finish surface");
        assert_eq!(pair.dsm.get(0, 0), 6.0, "after invalid Z {z}");
        assert_eq!(pair.dtm.get(0, 0), 0.0, "after invalid Z {z}");
        assert_eq!(pair.obstruction().get(0, 0), Some(6.0));
        assert_eq!(pair.density().get(0, 0), Some(50));
    }
}

#[test]
fn native_las_mercator_overflow_cannot_invent_returns_at_the_poles() {
    for (northing, latitude) in [(1e300, 90.0), (-1e300, -90.0)] {
        let mut reader = Reader::new(std::io::Cursor::new(malformed_native_las(
            1, 1.0, northing, 0,
        )))
        .expect("native LAS reader");
        let crop = (-4.0, 4.0, -4.0, 4.0);
        let points = decode_points(
            &mut reader,
            &LocalFrame::centered(latitude, 0.0),
            SourceCrs::WebMercator,
            &[vec![(-4.0, 4.0), (4.0, 4.0), (4.0, -4.0), (-4.0, -4.0)]],
            &[crop],
        )
        .expect("decode native LAS returns");
        let mut pairs = vec![SurfacePair::new(crop, 1.0)];
        ingest_into_tiles(&mut pairs, &points);
        assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
        assert_eq!(pairs[0].dsm.filled_cells(), 0);
    }
}

#[test]
fn native_las_valid_returns_after_coordinate_overflow_remain_usable() {
    let mut bytes = malformed_native_las(0, f64::MAX, 0.5, 2);
    let mut header =
        las::raw::Header::read_from(std::io::Cursor::new(&bytes)).expect("raw LAS header");
    header.number_of_point_records = 2;
    header.number_of_points_by_return[0] = 2;
    header
        .write_to(std::io::Cursor::new(&mut bytes))
        .expect("second return count");
    // x=0 restores a valid 0.5 m easting under the same scale/offset that
    // overflowed the first return. Both are decoded in the same stream.
    las::raw::Point {
        flags: las::raw::point::Flags::TwoByte(9, 2),
        ..las::raw::Point::default()
    }
    .write_to(&mut bytes, &las::point::Format::new(0).expect("format 0"))
    .expect("later valid LAS return");
    let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
    ingest_native_las(&mut pairs, bytes, SourceCrs::WebMercator);
    ingest_native_las(
        &mut pairs,
        native_las_returns(&[native_return(6.0, 6)]),
        SourceCrs::WebMercator,
    );
    assert_eq!(pairs[0].dtm.get(0, 0), 0.0);
    assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
    assert_eq!(pairs[0].occupancy.total[0], 2);
    assert_eq!(pairs[0].density().get(0, 0), Some(50));
}

#[test]
fn canceled_cached_las_decode_refuses_valid_input_and_restores_other_work() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("survey.las");
    {
        let mut writer = las::Writer::from_path(&path, las::Header::default()).unwrap();
        for _ in 0..8192 {
            writer
                .write_point(las::Point {
                    x: 0.,
                    y: 0.,
                    z: 10.,
                    ..Default::default()
                })
                .unwrap();
        }
    }
    let frame = LocalFrame::centered(0., 0.);
    let crops = [(-1., 1., -1., 1.)];
    let rings = [vec![(-1., -1.), (1., -1.), (1., 1.), (-1., 1.)]];
    let decode = || {
        let mut reader = Reader::from_path(&path).unwrap();
        decode_points(&mut reader, &frame, SourceCrs::Wgs84, &rings, &crops)
    };
    assert_eq!(decode().unwrap().len(), 8192);
    let flag = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(1));
    crate::engine::download_tracker::with_task_cancellation(flag.clone(), || {
        let captured = crate::engine::download_tracker::current_task_cancellation();
        flag.store(0, Ordering::Relaxed);
        assert_eq!(decode().err().unwrap().code, SurfaceErrorCode::Canceled);
        let result = rayon::join(
            || {
                crate::engine::download_tracker::with_captured_task_cancellation(
                    captured.clone(),
                    decode,
                )
            },
            || {
                crate::engine::download_tracker::with_captured_task_cancellation(
                    captured.clone(),
                    decode,
                )
            },
        );
        assert_eq!(result.0.err().unwrap().code, SurfaceErrorCode::Canceled);
        assert_eq!(result.1.err().unwrap().code, SurfaceErrorCode::Canceled);
    });
    assert_eq!(decode().unwrap().len(), 8192);
}

#[test]
fn web_mercator_inverse_matches_a_known_point() {
    // EPSG:3857 coordinates of 47.348 N, 122.216 W.
    let (lat, lon) = SourceCrs::WebMercator.to_wgs84(-13_605_022.9, 5_999_062.7);
    assert!((lon - -122.216).abs() < 0.001, "longitude was {lon}");
    assert!((lat - 47.348).abs() < 0.001, "latitude was {lat}");
}

#[test]
fn utm_inverse_matches_a_published_reference() {
    // UTM 10N easting/northing of downtown Seattle.
    let (lat, lon) = SourceCrs::Utm {
        zone: 10,
        north: true,
    }
    .to_wgs84(550_200.0, 5_272_650.0);
    assert!((lat - 47.6062).abs() < 0.002, "latitude was {lat}");
    assert!((lon - -122.3321).abs() < 0.002, "longitude was {lon}");
}

#[test]
fn epsg_codes_map_to_supported_projections() {
    assert_eq!(SourceCrs::from_epsg(3857), Some(SourceCrs::WebMercator));
    assert_eq!(SourceCrs::from_epsg(4326), Some(SourceCrs::Wgs84));
    assert_eq!(
        SourceCrs::from_epsg(32_610),
        Some(SourceCrs::Utm {
            zone: 10,
            north: true
        })
    );
    assert_eq!(
        SourceCrs::from_epsg(32_755),
        Some(SourceCrs::Utm {
            zone: 55,
            north: false
        })
    );
    assert_eq!(SourceCrs::from_epsg(2926), Some(SourceCrs::Epsg(2926)));
}
