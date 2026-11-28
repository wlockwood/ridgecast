//! Dissolve the RF grid into polygon rings for the browser export.

use std::collections::{BTreeMap, HashMap};

use crate::app::coverage_visual::CoverageVisualStyle;
use crate::coverage_bands::signal_band;
use crate::engine::site_finder::{GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG, latlon_to_hex_global};
use crate::export_job::ExportControl;
use crate::jobs::HexCell;

use super::{MAX_JSON_BYTES, coordinates};

type Hex = (i64, i64);
type Vertex = [i64; 2];
type Ring = Vec<Vertex>;
type Polygon = Vec<Vec<[f64; 2]>>;
const TERRAIN_UNAVAILABLE: &str = "Terrain unavailable";

fn neighbors((q, r): Hex) -> [Hex; 6] {
    [
        (q + 1, r),
        (q, r + 1),
        (q - 1, r + 1),
        (q - 1, r),
        (q, r - 1),
        (q + 1, r - 1),
    ]
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub(super) struct Class {
    pub(super) label: &'static str,
    pub(super) rgba: (u8, u8, u8, u8),
}

pub(super) struct Area {
    pub(super) class: Class,
    pub(super) polygons: Vec<Polygon>,
}

pub(super) struct Sample {
    center: (f64, f64),
    class: Class,
}

pub(super) fn samples(
    cells: &[HexCell],
    style: CoverageVisualStyle,
    control: &ExportControl,
) -> Result<Vec<Sample>, String> {
    let mut samples = Vec::new();
    for cell in cells {
        control.check()?;
        let rgba = cell.color_rgba;
        if rgba.3 == 0 || cell.polygon.len() < 3 {
            continue;
        }
        let center = cell.center();
        if coordinates(center.0, center.1).is_none() {
            return Err("Coverage contains a cell with invalid coordinates.".into());
        }
        let class = if cell.unavailable_offline {
            Class {
                label: TERRAIN_UNAVAILABLE,
                rgba,
            }
        } else if let Some(scale) = style.color_scale {
            let band = signal_band(cell.snr_db, scale.good, scale.fair, scale.marginal);
            let (r, g, b) = band.rgb();
            Class {
                label: band.label(),
                rgba: (r, g, b, rgba.3),
            }
        } else {
            Class {
                label: "RF coverage",
                rgba,
            }
        };
        samples.push(Sample { center, class });
    }
    Ok(samples)
}

pub(super) struct Grid {
    cells: HashMap<Hex, Class>,
    pub(super) radius_m: f64,
}

impl Grid {
    pub(super) fn new(
        samples: &[Sample],
        native_radius_m: f64,
        scale: f64,
        control: &ExportControl,
    ) -> Result<Self, String> {
        let radius_m = native_radius_m * scale;
        if !radius_m.is_finite() || radius_m <= 0.0 {
            return Err("The completed coverage grid has an invalid cell size.".into());
        }
        let cells = overview_grid(samples, radius_m, scale, control)?;
        Ok(Self { cells, radius_m })
    }
    pub(super) fn areas(&self, control: &ExportControl) -> Result<Option<Vec<Area>>, String> {
        let Some(boundaries) = boundaries(&self.cells, control)? else {
            return Ok(None);
        };
        boundaries
            .into_iter()
            .map(|(class, edges)| {
                Ok(Area {
                    class,
                    polygons: polygons(edges, self.radius_m, control)?,
                })
            })
            .collect::<Result<_, String>>()
            .map(Some)
    }
}

fn overview_grid(
    samples: &[Sample],
    radius_m: f64,
    scale: f64,
    control: &ExportControl,
) -> Result<HashMap<Hex, Class>, String> {
    let hex = |sample: &Sample| {
        let (lat, lon) = sample.center;
        let (q, r) = latlon_to_hex_global(lat, lon, radius_m);
        (i64::from(q), i64::from(r))
    };
    if scale == 1.0 {
        let mut cells = HashMap::with_capacity(samples.len());
        for sample in samples {
            control.check()?;
            cells.insert(hex(sample), sample.class);
        }
        return Ok(cells);
    }

    let mut votes = HashMap::new();
    for sample in samples {
        control.check()?;
        *votes.entry((hex(sample), sample.class)).or_insert(0_u32) += 1;
    }
    let mut bins = HashMap::new();
    for ((cell, class), count) in votes {
        control.check()?;
        let (total, winner) = bins.entry(cell).or_insert((0, (0, class)));
        *total += count;
        *winner = (*winner).max((count, class));
    }
    // The coarse hex has scale² times the area of an input hex. Only paint
    // bins that have enough input cells to cover at least half that area.
    let minimum = (scale * scale / 2.0).ceil() as u32;
    Ok(bins
        .into_iter()
        .filter_map(|(cell, (total, (_, class)))| (total >= minimum).then_some((cell, class)))
        .collect())
}

type Boundaries = BTreeMap<Class, BTreeMap<Vertex, Vertex>>;

fn boundaries(
    cells: &HashMap<Hex, Class>,
    control: &ExportControl,
) -> Result<Option<Boundaries>, String> {
    // Each edge contributes at least one coordinate pair and comma in JSON.
    const MAX_EDGES: usize = MAX_JSON_BYTES / 6;
    let mut boundaries = Boundaries::new();
    let mut total_edges = 0;
    for (&(q, r), &class) in cells {
        control.check()?;
        // Integer corners make adjacent cells share exactly the same vertices.
        // In this lattice, x units are sqrt(3)*radius/2 and y units are radius/2.
        let (x, y) = (2 * q + r, 3 * r);
        let corners = [
            [x + 1, y - 1],
            [x + 1, y + 1],
            [x, y + 2],
            [x - 1, y + 1],
            [x - 1, y - 1],
            [x, y - 2],
        ];
        for (edge, neighbor) in neighbors((q, r)).into_iter().enumerate() {
            if cells.get(&neighbor) == Some(&class) {
                continue;
            }
            total_edges += 1;
            if total_edges > MAX_EDGES {
                return Ok(None);
            }
            boundaries
                .entry(class)
                .or_default()
                .insert(corners[edge], corners[(edge + 1) % 6]);
        }
    }
    Ok(Some(boundaries))
}

fn polygons(
    mut edges: BTreeMap<Vertex, Vertex>,
    radius_m: f64,
    control: &ExportControl,
) -> Result<Vec<Polygon>, String> {
    let mut exteriors: Vec<(i128, Ring, Vec<Ring>)> = Vec::new();
    let mut holes = Vec::new();
    while let Some((&start, _)) = edges.first_key_value() {
        control.check()?;
        let mut ring = vec![start];
        let mut cursor = start;
        loop {
            cursor = edges
                .remove(&cursor)
                .ok_or("Coverage has an open polygon boundary.")?;
            ring.push(cursor);
            if cursor == start {
                break;
            }
        }
        let area = ring
            .windows(2)
            .map(|pair| {
                let [[x1, y1], [x2, y2]] = [pair[0], pair[1]].map(|p| p.map(i128::from));
                x1 * y2 - y1 * x2
            })
            .sum::<i128>();
        if area > 0 {
            exteriors.push((area, ring, Vec::new()));
        } else {
            holes.push(ring);
        }
    }
    // A ring can surround islands of the same class. Attach each hole to the
    // innermost containing exterior instead of flattening it into coverage.
    exteriors.sort_by_key(|(area, _, _)| *area);
    for hole in holes {
        control.check()?;
        let (_, _, holes) = exteriors
            .iter_mut()
            .find(|(_, ring, _)| contains(ring, hole[0]))
            .ok_or("Coverage has a hole outside its polygon boundary.")?;
        holes.push(hole);
    }
    exteriors
        .into_iter()
        .map(|(_, exterior, holes)| {
            std::iter::once(exterior)
                .chain(holes)
                .map(|ring| {
                    ring.into_iter()
                        .map(|[x, y]| {
                            let lat = y as f64 * radius_m / (2.0 * GRID_LAT_M_PER_DEG);
                            let lon =
                                x as f64 * radius_m * 3.0_f64.sqrt() / (2.0 * GRID_LON_M_PER_DEG);
                            coordinates(lat, lon).ok_or_else(|| {
                                "Coverage reaches outside the supported map coordinates.".into()
                            })
                        })
                        .collect()
                })
                .collect()
        })
        .collect()
}

fn contains(ring: &[Vertex], [x, y]: Vertex) -> bool {
    let mut inside = false;
    for pair in ring.windows(2) {
        let ([x1, y1], [x2, y2]) = (pair[0], pair[1]);
        if (y1 > y) != (y2 > y) {
            let crossing = x1 as f64 + (y - y1) as f64 * (x2 - x1) as f64 / (y2 - y1) as f64;
            inside ^= (x as f64) < crossing;
        }
    }
    inside
}
