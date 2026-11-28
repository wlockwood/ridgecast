//! Display-only ocean and lake polygons. Elevation is never a water classifier.

use crate::engine::terrain::RasterBounds;
use std::io::{Cursor, Read};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

/// One water body: closed (first == last point) lon/lat rings in degrees. Rings use the even-odd
/// rule, so inner rings are holes (islands). `bounds` is the precomputed ring extent for culling.
struct Polygon {
    bounds: RasterBounds,
    rings: Vec<Vec<[f64; 2]>>,
}

#[derive(Default)]
pub(super) struct WaterMask {
    polygons: Vec<Polygon>,
}

impl WaterMask {
    /// Called only from terrain rendering workers, including the first decode.
    pub(super) fn global() -> &'static Self {
        static MASK: OnceLock<WaterMask> = OnceLock::new();
        MASK.get_or_init(|| {
            // The mask is compiled in, so a decode failure means a broken build, which
            // `the_bundled_water_mask_decodes` catches. At run time the map just shows no water.
            Self::decode().unwrap_or_else(|error| {
                eprintln!("Could not load bundled display water mask: {error}");
                Self::default()
            })
        })
    }

    /// Parses the bundled gzip'd `RCWATER1` file: little-endian u32 counts of polygons, rings per
    /// polygon, and points per ring, then `f32` lon/lat pairs. Any malformed or out-of-range
    /// data is an `InvalidData` error rather than a panic.
    fn decode() -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        // The 32 MiB cap bounds decompressed size against a corrupt or hostile stream.
        flate2::read::GzDecoder::new(
            &include_bytes!("../../resources/water/natural-earth-water.bin.gz")[..],
        )
        .take(32 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
        let mut input = Cursor::new(bytes);
        let mut magic = [0; 8];
        input.read_exact(&mut magic)?;
        if &magic != b"RCWATER1" {
            return Err(std::io::ErrorKind::InvalidData.into());
        }
        fn count(input: &mut impl Read) -> std::io::Result<usize> {
            let mut bytes = [0; 4];
            input.read_exact(&mut bytes)?;
            Ok(u32::from_le_bytes(bytes) as usize)
        }
        let mut polygons = Vec::new();
        for _ in 0..count(&mut input)? {
            let mut rings = Vec::new();
            let mut bounds = RasterBounds {
                west: 180.0,
                east: -180.0,
                south: 90.0,
                north: -90.0,
            };
            for _ in 0..count(&mut input)? {
                let mut ring = Vec::new();
                for _ in 0..count(&mut input)? {
                    let mut bytes = [0; 4];
                    input.read_exact(&mut bytes)?;
                    let lon = f32::from_le_bytes(bytes) as f64;
                    input.read_exact(&mut bytes)?;
                    let lat = f32::from_le_bytes(bytes) as f64;
                    if !(-180.0..=180.0).contains(&lon) || !(-90.0..=90.0).contains(&lat) {
                        return Err(std::io::ErrorKind::InvalidData.into());
                    }
                    bounds.west = bounds.west.min(lon);
                    bounds.east = bounds.east.max(lon);
                    bounds.south = bounds.south.min(lat);
                    bounds.north = bounds.north.max(lat);
                    ring.push([lon, lat]);
                }
                if ring.len() < 4 || ring.first() != ring.last() {
                    return Err(std::io::ErrorKind::InvalidData.into());
                }
                rings.push(ring);
            }
            if rings.is_empty() {
                return Err(std::io::ErrorKind::InvalidData.into());
            }
            polygons.push(Polygon { bounds, rings });
        }
        Ok(Self { polygons })
    }

    /// Fractional pixel coverage, with even-odd polygon holes and unioned
    /// water bodies. Horizontal coverage is exact; four Mercator subrows
    /// antialias diagonal shores without blurring inland terrain.
    ///
    /// Returns `width * height` row-major coverage in `[0, 1]` (1 is water), all zero for a
    /// degenerate size or bounds, or `None` once `version` no longer equals `expected_version`
    /// (cancelled). Runs on terrain rendering workers.
    pub(super) fn rasterize(
        &self,
        bounds: RasterBounds,
        width: usize,
        height: usize,
        version: &AtomicUsize,
        expected_version: usize,
    ) -> Option<Vec<f32>> {
        if version.load(Ordering::Relaxed) != expected_version {
            return None;
        }
        let mut water = vec![0.0; width * height];
        if width < 2 || height < 2 || bounds.east <= bounds.west || bounds.north <= bounds.south {
            return Some(water);
        }
        let mut visible_edges = Vec::new();
        for polygon in &self.polygons {
            if version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            if polygon.bounds.east < bounds.west
                || polygon.bounds.west > bounds.east
                || polygon.bounds.north < bounds.south
                || polygon.bounds.south > bounds.north
            {
                continue;
            }
            // Reduce the coastlines to edges intersecting this tile's latitude
            // band once; retain offscreen longitude crossings to preserve parity.
            let edges: Vec<_> = polygon
                .rings
                .iter()
                .flat_map(|ring| ring.windows(2))
                .filter(|edge| {
                    edge[0][1].max(edge[1][1]) >= bounds.south
                        && edge[0][1].min(edge[1][1]) <= bounds.north
                        && edge[0][1] != edge[1][1]
                })
                .collect();
            visible_edges.push((polygon.bounds, edges));
        }
        const SUBROWS: usize = 4;
        let mut crossings = Vec::new();
        let mut spans = Vec::<[f64; 2]>::new();
        for y in 0..height {
            if y % 16 == 0 && version.load(Ordering::Relaxed) != expected_version {
                return None;
            }
            for subrow in 0..SUBROWS {
                let fraction = (y as f64 + (subrow as f64 + 0.5) / SUBROWS as f64) / height as f64;
                let lat = super::mercator_latitude(bounds, fraction);
                spans.clear();
                for (polygon_bounds, edges) in &visible_edges {
                    if lat < polygon_bounds.south || lat > polygon_bounds.north {
                        continue;
                    }
                    crossings.clear();
                    for edge in edges {
                        let [a, b] = [edge[0], edge[1]];
                        if (a[1] > lat) != (b[1] > lat) {
                            let lon = a[0] + (lat - a[1]) * (b[0] - a[0]) / (b[1] - a[1]);
                            crossings.push(lon);
                        }
                    }
                    crossings.sort_unstable_by(f64::total_cmp);
                    let pixel_x = |lon: f64| {
                        ((lon - bounds.west) / bounds.width_degrees() * width as f64)
                            .clamp(0.0, width as f64)
                    };
                    for span in crossings.as_chunks::<2>().0 {
                        let start = pixel_x(span[0]);
                        let end = pixel_x(span[1]);
                        if start < end {
                            spans.push([start, end]);
                        }
                    }
                }
                // Union before measuring coverage: overlapping ocean/lake
                // polygons must not make a half-covered pixel fully water.
                spans.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]));
                let mut covered_until = 0.0f64;
                for &[start, end] in &spans {
                    let start = start.max(covered_until);
                    if start >= end {
                        continue;
                    }
                    covered_until = end;
                    for x in start.floor() as usize..end.ceil() as usize {
                        let overlap = end.min(x as f64 + 1.0) - start.max(x as f64);
                        water[y * width + x] += (overlap / SUBROWS as f64) as f32;
                    }
                }
            }
        }
        Some(water)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn polygon_shorelines_produce_fractional_terrain_cutouts() {
        let mask = WaterMask {
            // Overlapping features must still cover only half the centre pixel.
            polygons: (0..2)
                .map(|_| Polygon {
                    bounds: RasterBounds {
                        west: 0.0,
                        east: 2.0,
                        south: -2.0,
                        north: 2.0,
                    },
                    rings: vec![vec![
                        [0.0, -2.0],
                        [2.0, -2.0],
                        [2.0, 2.0],
                        [0.0, 2.0],
                        [0.0, -2.0],
                    ]],
                })
                .collect(),
        };
        let bounds = RasterBounds {
            west: -1.0,
            east: 1.0,
            south: -1.0,
            north: 1.0,
        };
        let version = AtomicUsize::new(0);
        let polygons = mask.rasterize(bounds, 3, 3, &version, 0).unwrap();
        let water = crate::map::srtm::SrtmTiles::compute_water_mask(
            bounds,
            (3, 3),
            &polygons,
            &[],
            &version,
            0,
        )
        .unwrap();
        assert_eq!(water, vec![0.0, 0.5, 1.0, 0.0, 0.5, 1.0, 0.0, 0.5, 1.0]);
    }

    #[test]
    fn horizontal_and_diagonal_shores_antialias_vertical_pixel_coverage() {
        for (ring, expected) in [
            (
                vec![
                    [-2.0, 0.0],
                    [2.0, 0.0],
                    [2.0, 2.0],
                    [-2.0, 2.0],
                    [-2.0, 0.0],
                ],
                [1.0, 1.0, 1.0, 0.5, 0.5, 0.5, 0.0, 0.0, 0.0],
            ),
            (
                vec![[-2.0, -2.0], [2.0, -2.0], [2.0, 2.0], [-2.0, -2.0]],
                [0.0, 0.0, 0.5, 0.0, 0.5, 1.0, 0.5, 1.0, 1.0],
            ),
        ] {
            let mask = WaterMask {
                polygons: vec![Polygon {
                    bounds: RasterBounds {
                        west: -2.0,
                        east: 2.0,
                        south: -2.0,
                        north: 2.0,
                    },
                    rings: vec![ring],
                }],
            };
            let pixels = mask
                .rasterize(
                    RasterBounds {
                        west: -1.0,
                        east: 1.0,
                        south: -1.0,
                        north: 1.0,
                    },
                    3,
                    3,
                    &AtomicUsize::new(0),
                    0,
                )
                .unwrap();
            for (actual, expected) in pixels.iter().zip(expected) {
                // Mercator slightly bends a diagonal expressed in latitude.
                assert!((actual - expected).abs() < 0.0001, "{pixels:?}");
            }
        }
    }

    #[test]
    fn the_bundled_water_mask_decodes() {
        let mask = WaterMask::decode().expect("bundled water mask must decode");
        assert!(!mask.polygons.is_empty());
    }

    #[test]
    fn global_water_mask_distinguishes_lakes_and_oceans_from_low_land() {
        for (lat, lon, water) in [
            (0.0, -30.0, true),
            (43.8, -78.7, true), // Lake Ontario, above sea level.
            (31.5, 35.5, true),  // Dead Sea, below sea level.
            (41.0, 51.0, true),  // Caspian Sea.
            (0.0, 179.9, true),
            (0.0, -179.9, true),
            (52.1, 5.1, false),      // Dutch land; height cannot identify water.
            (36.24, -116.82, false), // Death Valley.
            (43.90, -78.8, false),   // Land near Lake Ontario.
        ] {
            let pixels = WaterMask::global()
                .rasterize(
                    RasterBounds {
                        west: lon - 0.001,
                        east: lon + 0.001,
                        south: lat - 0.001,
                        north: lat + 0.001,
                    },
                    3,
                    3,
                    &AtomicUsize::new(0),
                    0,
                )
                .unwrap();
            assert_eq!(
                pixels[4],
                if water { 1.0 } else { 0.0 },
                "wrong water classification at {lat}, {lon}"
            );
        }
    }

    #[test]
    fn rasterized_water_preserves_islands() {
        let mask = WaterMask {
            polygons: vec![Polygon {
                bounds: RasterBounds {
                    west: -2.0,
                    east: 2.0,
                    south: -2.0,
                    north: 2.0,
                },
                rings: vec![
                    vec![
                        [-2.0, -2.0],
                        [2.0, -2.0],
                        [2.0, 2.0],
                        [-2.0, 2.0],
                        [-2.0, -2.0],
                    ],
                    vec![
                        [-0.5, -0.5],
                        [0.5, -0.5],
                        [0.5, 0.5],
                        [-0.5, 0.5],
                        [-0.5, -0.5],
                    ],
                ],
            }],
        };
        let bounds = RasterBounds {
            west: -1.0,
            east: 1.0,
            south: -1.0,
            north: 1.0,
        };
        assert_eq!(
            mask.rasterize(bounds, 3, 3, &AtomicUsize::new(0), 0)
                .unwrap()
                .iter()
                .map(|coverage| *coverage > 0.5)
                .collect::<Vec<_>>(),
            vec![true, true, true, true, false, true, true, true, true]
        );
        assert!(
            mask.rasterize(bounds, 3, 3, &AtomicUsize::new(1), 0)
                .is_none()
        );
    }

    #[test]
    fn rasterized_water_follows_mercator_rows() {
        // In a 0°..66.51° Web Mercator tile, the middle row is ~40.98°,
        // inside this lake. Linear latitude would sample ~33.26° outside it.
        let mask = WaterMask {
            polygons: vec![Polygon {
                bounds: RasterBounds {
                    west: -2.0,
                    east: 2.0,
                    south: 40.0,
                    north: 42.0,
                },
                rings: vec![vec![
                    [-2.0, 40.0],
                    [2.0, 40.0],
                    [2.0, 42.0],
                    [-2.0, 42.0],
                    [-2.0, 40.0],
                ]],
            }],
        };
        let bounds = RasterBounds {
            west: -1.0,
            east: 1.0,
            south: 0.0,
            north: 66.51326044311186,
        };
        let pixels = mask
            .rasterize(bounds, 3, 101, &AtomicUsize::new(0), 0)
            .unwrap();
        assert_eq!(&pixels[150..153], &[1.0; 3]);
        assert_eq!(&pixels[..3], &[0.0; 3]);
        assert_eq!(&pixels[300..], &[0.0; 3]);
    }

    #[test]
    fn ocean_transparency_reaches_the_dateline_edge() {
        let ocean = WaterMask::global()
            .rasterize(
                RasterBounds {
                    west: 179.0,
                    east: 180.0,
                    south: -1.0,
                    north: 1.0,
                },
                3,
                3,
                &AtomicUsize::new(0),
                0,
            )
            .unwrap();
        assert!(
            ocean.iter().all(|water| *water == 1.0),
            "ocean transparency must reach the dateline"
        );
    }
}
