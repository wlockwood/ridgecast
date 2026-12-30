//! Georeferenced RF texture masks and matching CPU texel ownership.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::coverage_bands::CoverageColorScale;
use crate::jobs::{CoverageMergeMode, CoverageMode, HexCell};

use super::render::SceneTexture;
use super::terrain::TileKey;

const NO_CELL: u32 = u32::MAX;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RfDisplayId {
    pub document: u64,
    pub run: u64,
    pub visual: u64,
}

#[derive(Clone, Copy)]
pub(crate) struct RfDisplayStyle {
    pub thresholds: (f64, f64, CoverageMergeMode),
    pub mode: CoverageMode,
    pub colors: CoverageColorScale,
    pub fade_color_fill: bool,
    pub grid_resolution_m: f64,
}

pub(crate) struct RfDisplaySnapshot {
    pub id: RfDisplayId,
    pub cells: Arc<Vec<HexCell>>,
    pub solved_margins: Vec<f64>,
    pub style: RfDisplayStyle,
}

pub(crate) fn has_drawable_fill(cell: &HexCell) -> bool {
    cell.color_rgba.3 != 0
        && cell.polygon.len() >= 3
        && cell
            .polygon
            .iter()
            .all(|(lat, lon)| lat.is_finite() && lon.is_finite())
}

#[derive(Clone)]
pub(crate) enum CoverageTile {
    Empty(usize),
    Mask(CoverageMask),
}

impl CoverageTile {
    pub(crate) fn side(&self) -> usize {
        match self {
            Self::Empty(side) => *side,
            Self::Mask(mask) => mask.texture.size[0] as usize,
        }
    }
}
#[derive(Clone)]
pub(crate) struct CoverageMask {
    pub texture: Arc<SceneTexture>,
    ordinals: Arc<[u32]>,
}

impl CoverageMask {
    pub(crate) fn ordinal(&self, uv: [f64; 2]) -> Option<usize> {
        if !uv.iter().all(|axis| axis.is_finite()) {
            return None;
        }
        let side = self.texture.size[0] as usize;
        let [x, y] = uv.map(|axis| (axis * side as f64).floor() as usize);
        let ordinal = self.ordinals[y.min(side - 1) * side + x.min(side - 1)];
        (ordinal != NO_CELL).then_some(ordinal as usize)
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    min: [f64; 2],
    max: [f64; 2],
}

impl Bounds {
    fn point([x, y]: [f64; 2]) -> Self {
        Self {
            min: [x, y],
            max: [x, y],
        }
    }

    fn union(self, other: Self) -> Self {
        Self {
            min: std::array::from_fn(|axis| self.min[axis].min(other.min[axis])),
            max: std::array::from_fn(|axis| self.max[axis].max(other.max[axis])),
        }
    }

    fn intersects(self, other: Self) -> bool {
        (0..2).all(|axis| self.min[axis] < other.max[axis] && self.max[axis] > other.min[axis])
    }
}

#[derive(Clone, Copy)]
struct Entry {
    bounds: Bounds,
    ordinal: u32,
    shift: i8,
}

struct Branch {
    bounds: Bounds,
    first: usize,
    len: usize,
    children: Option<[usize; 2]>,
}

#[derive(Default)]
pub(crate) struct CoverageIndex {
    entries: Vec<Entry>,
    tree: Vec<Branch>,
    pub(crate) missing_rf: bool,
    pub(crate) owners: Vec<(String, [u8; 4])>,
}

impl CoverageIndex {
    pub(crate) fn build(cells: &[HexCell], cancel: &AtomicBool) -> Option<Self> {
        let mut entries = Vec::new();
        let mut missing_rf = false;
        let mut owners = std::collections::BTreeMap::new();
        for (ordinal, cell) in cells.iter().enumerate() {
            if ordinal.is_multiple_of(1024) && cancel.load(Ordering::Relaxed) {
                return None;
            }
            if !has_drawable_fill(cell) || ordinal >= NO_CELL as usize {
                continue;
            }
            missing_rf |= cell.unavailable_offline;
            if owners.len() < 12
                && let Some(details) = &cell.best_unit
                && let Some(owner) = details.nodes.get(details.winner_index as usize)
            {
                owners.entry(owner.id).or_insert_with(|| {
                    let label = if owner.name.trim().is_empty() {
                        owner.id.to_string()
                    } else {
                        owner.name.clone()
                    };
                    let (r, g, b, a) = cell.color_rgba;
                    (label, [r, g, b, a])
                });
            }
            let mut points = projected_points(cell);
            let Some(first) = points.next() else { continue };
            let bounds = points.fold(Bounds::point(first), |bounds, point| {
                bounds.union(Bounds::point(point))
            });
            for shift in -1..=1 {
                let [mut west, north] = bounds.min;
                let [mut east, south] = bounds.max;
                west += f64::from(shift);
                east += f64::from(shift);
                if west < 1.0 && east > 0.0 {
                    entries.push(Entry {
                        bounds: Bounds {
                            min: [west, north],
                            max: [east, south],
                        },
                        ordinal: ordinal as u32,
                        shift,
                    });
                }
            }
        }
        let mut tree = Vec::new();
        if !entries.is_empty() {
            Self::partition(&mut entries, 0, &mut tree, cancel)?;
        }
        Some(Self {
            entries,
            tree,
            missing_rf,
            owners: owners.into_values().collect(),
        })
    }

