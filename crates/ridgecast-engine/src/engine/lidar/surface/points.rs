#[cfg(test)]
use super::{DECODED_POINT_HIGH_WATER, TEST_CHUNK_POINTS};
use super::{
    LocalFrame, NODATA, SurfaceBuild, SurfaceError, SurfaceErrorCode, SurfacePair, SurfaceResult,
    compiler, geometry, ingest_into_tiles, memory, native, runtime, surface_pairs_for_crops,
};
use rayon::prelude::*;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// The horizontal CRS a LiDAR source delivers coordinates in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub enum SourceCrs {
    /// EPSG:4326 — already geographic degrees.
    Wgs84,
    /// EPSG:3857 and its historical aliases. The USGS 3DEP public EPT bucket.
    WebMercator,
    /// EPSG:326xx (north) / 327xx (south).
    Utm { zone: u8, north: bool },
    /// Other supported EPSG horizontal definitions, including NAD83 State Plane feet.
    Epsg(u32),
}

pub(super) const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;

impl SourceCrs {
    /// `None` for any EPSG code outside the supported set; callers must treat that as a hard
    /// error (see the module docs), not guess a CRS.
    pub fn from_epsg(code: u32) -> Option<Self> {
        match code {
            4326 => Some(Self::Wgs84),
            // 3785 and 900913 are pre-standard aliases still present in older
            // survey metadata; they describe the same projection as 3857.
            3857 | 3785 | 900_913 | 102_100 | 102_113 => Some(Self::WebMercator),
            32_601..=32_660 => Some(Self::Utm {
                zone: (code - 32_600) as u8,
                north: true,
            }),
            32_701..=32_760 => Some(Self::Utm {
                zone: (code - 32_700) as u8,
                north: false,
            }),
            _ => super::super::remote::crs::Transform::new(code)
                .ok()
                .map(|_| Self::Epsg(code)),
        }
    }

    /// Converts one source coordinate to `(latitude, longitude)` in degrees.
    pub fn to_wgs84(self, x: f64, y: f64) -> (f64, f64) {
        match self {
            Self::Wgs84 => (y, x),
            Self::WebMercator => {
                let lon = (x / WGS84_A).to_degrees();
                let lat =
                    (2.0 * (y / WGS84_A).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
                (lat, lon)
            }
            Self::Utm { zone, north } => utm_to_wgs84(x, y, zone, north),
            Self::Epsg(code) => super::super::remote::crs::cached_to_wgs84(code, x, y)
                .map(|(lon, lat)| (lat, lon))
                .unwrap_or((f64::NAN, f64::NAN)),
        }
    }
}

/// Snyder's inverse transverse Mercator series on the WGS84 ellipsoid, which
/// stays well under a centimeter anywhere inside a UTM zone's valid extent.
///
/// Returns `(latitude, longitude)` degrees. Southern-zone northings carry the 10,000 km false
/// northing; both hemispheres carry the 500 km false easting.
fn utm_to_wgs84(easting: f64, northing: f64, zone: u8, north: bool) -> (f64, f64) {
    const K0: f64 = 0.9996;
    let e2 = WGS84_F * (2.0 - WGS84_F);
    let ep2 = e2 / (1.0 - e2);

    let x = easting - 500_000.0;
    let y = if north {
        northing
    } else {
        northing - 10_000_000.0
    };

    let m = y / K0;
    let e1 = (1.0 - (1.0 - e2).sqrt()) / (1.0 + (1.0 - e2).sqrt());
    let mu = m / (WGS84_A * (1.0 - e2 / 4.0 - 3.0 * e2 * e2 / 64.0 - 5.0 * e2.powi(3) / 256.0));
    let phi1 = mu
        + (3.0 * e1 / 2.0 - 27.0 * e1.powi(3) / 32.0) * (2.0 * mu).sin()
        + (21.0 * e1 * e1 / 16.0 - 55.0 * e1.powi(4) / 32.0) * (4.0 * mu).sin()
        + (151.0 * e1.powi(3) / 96.0) * (6.0 * mu).sin()
        + (1097.0 * e1.powi(4) / 512.0) * (8.0 * mu).sin();

    let (sin_phi1, cos_phi1) = phi1.sin_cos();
    let tan_phi1 = sin_phi1 / cos_phi1;
    let c1 = ep2 * cos_phi1 * cos_phi1;
    let t1 = tan_phi1 * tan_phi1;
    let sqrt_term = (1.0 - e2 * sin_phi1 * sin_phi1).sqrt();
    let n1 = WGS84_A / sqrt_term;
    let r1 = WGS84_A * (1.0 - e2) / sqrt_term.powi(3);
    let d = x / (n1 * K0);

    let lat = phi1
        - (n1 * tan_phi1 / r1)
            * (d * d / 2.0
                - (5.0 + 3.0 * t1 + 10.0 * c1 - 4.0 * c1 * c1 - 9.0 * ep2) * d.powi(4) / 24.0
                + (61.0 + 90.0 * t1 + 298.0 * c1 + 45.0 * t1 * t1 - 252.0 * ep2 - 3.0 * c1 * c1)
                    * d.powi(6)
                    / 720.0);
    let lon = (d - (1.0 + 2.0 * t1 + c1) * d.powi(3) / 6.0
        + (5.0 - 2.0 * c1 + 28.0 * t1 - 3.0 * c1 * c1 + 8.0 * ep2 + 24.0 * t1 * t1) * d.powi(5)
            / 120.0)
        / cos_phi1;

    let central_meridian = (zone as f64 - 1.0) * 6.0 - 180.0 + 3.0;
    (lat.to_degrees(), central_meridian + lon.to_degrees())
}

/// One accepted return: local-frame position plus its ASPRS classification.
///
/// The class is retained rather than reduced to a ground flag because two
/// products need it. A DTM is separated from a DSM by the ground class alone;
/// the diagnostic return ratio additionally distinguishes bare-surface returns
/// from other accepted returns.
#[derive(Clone, Copy)]
pub(super) struct DecodedPoint {
    pub(super) x: f64,
    pub(super) y: f64,
    pub(super) z: f64,
    pub(super) class: u8,
}

impl DecodedPoint {
    /// ASPRS class 2. A DTM is bare earth, which is exactly this.
    #[inline]
    pub(super) const fn is_ground(self) -> bool {
        self.class == GROUND_CLASS
    }

