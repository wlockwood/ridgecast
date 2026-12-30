use super::*;

#[test]
fn support_native_roof_only_zero_is_an_estimate_not_observed_ground() {
    let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
    ingest_native_las(
        &mut pairs,
        native_las_returns(&[native_return(20.0, 1)]),
        SourceCrs::WebMercator,
    );
    let pair = pairs.pop().unwrap().finish().expect("finish surface");
    assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
    let support = pair.support().get(0, 0).unwrap();
    assert_eq!(
        support.ground_method(),
        geometry::GroundMethod::MinimumReturnObserved
    );
    assert_eq!(support.surface_method(), geometry::SurfaceMethod::Observed);
    assert_eq!((support.surface_returns, support.ground_returns), (1, 1));
    assert_eq!(support.ground_distance_m(), Some(0.0));
    let filled = pair.support().get(1, 0).unwrap();
    assert_eq!(
        filled.ground_method(),
        geometry::GroundMethod::MinimumReturnFocal
    );
    assert_eq!(filled.surface_method(), geometry::SurfaceMethod::Focal);
    assert_eq!((filled.surface_returns, filled.ground_returns), (0, 0));
    assert_eq!(filled.ground_distance_m(), Some(1.0));
}

#[test]
fn support_native_classified_zero_remains_observed() {
    let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
    let mut rejected = native_return(-20.0, 2);
    rejected.is_withheld = true;
    ingest_native_las(
        &mut pairs,
        native_las_returns(&[native_return(0.0, 2), rejected, native_return(100.0, 18)]),
        SourceCrs::WebMercator,
    );
    let pair = pairs.pop().unwrap().finish().expect("finish surface");
    assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
    let support = pair.support().get(0, 0).unwrap();
    assert_eq!(
        support.ground_method(),
        geometry::GroundMethod::ClassifiedObserved
    );
    assert_eq!(
        (
            support.surface_returns,
            support.ground_returns,
            support.ground_donor_cells
        ),
        (1, 1, 1)
    );
    assert_eq!(support.ground_distance_m(), Some(0.0));
    assert_eq!(support.surface_distance_m(), Some(0.0));
}

#[test]
fn support_classification_reset_clears_candidates_in_disjoint_crops_but_keeps_failures() {
    let mut pairs = vec![
        SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0),
        SurfacePair::new((10.0, 12.0, 0.0, 2.0), 1.0),
    ];
    ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 20.0, false)]);
    pairs[0].support.cells[0].mark_failed_source();
    pairs[0].support.cells[1].mark_failed_source();
    // Also exercise both flags surviving a reset after provisional fill.
    let provisional = pairs.remove(0).finish().unwrap();
    pairs.insert(0, provisional);
    ingest_into_tiles(&mut pairs, &[point(10.5, 1.5, 0.0, true)]);
    let cleared = pairs[0].support().get(0, 0).unwrap();
    assert_eq!(pairs[0].dtm.get(0, 0), NODATA);
    assert_eq!(cleared.ground_method(), geometry::GroundMethod::Missing);
    assert_eq!(cleared.ground_returns, 0);
    assert_eq!(cleared.ground_distance_m(), None);
    assert_eq!(cleared.surface_method(), geometry::SurfaceMethod::Observed);
    assert_eq!(cleared.surface_returns, 1);
    assert_eq!(
        cleared.failure_flags(),
        geometry::CellSupport::FAILED_SOURCE
    );
    let cleared_inference = pairs[0].support().get(1, 0).unwrap();
    assert_eq!(
        cleared_inference.ground_method(),
        geometry::GroundMethod::Missing
    );
    assert_eq!(cleared_inference.ground_returns, 0);
    assert_eq!(cleared_inference.ground_distance_m(), None);
    assert_eq!(
        cleared_inference.surface_method(),
        geometry::SurfaceMethod::Focal
    );
    assert_eq!(
        cleared_inference.failure_flags(),
        geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
    );
    assert_eq!(
        pairs[1].support().get(0, 0).unwrap().ground_method(),
        geometry::GroundMethod::ClassifiedObserved
    );
}