    fn partition(
        entries: &mut [Entry],
        first: usize,
        tree: &mut Vec<Branch>,
        cancel: &AtomicBool,
    ) -> Option<usize> {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let bounds = entries.iter().fold(entries[0].bounds, |bounds, entry| {
            bounds.union(entry.bounds)
        });
        let index = tree.len();
        tree.push(Branch {
            bounds,
            first,
            len: entries.len(),
            children: None,
        });
        if entries.len() > 16 {
            let axis = usize::from(bounds.max[1] - bounds.min[1] > bounds.max[0] - bounds.min[0]);
            let split = entries.len() / 2;
            let center = |entry: &Entry| entry.bounds.min[axis] + entry.bounds.max[axis];
            entries.select_nth_unstable_by(split, |a, b| center(a).total_cmp(&center(b)));
            let (left, right) = entries.split_at_mut(split);
            let left = Self::partition(left, first, tree, cancel)?;
            let right = Self::partition(right, first + split, tree, cancel)?;
            tree[index].children = Some([left, right]);
        }
        Some(index)
    }

    fn query(&self, node: usize, bounds: Bounds, candidates: &mut Vec<Entry>) {
        let Some(branch) = self
            .tree
            .get(node)
            .filter(|branch| branch.bounds.intersects(bounds))
        else {
            return;
        };
        if let Some([left, right]) = branch.children {
            self.query(left, bounds, candidates);
            self.query(right, bounds, candidates);
        } else {
            candidates.extend(
                self.entries[branch.first..branch.first + branch.len]
                    .iter()
                    .copied()
                    .filter(|entry| entry.bounds.intersects(bounds)),
            );
        }
    }