    /// A return that reached a surface nothing is standing on.
    ///
    /// Water joins ground here because a return off a lake is a return that
    /// met no clutter — counting it as canopy would make open water read as
    /// solid. It is deliberately not part of [`Self::is_ground`]: water is not
    /// bare earth and must not be binned into a terrain model.
    #[inline]
    pub(super) const fn is_bare_surface(self) -> bool {
        self.class == GROUND_CLASS || self.class == WATER_CLASS
    }
}

/// ASPRS classification for bare earth.
pub(super) const GROUND_CLASS: u8 = 2;

/// ASPRS classification for water.
pub(super) const WATER_CLASS: u8 = 9;

/// Reads points from a LAS/LAZ reader, reprojects them into the local frame,
/// and keeps those that fall inside both the requested polygon and any of
/// `crops`. EPT nodes are rectangular downloads, but the polygon prevents
/// points outside a narrow corridor from populating the displayed surface.
///
/// Both surfaces come out of a single decode. A DSM pass and a DTM pass over
/// the same acquisition would otherwise download and decompress every tile
/// twice for one link.
#[cfg(test)]
pub(super) fn decode_points(
    reader: &mut impl native::PointStream,
    frame: &LocalFrame,
    crs: SourceCrs,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
) -> SurfaceResult<Vec<DecodedPoint>> {
    let mut points = Vec::new();
    decode_point_chunks(
        reader,
        DecodeArea {
            frame,
            crs,
            rings,
            crops,
        },
        &AtomicBool::new(false),
        |chunk| {
            points
                .try_reserve(chunk.len())
                .map_err(|e| memory::too_large(e.to_string()))?;
            points.extend_from_slice(chunk);
            Ok(())
        },
    )?;
    Ok(points)
}

/// Where decoded points are kept: inside `rings` and any of `crops`, in `frame` coordinates.
/// `crs` is the source file's CRS.
pub(super) struct DecodeArea<'a> {
    pub(super) frame: &'a LocalFrame,
    pub(super) crs: SourceCrs,
    pub(super) rings: &'a [Vec<(f64, f64)>],
    pub(super) crops: &'a [(f64, f64, f64, f64)],
}