#[test]
fn support_bounded_building_interpolation_keeps_inherited_classified_evidence() {
    let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 41.0), 1.0)];
    let mut points = Vec::new();
    for row in 0..41 {
        points.push(point(0.5, 40.5 - row as f64, 100.0, true));
        points.push(point(40.5, 40.5 - row as f64, 140.0, true));
        for col in 1..40 {
            points.push(point(col as f64 + 0.5, 40.5 - row as f64, 132.0, false));
        }
    }
    ingest_into_tiles(&mut pairs, &points);
    let pair = pairs.pop().unwrap().finish().expect("finish surface");
    assert_eq!(pair.dtm.get(20, 20), 120.0);
    assert_eq!(pair.obstruction().get(20, 20), Some(12.0));
    let center = pair.support().get(20, 20).unwrap();
    assert_eq!(
        center.ground_method(),
        geometry::GroundMethod::ClassifiedBracketed
    );
    assert_eq!(center.surface_method(), geometry::SurfaceMethod::Observed);
    assert_eq!(center.ground_returns, 0);
    assert_eq!(center.ground_donor_cells, 2);
    assert!((20.0..50.0).contains(&center.ground_distance_m().unwrap()));
    let focal = pair.support().get(12, 20).unwrap();
    assert_eq!(
        focal.ground_method(),
        geometry::GroundMethod::ClassifiedFocal
    );
    assert!(focal.ground_distance_m().unwrap() >= 12.0);
}

#[test]
fn support_sparse_ground_does_not_promote_missing_cells_or_return_counts() {
    let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 41.0), 1.0)];
    ingest_into_tiles(
        &mut pairs,
        &[point(0.5, 40.5, 0.0, true), point(30.5, 10.5, 20.0, false)],
    );
    let pair = pairs.pop().unwrap().finish().expect("finish surface");
    let far = pair.support().get(30, 30).unwrap();
    assert_eq!(far.ground_method(), geometry::GroundMethod::Missing);
    assert_eq!(far.ground_distance_m(), None);
    assert_eq!(far.surface_method(), geometry::SurfaceMethod::Observed);
    assert_eq!(pair.obstruction().get(30, 30), None);
    let near = pair.support().get(12, 0).unwrap();
    assert_eq!(
        near.ground_method(),
        geometry::GroundMethod::ClassifiedFocal
    );
    assert_eq!(near.ground_returns, 0);
    assert!(near.ground_distance_m().unwrap() >= 12.0);
}

#[test]
fn support_filling_propagates_failed_donors_and_retains_failed_targets() {
    let mut pairs = vec![SurfacePair::new((0.0, 20.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 0.0, true)]);
    pairs[0].support.cells[0].mark_failed_source();
    pairs[0].support.cells[1].mark_failed_source();
    let pair = pairs.pop().unwrap().finish().expect("finish surface");
    let target = pair.support().get(1, 0).unwrap();
    assert_eq!(
        target.failure_flags(),
        geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
    );
    let downstream = pair.support().get(12, 0).unwrap();
    assert_eq!(
        downstream.ground_method(),
        geometry::GroundMethod::ClassifiedFocal
    );
    assert_eq!(
        downstream.failure_flags(),
        geometry::CellSupport::FAILED_DONOR
    );
    assert_eq!(downstream.ground_returns, 0);
}

#[test]
fn support_directional_inference_does_not_move_the_failed_region() {
    let mut pairs = vec![SurfacePair::new((0.0, 41.0, 0.0, 1.0), 1.0)];
    ingest_into_tiles(
        &mut pairs,
        &[
            point(0.5, 0.5, 100.0, true),
            point(40.5, 0.5, 140.0, true),
            point(20.5, 0.5, 132.0, false),
        ],
    );
    pairs[0].support.cells[0].mark_failed_source();
    pairs[0].support.cells[19].mark_failed_source();
    let pair = pairs.pop().unwrap().finish().unwrap();
    let center = pair.support().get(20, 0).unwrap();
    assert_eq!(
        center.ground_method(),
        geometry::GroundMethod::ClassifiedBracketed
    );
    assert_eq!(center.failure_flags(), geometry::CellSupport::FAILED_DONOR);
    assert_eq!(
        pair.support().get(19, 0).unwrap().failure_flags(),
        geometry::CellSupport::FAILED_SOURCE | geometry::CellSupport::FAILED_DONOR
    );
    assert_eq!(pair.obstruction().get(20, 0), Some(12.0));
}