    pub(crate) fn rasterize(
        &self,
        cells: &[HexCell],
        key: TileKey,
        side: usize,
        cancel: &AtomicBool,
    ) -> Option<CoverageTile> {
        let pixel_end = |edge: f64| ((edge - 0.5).ceil() as usize).min(side);
        let scale = f64::from(1_u32 << key.zoom);
        let tile = [f64::from(key.x), f64::from(key.y)];
        let bounds = Bounds {
            min: tile.map(|axis| axis / scale),
            max: tile.map(|axis| (axis + 1.0) / scale),
        };
        let mut candidates = Vec::new();
        self.query(0, bounds, &mut candidates);
        if candidates.is_empty() {
            return Some(CoverageTile::Empty(side));
        }
        // Original draw order gives overlapping input polygons stable ownership.
        candidates.sort_unstable_by_key(|entry| (entry.ordinal, entry.shift));
        let mut rgba = vec![0u8; side * side * 4];
        let mut ordinals = vec![NO_CELL; side * side];
        let mut points = Vec::new();
        let mut intersections = Vec::new();
        let mut painted = false;
        for (i, entry) in candidates.into_iter().enumerate() {
            if i.is_multiple_of(512) && cancel.load(Ordering::Relaxed) {
                return None;
            }
            let cell = &cells[entry.ordinal as usize];
            let (r, g, b, a) = cell.color_rgba;
            points.clear();
            points.extend(projected_points(cell).map(|[x, y]| {
                [
                    ((x + f64::from(entry.shift)) * scale - tile[0]) * side as f64,
                    (y * scale - tile[1]) * side as f64,
                ]
            }));
            if points.len() < 3 || points.len() != cell.polygon.len() {
                continue;
            }
            let mut min = [f64::INFINITY; 2];
            let mut max = [f64::NEG_INFINITY; 2];
            for point in &points {
                for axis in 0..2 {
                    min[axis] = min[axis].min(point[axis]);
                    max[axis] = max[axis].max(point[axis]);
                }
            }
            // At overview scale a sub-texel cell can color the pixel, but cannot name it.
            let exact = (0..2).all(|axis| max[axis] - min[axis] >= 1.0);
            for y in pixel_end(min[1])..pixel_end(max[1]) {
                if y.is_multiple_of(64) && cancel.load(Ordering::Relaxed) {
                    return None;
                }
                let sample_y = y as f64 + 0.5;
                intersections.clear();
                for (&[ax, ay], &[bx, by]) in points.iter().zip(points.iter().cycle().skip(1)) {
                    if (ay <= sample_y && sample_y < by) || (by <= sample_y && sample_y < ay) {
                        intersections.push(ax + (bx - ax) * (sample_y - ay) / (by - ay));
                    }
                }
                intersections.sort_unstable_by(f64::total_cmp);
                for span in intersections.as_chunks::<2>().0 {
                    let start = y * side + pixel_end(span[0]);
                    let end = y * side + pixel_end(span[1]);
                    if start == end {
                        continue;
                    }
                    let pixels = &mut rgba.as_chunks_mut::<4>().0[start..end];
                    let owners = &mut ordinals[start..end];
                    // A previously touched pixel can have ambiguous hover ownership.
                    // Only fresh spans can be filled without inspecting prior IDs.
                    if pixels.iter().all(|p| p[3] == 0) {
                        owners.fill(if exact { entry.ordinal } else { NO_CELL });
                    } else {
                        for (owner, pixel) in owners.iter_mut().zip(pixels.iter()) {
                            if exact && pixel[3] == 0 {
                                *owner = entry.ordinal;
                            } else if *owner != entry.ordinal {
                                *owner = NO_CELL;
                            }
                        }
                    }
                    pixels.fill([r, g, b, a]);
                    painted = true;
                }
            }
        }
        if !painted {
            return Some(CoverageTile::Empty(side));
        }
        Some(CoverageTile::Mask(CoverageMask {
            texture: Arc::new(SceneTexture {
                levels: 1,
                size: [side as u32; 2],
                rgba: rgba.into(),
            }),
            ordinals: ordinals.into(),
        }))
    }
}

fn projected_points(cell: &HexCell) -> impl Iterator<Item = [f64; 2]> + '_ {
    let origin = cell.polygon.first().map_or(0.0, |&(_, lon)| lon);
    let base_x = (origin + 180.0).rem_euclid(360.0) / 360.0;
    cell.polygon.iter().filter_map(move |&(lat, lon)| {
        if !lat.is_finite() || !lon.is_finite() || !base_x.is_finite() {
            return None;
        }
        let x = base_x + ((lon - origin + 180.0).rem_euclid(360.0) - 180.0) / 360.0;
        let latitude = lat
            .clamp(-85.051_128_779_806_6, 85.051_128_779_806_6)
            .to_radians();
        let y = (1.0 - latitude.tan().asinh() / std::f64::consts::PI) / 2.0;
        Some([x, y.clamp(0.0, 1.0)])
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(west: f64, east: f64, north: f64, south: f64, red: u8) -> HexCell {
        HexCell {
            polygon: vec![(north, west), (north, east), (south, east), (south, west)],
            color_rgba: (red, 0, 0, 255),
            snr_db: 7.0,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    #[test]
    fn planning_bench_coverage_tile() {
        let tile = TileKey {
            zoom: 6,
            x: 11,
            y: 20,
        };
        let cells = (0..1024)
            .map(|i| {
                let x = f64::from(i % 32) / 32.;
                let y = f64::from(i / 32) / 32.;
                let a = tile.point([x, y]);
                let b = tile.point([x + 1. / 32., y + 1. / 32.]);
                cell(a.lon, b.lon, a.lat, b.lat, 42)
            })
            .collect::<Vec<_>>();
        let cancel = AtomicBool::new(false);
        let index = CoverageIndex::build(&cells, &cancel).unwrap();
        let result = crate::performance::planning_probe("coverage_tile", 2, || {
            index.rasterize(&cells, tile, 512, &cancel)
        });
        let Some(CoverageTile::Mask(mask)) = result else {
            panic!("no tile")
        };
        assert_eq!(mask.ordinal([0.01, 0.01]), Some(0));
        assert_eq!(mask.ordinal([0.99, 0.99]), Some(1023));
    }

    #[test]
    fn overview_preserves_a_cell_between_coarse_samples_and_its_hover_identity() {
        let tile = TileKey {
            zoom: 6,
            x: 11,
            y: 20,
        };
        let west = tile.point([0.5, 0.0]).lon;
        let east = tile.point([0.503, 0.0]).lon;
        let north = tile.point([0.0, 0.25]).lat;
        let south = tile.point([0.0, 0.75]).lat;
        let cells = [cell(west, east, north, south, 42)];
        let cancel = AtomicBool::new(false);
        let index = CoverageIndex::build(&cells, &cancel).unwrap();
        let Some(CoverageTile::Mask(mask)) = index.rasterize(&cells, tile, 512, &cancel) else {
            panic!("narrow coverage disappeared");
        };
        assert_eq!(mask.ordinal([0.501, 0.5]), Some(0));
        assert_eq!(mask.ordinal([0.499, 0.5]), None);
    }
    #[test]
    fn a_shared_edge_at_a_pixel_center_has_one_owner() {
        let tile = TileKey {
            zoom: 4,
            x: 2,
            y: 5,
        };
        let west = tile.point([1.0 / 128.0, 0.0]).lon;
        let edge = tile.point([2.5 / 128.0, 0.0]).lon;
        let east = tile.point([4.0 / 128.0, 0.0]).lon;
        let north = tile.point([0.0, 0.2]).lat;
        let south = tile.point([0.0, 0.3]).lat;
        let cells = [
            cell(west, edge, north, south, 12),
            cell(edge, east, north, south, 42),
        ];
        let cancel = AtomicBool::new(false);
        let index = CoverageIndex::build(&cells, &cancel).unwrap();
        let Some(CoverageTile::Mask(mask)) = index.rasterize(&cells, tile, 128, &cancel) else {
            panic!("missing mask")
        };
        assert_eq!(mask.ordinal([2.5 / 128.0, 0.25]), Some(1));
        assert_eq!(mask.ordinal([1.5 / 128.0, 0.25]), Some(0));
        assert_eq!(mask.texture.rgba[4 * (32 * 128 + 2)], 42);
    }

    #[test]
    fn wrapped_coverage_reaches_both_sides_and_does_not_span_the_world() {
        let cells = [cell(179.99, -179.99, 2.01, 1.99, 42)];
        let cancel = AtomicBool::new(false);
        let index = CoverageIndex::build(&cells, &cancel).unwrap();
        let scale = 1 << 13;
        let y = (projected_points(&cells[0]).next().unwrap()[1] * f64::from(scale)) as u32;
        for x in [0, scale as u32 - 1] {
            let key = TileKey { zoom: 13, x, y };
            assert!(matches!(
                index.rasterize(&cells, key, 128, &cancel),
                Some(CoverageTile::Mask(_))
            ));
        }
        let key = TileKey {
            zoom: 13,
            x: scale as u32 / 2,
            y,
        };
        assert!(matches!(
            index.rasterize(&cells, key, 128, &cancel),
            Some(CoverageTile::Empty(_))
        ));
    }
}