/// Streams points from `reader`, filters and reprojects them (see [`DecodeArea`]), and hands
/// them to `consume` in chunks of at most `memory::CHUNK_POINTS`. Projection
/// batches and eligible codec waves are admitted before allocation, keeping
/// decoded working storage within the memory allowance. Returns the count accepted.
///
/// Errors if the file ends short of its declared record count (a truncated download), and polls
/// cancellation every 1024 records in serial readers and at admitted codec-batch
/// boundaries for parallel LAZ. Projection and publication also poll cancellation.
/// An error from `consume` aborts the decode.
pub(super) fn decode_point_chunks(
    reader: &mut impl native::PointStream,
    area: DecodeArea<'_>,
    cancel: &AtomicBool,
    consume: impl FnMut(&[DecodedPoint]) -> SurfaceResult<()>,
) -> SurfaceResult<u64> {
    decode_point_chunks_scaled(reader, area, 1.0, cancel, consume)
}
pub(super) fn decode_point_chunks_scaled(
    reader: &mut impl native::PointStream,
    area: DecodeArea<'_>,
    vertical_scale_m: f64,
    cancel: &AtomicBool,
    mut consume: impl FnMut(&[DecodedPoint]) -> SurfaceResult<()>,
) -> SurfaceResult<u64> {
    if !vertical_scale_m.is_finite() || vertical_scale_m <= 0.0 {
        return Err(SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            "invalid LiDAR elevation scale",
        ));
    }
    let _timing = compiler::span(
        compiler::BuildStage::DecodeProject,
        0,
        reader.header().number_of_points(),
    );
    let DecodeArea {
        frame,
        crs,
        rings,
        crops,
    } = area;
    let expected = reader.header().number_of_points();
    memory::admit_bytes(reader.decode_bytes())?;
    let mut records = 0u64;
    let mut accepted = 0u64;
    let mut points = Vec::new();
    let mut input = Vec::new();
    input
        .try_reserve_exact(reader.batch_points())
        .map_err(|e| {
            memory::too_large(format!("could not allocate native projection batch: {e}"))
        })?;
    let chunk_points = memory::CHUNK_POINTS;
    #[cfg(test)]
    let chunk_points = TEST_CHUNK_POINTS.with(|size| size.get().clamp(1, chunk_points));
    points
        .try_reserve_exact(chunk_points)
        .map_err(|e| memory::too_large(format!("could not allocate native point chunk: {e}")))?;

    loop {
        reader.read_batch(&mut input, cancel)?;
        if input.is_empty() {
            break;
        }
        records += input.len() as u64;
        let task = crate::engine::download_tracker::current_task_cancellation();
        let mut project = || {
            input
                .par_iter_mut()
                .enumerate()
                .try_for_each(|(index, point)| {
                    if index.is_multiple_of(1024)
                        && (cancel.load(Ordering::Relaxed)
                            || task
                                .as_ref()
                                .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1))
                    {
                        return Err(SurfaceError::canceled());
                    }

                    // Withheld returns are unusable independently of their classification.
                    // Noise classes 7/18 are likewise neither terrain nor clutter. Reject
                    // invalid source values before projection and before any surface or
                    // diagnostic tally can see them; elevations are ultimately stored as f32.
                    // The numeric missing marker has no observed-value representation,
                    // including finite f64 elevations that round to it during storage.
                    let class = point.class;
                    let z = point.z * vertical_scale_m;
                    let raster_z = z as f32;
                    if !point.usable
                        || class == 7
                        || class == 18
                        || !point.x.is_finite()
                        || !point.y.is_finite()
                        || !raster_z.is_finite()
                        || raster_z == NODATA
                    {
                        point.usable = false;
                        return Ok(());
                    }

                    let (lat, lon) = crs.to_wgs84(point.x, point.y);
                    // In addition to rejecting failed inverse projections, bounding degrees
                    // keeps malformed longitudes out of LocalFrame's iterative wrapping.
                    // A finite Mercator northing cannot reach either pole.
                    // Extreme values can nevertheless round/overflow to +/-90.
                    if !(-90.0..=90.0).contains(&lat)
                        || !(-180.0..=180.0).contains(&lon)
                        || (crs == SourceCrs::WebMercator && lat.abs() == 90.0)
                    {
                        point.usable = false;
                        return Ok(());
                    }
                    let (x, y) = frame.forward(lat, lon);
                    // Rectangle test before the costlier ring test.
                    if !crops.iter().any(|&(min_x, max_x, min_y, max_y)| {
                        x >= min_x && x <= max_x && y >= min_y && y <= max_y
                    }) {
                        point.usable = false;
                        return Ok(());
                    }
                    if !rings
                        .iter()
                        .any(|ring| geometry::point_in_ring(ring, (x, y)))
                    {
                        point.usable = false;
                        return Ok(());
                    }
                    point.x = x;
                    point.y = y;
                    point.z = z;
                    Ok(())
                })
        };
        if runtime::in_cpu_pool() {
            project()?;
        } else {
            runtime::install(cancel, project)?;
        }
        // Publish on the owning worker in original source order, preserving
        // exact accepted-point chunk boundaries regardless of codec batch size.
        for point in input.iter().filter(|point| point.usable) {
            points.push(DecodedPoint {
                x: point.x,
                y: point.y,
                z: point.z,
                class: point.class,
            });
            #[cfg(test)]
            DECODED_POINT_HIGH_WATER.with(|mark| mark.set(mark.get().max(points.len())));
            accepted += 1;
            if points.len() == chunk_points {
                consume(&points)?;
                points.clear();
                if cancel.load(Ordering::Relaxed)
                    || !crate::engine::download_tracker::current_task_active()
                {
                    return Err(SurfaceError::canceled());
                }
            }
        }
    }

    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    if records != expected {
        return Err(SurfaceError::new(
            SurfaceErrorCode::PdalFailed,
            format!("truncated LiDAR node: read {records} of {expected} declared records"),
        ));
    }
    consume(&points)?;
    Ok(accepted)
}