#[test]
fn support_counts_saturate_and_independent_acquisitions_keep_their_methods() {
    let mut unclassified = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut unclassified, &vec![point(0.5, 1.5, 20.0, false); 300]);
    let mut classified = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut classified, &vec![point(0.5, 1.5, 0.0, true); 300]);
    for (pairs, method) in [
        (unclassified, geometry::GroundMethod::MinimumReturnObserved),
        (classified, geometry::GroundMethod::ClassifiedObserved),
    ] {
        let cell = pairs[0].support().get(0, 0).unwrap();
        assert_eq!(cell.ground_method(), method);
        assert_eq!((cell.surface_returns, cell.ground_returns), (255, 255));
        assert_eq!(pairs[0].occupancy.total[0], 300);
    }
}

#[test]
fn support_native_reconstruction_survives_sidecar_reopening() {
    let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
    ingest_native_las(
        &mut pairs,
        native_las_returns(&[native_return(0.0, 2), native_return(12.0, 6)]),
        SourceCrs::WebMercator,
    );
    pairs[0].support.cells[0].mark_failed_source();
    let pair = pairs.pop().unwrap().finish().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("support.sup");
    geometry::write_support_raster(&path, pair.support()).unwrap();
    let restored = geometry::read_support_raster(&path, &pair.obstruction()).unwrap();
    assert_eq!(&restored, pair.support());
    assert_eq!(
        restored.cells[0].failure_flags(),
        geometry::CellSupport::FAILED_SOURCE
    );
    assert_eq!(
        restored.cells[1].failure_flags(),
        geometry::CellSupport::FAILED_DONOR
    );
}

/// Raw LAS preserves sub-millimeter Z differences that the default fixture
/// writer would round away before the raster's Float32 conversion sees them.
fn sentinel_and_neighbor_native_las(z_record: i32, class: u8, neighbor_class: u8) -> Vec<u8> {
    let header = las::raw::Header {
        number_of_point_records: 2,
        number_of_points_by_return: [2, 0, 0, 0, 0],
        x_scale_factor: 1.0,
        y_scale_factor: 1.0,
        z_scale_factor: 0.0001,
        x_offset: 0.5,
        y_offset: 7.5,
        ..las::raw::Header::default()
    };
    let mut bytes = Vec::new();
    header.write_to(&mut bytes).unwrap();
    for point in [
        las::raw::Point {
            z: z_record,
            flags: las::raw::point::Flags::TwoByte(9, class),
            ..las::raw::Point::default()
        },
        las::raw::Point {
            x: 1,
            z: 100_000,
            flags: las::raw::point::Flags::TwoByte(9, neighbor_class),
            ..las::raw::Point::default()
        },
    ] {
        point
            .write_to(&mut bytes, &las::point::Format::new(0).unwrap())
            .unwrap();
    }
    bytes
}

