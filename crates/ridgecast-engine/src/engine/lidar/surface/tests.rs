use super::points::{GROUND_CLASS, WATER_CLASS, WGS84_A};
use super::*;

mod ept_sources;
mod ground_support;
mod native_points;
mod rasters;

fn native_las_returns(points: &[las::Point]) -> Vec<u8> {
    native_returns(points, false)
}
fn native_returns(points: &[las::Point], compressed: bool) -> Vec<u8> {
    let mut builder = las::Builder::from((1, 4));
    builder.point_format = las::point::Format::new(6).expect("LAS 1.4 point format");
    builder.point_format.is_compressed = compressed;
    let mut writer = las::Writer::new(
        std::io::Cursor::new(Vec::new()),
        builder.into_header().expect("LAS header"),
    )
    .expect("LAS writer");
    for point in points {
        writer.write_point(point.clone()).expect("LAS return");
    }
    writer.into_inner().expect("finished LAS").into_inner()
}

fn native_return(z: f64, class: u8) -> las::Point {
    las::Point {
        x: 0.5,
        y: 7.5,
        z,
        classification: las::point::Classification::new(class).expect("LAS classification"),
        gps_time: Some(0.0),
        return_number: 1,
        number_of_returns: 1,
        ..las::Point::default()
    }
}

fn ingest_native_las(pairs: &mut [SurfacePair], bytes: Vec<u8>, crs: SourceCrs) {
    let mut reader = Reader::new(std::io::Cursor::new(bytes)).expect("native LAS reader");
    let points = decode_points(
        &mut reader,
        &LocalFrame::centered(0.0, 0.0),
        crs,
        &[vec![(0.0, 8.0), (8.0, 8.0), (8.0, 0.0), (0.0, 0.0)]],
        &[(0.0, 8.0, 0.0, 8.0)],
    )
    .expect("decode native LAS returns");
    ingest_into_tiles(pairs, &points);
}

fn malformed_native_las(axis: usize, scale: f64, offset: f64, coordinate: i32) -> Vec<u8> {
    let mut header = las::raw::Header {
        number_of_point_records: 1,
        number_of_points_by_return: [1, 0, 0, 0, 0],
        x_scale_factor: 1.0,
        y_scale_factor: 1.0,
        z_scale_factor: 1.0,
        x_offset: 0.5,
        y_offset: 7.5,
        ..las::raw::Header::default()
    };
    let mut point = las::raw::Point {
        flags: las::raw::point::Flags::TwoByte(9, 2),
        ..las::raw::Point::default()
    };
    match axis {
        0 => {
            header.x_scale_factor = scale;
            header.x_offset = offset;
            point.x = coordinate;
        }
        1 => {
            header.y_scale_factor = scale;
            header.y_offset = offset;
            point.y = coordinate;
        }
        2 => {
            header.z_scale_factor = scale;
            header.z_offset = offset;
            point.z = coordinate;
        }
        _ => panic!("fixture axis"),
    }
    let mut bytes = Vec::new();
    header.write_to(&mut bytes).expect("raw LAS header");
    point
        .write_to(&mut bytes, &las::point::Format::new(0).expect("format 0"))
        .expect("raw LAS point");
    bytes
}

// Keep this regression at its original path for its subprocess test selector.
#[test]
fn native_las_invalid_horizontal_coordinates_cannot_hang_or_populate_a_crop() {
    const CHILD_ENV: &str = "RIDGECAST_TEST_INVALID_LAS_COORDINATES";
    if std::env::var_os(CHILD_ENV).is_none() {
        // Malformed longitudes used to hang in iterative wrapping. Keep
        // the regression bounded even if that failure is reintroduced.
        let mut child = std::process::Command::new(std::env::current_exe().expect("test binary"))
            .args([
                "--exact",
                "engine::lidar::surface::tests::native_las_invalid_horizontal_coordinates_cannot_hang_or_populate_a_crop",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .spawn()
            .expect("coordinate regression subprocess");
        let started = std::time::Instant::now();
        loop {
            if let Some(status) = child.try_wait().expect("coordinate subprocess status") {
                assert!(status.success(), "invalid coordinate regression failed");
                return;
            }
            if started.elapsed() > std::time::Duration::from_secs(10) {
                child.kill().expect("terminate hung coordinate regression");
                child.wait().expect("reap coordinate regression");
                panic!("invalid LAS coordinates must not hang reconstruction");
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    for (crs, axis, value) in [
        (SourceCrs::Wgs84, 0, 1e300),
        (SourceCrs::Wgs84, 0, 360.0),
        (SourceCrs::Wgs84, 1, 360.0),
        (SourceCrs::WebMercator, 0, 1e300),
        (
            SourceCrs::Utm {
                zone: 31,
                north: true,
            },
            0,
            1e300,
        ),
        (
            SourceCrs::Utm {
                zone: 31,
                north: true,
            },
            1,
            1e300,
        ),
    ] {
        let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
        ingest_native_las(&mut pairs, malformed_native_las(axis, 1.0, value, 0), crs);
        assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
        ingest_native_las(
            &mut pairs,
            native_las_returns(&[native_return(0.0, GROUND_CLASS), native_return(6.0, 6)]),
            SourceCrs::WebMercator,
        );
        assert_eq!(pairs[0].obstruction().get(0, 0), Some(6.0));
        assert_eq!(pairs[0].density().get(0, 0), Some(50));
    }
    for axis in 0..2 {
        for (scale, offset, coordinate) in [
            (1.0, f64::NAN, 0),
            (1.0, f64::INFINITY, 0),
            (1.0, f64::NEG_INFINITY, 0),
            (f64::MAX, 0.0, 2),
        ] {
            let mut pairs = vec![SurfacePair::new((0.0, 8.0, 0.0, 8.0), 1.0)];
            ingest_native_las(
                &mut pairs,
                malformed_native_las(axis, scale, offset, coordinate),
                SourceCrs::WebMercator,
            );
            assert!(pairs[0].occupancy.total.iter().all(|count| *count == 0));
        }
    }
}

/// One decoded return for the ingest tests. `ground` picks the ASPRS class
/// so a test states whether the return reached bare earth, not what number
/// that class happens to be.
fn point(x: f64, y: f64, z: f64, ground: bool) -> DecodedPoint {
    DecodedPoint {
        x,
        y,
        z,
        class: if ground { GROUND_CLASS } else { 1 },
    }
}

/// One decoded return with an explicit ASPRS class, for the density tests.
fn classified(x: f64, y: f64, z: f64, class: u8) -> DecodedPoint {
    DecodedPoint { x, y, z, class }
}

/// Repeats a return `count` times, which is how a density is built up.
fn returns(count: usize, x: f64, y: f64, z: f64, class: u8) -> Vec<DecodedPoint> {
    vec![classified(x, y, z, class); count]
}