/// Infers a local file's CRS from the extent declared in its LAS header.
///
/// Only geographic degrees are safely recognizable this way. A projected file
/// is rejected rather than guessed at, because guessing wrong silently places
/// every point outside the crop.
fn infer_crs(header: &las::Header, path: &Path) -> SurfaceResult<SourceCrs> {
    let bounds = header.bounds();
    if bounds.min.x.abs() <= 180.0
        && bounds.max.x.abs() <= 180.0
        && bounds.min.y.abs() <= 90.0
        && bounds.max.y.abs() <= 90.0
    {
        return Ok(SourceCrs::Wgs84);
    }
    Err(SurfaceError::new(
        SurfaceErrorCode::PdalFailed,
        format!(
            "{} is in a projected CRS this build cannot identify from its header \
             (extent {:.1},{:.1} to {:.1},{:.1}); supply the EPSG code explicitly",
            path.display(),
            bounds.min.x,
            bounds.min.y,
            bounds.max.x,
            bounds.max.y
        ),
    ))
}

/// Processes a local `.las` or `.laz` file into one DSM/DTM pair per crop.
///
/// `crs` may be `None` for a file whose CRS should be inferred from its header.
pub fn extract_surfaces_from_laz(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)], // each (min_x, max_x, min_y, max_y)
) -> SurfaceResult<Vec<SurfacePair>> {
    build_surfaces_from_laz(
        laz_path,
        frame,
        crs,
        resolution_m,
        rings,
        crops,
        &AtomicBool::new(false),
    )
    .map(|build| build.pairs)
}

/// [`extract_surfaces_from_laz`] with cancellation and the build report. Reserves build
/// memory, runs the decode inside the runtime install, then finishes (gap-fills) the pairs.
/// Blocking; worker threads only.
pub fn build_surfaces_from_laz(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    runtime::with_build_reservation(cancel, || {
        let build = runtime::install(cancel, || {
            build_surfaces_from_laz_inner(laz_path, frame, crs, resolution_m, rings, crops, cancel)
        })?;
        runtime::finish_build(build, cancel)
    })
}

fn build_surfaces_from_laz_inner(
    laz_path: &Path,
    frame: &LocalFrame,
    crs: Option<SourceCrs>,
    resolution_m: f64,
    rings: &[Vec<(f64, f64)>],
    crops: &[(f64, f64, f64, f64)],
    cancel: &AtomicBool,
) -> SurfaceResult<SurfaceBuild> {
    geometry::validate_extraction(frame, rings, crops, resolution_m)?;
    if matches!(crs, Some(SourceCrs::Utm {zone,..}) if !(1..=60).contains(&zone)) {
        return Err(geometry::invalid_geometry("invalid UTM zone"));
    }
    if let Some(SourceCrs::Epsg(code)) = crs {
        super::super::remote::crs::Transform::new(code)?;
    }
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    let working = memory::WorkingSet::for_crops(crops, resolution_m)?.admit()?;
    let file = {
        let _read = compiler::span(compiler::BuildStage::Read, 0, 1);
        native::snapshot(laz_path, cancel)?
    };
    // Snapshot copying has ended before planes/native buffers coexist. The
    // reader's bounded I/O buffer is included in the native phase allowance.
    let mut reader = memory::with_available(
        memory::available().saturating_sub(working.persistent),
        || {
            native::reader_cancellable(
                std::io::BufReader::with_capacity(memory::ENCODED_IO_BYTES as usize, file),
                cancel,
            )
        },
    )?;
    let crs = match crs {
        Some(crs) => crs,
        None => infer_crs(reader.header(), laz_path)?,
    };

    let mut pairs = surface_pairs_for_crops(crops, resolution_m)?;
    let accepted = decode_point_chunks(
        &mut reader,
        DecodeArea {
            frame,
            crs,
            rings,
            crops,
        },
        cancel,
        |chunk| {
            ingest_into_tiles(&mut pairs, chunk);
            Ok(())
        },
    )?;
    drop(reader);
    let report = super::super::report::SurfaceBuildReport {
        selected_nodes: 1,
        decoded_nodes: 1,
        empty_nodes: u64::from(accepted == 0),
        accepted_points: accepted,
        ..Default::default()
    };
    if cancel.load(Ordering::Relaxed) || !crate::engine::download_tracker::current_task_active() {
        return Err(SurfaceError::canceled());
    }
    Ok(SurfaceBuild { pairs, report })
}