fn verify_sentinel_native_roundtrip(
    class: u8,
    inferred: geometry::GroundMethod,
    observed: geometry::GroundMethod,
) {
    for z_record in [-99_990_000, -99_989_996, -99_990_004] {
        let bytes = sentinel_and_neighbor_native_las(z_record, class, class);
        let mut reader = Reader::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let source_z = reader.points().next().unwrap().unwrap().z;
        assert_eq!(source_z as f32, NODATA);
        if z_record != -99_990_000 {
            assert_ne!(source_z, f64::from(NODATA));
        }
        let directory = tempfile::tempdir().unwrap();
        let source = directory.path().join("sentinel.las");
        std::fs::write(&source, bytes).unwrap();
        let pair = extract_surfaces_from_laz(
            &source,
            &LocalFrame::centered(0.0, 0.0),
            Some(SourceCrs::WebMercator),
            1.0,
            &[vec![(0.0, 8.0), (2.0, 8.0), (2.0, 7.0), (0.0, 7.0)]],
            &[(0.0, 2.0, 7.0, 8.0)],
        )
        .unwrap()
        .pop()
        .unwrap();
        let sidecar = directory.path().join("support.sup");
        geometry::write_support_raster(&sidecar, pair.support())
            .expect("finished native cloud must have self-consistent evidence");
        let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
        assert_eq!(&restored, pair.support());
        assert_eq!(pair.dsm.data, vec![10.0, 10.0]);
        assert_eq!(pair.dtm.data, vec![10.0, 10.0]);
        assert_eq!(pair.obstruction().levels, vec![0, 0]);
        assert_eq!(pair.occupancy.total, vec![0, 1]);
        let filled = restored.get(0, 0).unwrap();
        assert_eq!(filled.ground_method(), inferred);
        assert_eq!(filled.surface_method(), geometry::SurfaceMethod::Focal);
        assert_eq!((filled.surface_returns, filled.ground_returns), (0, 0));
        assert_eq!(filled.ground_distance_m(), Some(1.0));
        let direct = restored.get(1, 0).unwrap();
        assert_eq!(direct.ground_method(), observed);
        assert_eq!(direct.surface_method(), geometry::SurfaceMethod::Observed);
        assert_eq!((direct.surface_returns, direct.ground_returns), (1, 1));
        assert_eq!(direct.ground_distance_m(), Some(0.0));
    }
}

#[test]
fn support_native_sentinel_classified_cells_finish_and_roundtrip() {
    verify_sentinel_native_roundtrip(
        2,
        geometry::GroundMethod::ClassifiedFocal,
        geometry::GroundMethod::ClassifiedObserved,
    );
}

#[test]
fn support_native_sentinel_unclassified_cells_finish_and_roundtrip() {
    verify_sentinel_native_roundtrip(
        1,
        geometry::GroundMethod::MinimumReturnFocal,
        geometry::GroundMethod::MinimumReturnObserved,
    );
}

#[test]
fn support_native_sentinel_adjacent_representable_values_remain_observed() {
    for (z_record, expected) in [
        (-99_989_990, f32::from_bits(NODATA.to_bits() - 1)),
        (-99_990_010, f32::from_bits(NODATA.to_bits() + 1)),
    ] {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            sentinel_and_neighbor_native_las(z_record, 2, 2),
            SourceCrs::WebMercator,
        );
        let pair = pairs.pop().unwrap().finish().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let sidecar = directory.path().join("support.sup");
        geometry::write_support_raster(&sidecar, pair.support()).unwrap();
        let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
        assert_eq!(pair.dsm.get(0, 0), expected);
        assert_eq!(pair.dtm.get(0, 0), expected);
        assert_eq!(pair.dtm.get(1, 0), 10.0);
        assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
        assert_eq!(
            restored.cells[0].ground_method(),
            geometry::GroundMethod::ClassifiedObserved
        );
        assert_eq!(
            restored.cells[0].surface_method(),
            geometry::SurfaceMethod::Observed
        );
        assert_eq!(
            (
                restored.cells[0].surface_returns,
                restored.cells[0].ground_returns
            ),
            (1, 1)
        );
    }
}

#[test]
fn support_native_sentinel_class2_cannot_reset_valid_minimum_candidates() {
    for z_record in [-99_990_000, -99_989_996, -99_990_004] {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(20.0, 1)]),
            SourceCrs::WebMercator,
        );
        ingest_native_las(
            &mut pairs,
            sentinel_and_neighbor_native_las(z_record, 2, 1),
            SourceCrs::WebMercator,
        );
        let pair = pairs.pop().unwrap().finish().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let sidecar = directory.path().join("support.sup");
        geometry::write_support_raster(&sidecar, pair.support()).unwrap();
        let restored = geometry::read_support_raster(&sidecar, &pair.obstruction()).unwrap();
        assert!(
            !pair.has_classified_ground,
            "unrepresentable class-2 elevation cannot establish classified ground"
        );
        assert_eq!(pair.dsm.get(0, 0), 20.0);
        assert_eq!(pair.dtm.get(0, 0), 20.0);
        assert_eq!(pair.dtm.get(1, 0), 10.0);
        assert_eq!(pair.obstruction().get(0, 0), Some(0.0));
        assert_eq!(
            restored.cells[0].ground_method(),
            geometry::GroundMethod::MinimumReturnObserved
        );
        assert_eq!(pair.occupancy.total[0], 1);
        assert_eq!(pair.occupancy.bare[0], 0);
    }
}

#[test]
fn return_ratio_is_stored_independently_from_height() {
    // Four cells with identical height possibilities but different return
    // classifications. This checks storage, not pulse penetration.
    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    let mut points = Vec::new();
    // Cell (0, 0): nine returns aloft and one ground return.
    points.extend(returns(9, 0.5, 1.5, 20.0, 5));
    points.extend(returns(1, 0.5, 1.5, 0.0, GROUND_CLASS));
    // Cell (1, 0): open ground — everything reaches bare earth.
    points.extend(returns(10, 1.5, 1.5, 0.0, GROUND_CLASS));
    // Cell (0, 1): a single wire at the same height as the conifer, over
    // grass. Just as tall, almost nothing there.
    points.extend(returns(1, 0.5, 0.5, 20.0, 5));
    points.extend(returns(19, 0.5, 0.5, 0.0, GROUND_CLASS));
    // Cell (1, 1): water. A return off a lake met no clutter.
    points.extend(returns(5, 1.5, 0.5, 0.0, WATER_CLASS));
    ingest_into_tiles(&mut pairs, &points);

    let density = pairs[0].density();
    assert_eq!(density.get(0, 0), Some(90), "non-bare return share");
    assert_eq!(density.get(1, 0), Some(0), "open ground");
    assert_eq!(density.get(0, 1), Some(5), "a single wire");
    assert_eq!(density.get(1, 1), Some(0), "open water is not clutter");

    // The height plane cannot distinguish the two return distributions,
    // which is why the diagnostic plane is stored independently.
    let obstruction = pairs[0].obstruction();
    assert_eq!(obstruction.get(0, 0), obstruction.get(0, 1));
}

#[test]
fn an_unclassified_acquisition_reports_no_density_at_all() {
    // An acquisition that never labelled a bare surface cannot supply the
    // diagnostic ratio and must report no data.
    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut pairs, &returns(8, 0.5, 1.5, 20.0, 1));

    let density = pairs[0].density();
    assert_eq!(density.get(0, 0), None);
    assert!(
        density
            .percent
            .iter()
            .all(|p| *p == geometry::DENSITY_NODATA),
        "an unclassified crop yields no measured density anywhere"
    );
}

#[test]
fn a_cell_nothing_was_measured_in_has_no_density() {
    // Distinct from a stored zero: an empty cell has no diagnostic value.
    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut pairs, &returns(4, 0.5, 1.5, 0.0, GROUND_CLASS));

    let density = pairs[0].density();
    assert_eq!(density.get(0, 0), Some(0), "measured, and open");
    assert_eq!(density.get(1, 1), None, "never measured");
}

#[test]
fn unclassified_returns_supply_a_minimum_ground_fallback() {
    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(
        &mut pairs,
        &[point(0.5, 1.5, 112.0, false), point(0.5, 1.5, 100.0, false)],
    );

    assert_eq!(pairs[0].obstruction().get(0, 0), Some(12.0));
}

#[test]
fn classified_ground_discards_earlier_unclassified_candidates() {
    let mut pairs = vec![SurfacePair::new((0.0, 2.0, 0.0, 2.0), 1.0)];
    ingest_into_tiles(&mut pairs, &[point(1.5, 1.5, 90.0, false)]);
    ingest_into_tiles(&mut pairs, &[point(0.5, 1.5, 100.0, true)]);

    assert_eq!(pairs[0].dtm.get(1, 0), NODATA);
    assert_eq!(pairs[0].dtm.get(0, 0), 100.0);
}
