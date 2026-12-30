//! A bounded grid shared by sampling and assembling an interactive preview.

use crate::engine::site_finder::{GRID_LAT_M_PER_DEG, GRID_LON_M_PER_DEG, hex_to_latlon_global};
use crate::engine::terrain::RasterBounds;

/// Hex cell centers covering a viewport. `resolution_m` may be coarser than requested, and
/// `cells` holds `(q, r, lat, lon)` in the global hex grid; empty for degenerate bounds.
pub(super) struct PreviewGrid {
    pub resolution_m: f64,
    pub cells: Vec<(i32, i32, f64, f64)>,
}

impl PreviewGrid {
    /// Coarsens the spacing (floor 10 m) until the visited cells fit `max_cells`, so the
    /// work stays bounded however fine the request or large the viewport.
    pub fn new(bounds: RasterBounds, resolution_m: f64, max_cells: usize) -> Self {
        let mut resolution_m = resolution_m.max(10.0);
        let mut result = Self {
            resolution_m,
            cells: Vec::new(),
        };
        if ![bounds.west, bounds.east, bounds.south, bounds.north]
            .iter()
            .all(|v| v.is_finite())
            || bounds.west >= bounds.east
            || bounds.south >= bounds.north
            || max_cells == 0
        {
            return result;
        }
        // Enumerate rows with their own column bounds. A single axial
        // rectangle wastes quadratic work outside a tall, narrow viewport.
        // Bound both row visits and the maximum number of cells they can emit.
        let (min_r, max_r) = loop {
            let (r0, r1) = row_bounds(bounds, resolution_m);
            let rows = (i64::from(r1) - i64::from(r0) + 1).max(0) as u64;
            let columns = ((bounds.east - bounds.west) * GRID_LON_M_PER_DEG
                / (3.0_f64.sqrt() * resolution_m))
                .ceil() as u64
                + 1;
            let work = rows.saturating_mul(columns);
            if work <= max_cells as u64 {
                break (r0, r1);
            }
            resolution_m *= (work as f64 / max_cells as f64).sqrt().max(1.1);
        };
        result.resolution_m = resolution_m;
        for r in min_r..=max_r {
            let x_step = 3.0_f64.sqrt() * resolution_m;
            let min_q =
                (bounds.west * GRID_LON_M_PER_DEG / x_step - f64::from(r) / 2.0).ceil() as i32;
            let max_q =
                (bounds.east * GRID_LON_M_PER_DEG / x_step - f64::from(r) / 2.0).floor() as i32;
            for q in min_q..=max_q {
                let (lat, lon) = hex_to_latlon_global(q, r, resolution_m);
                if bounds.contains(lat, lon) {
                    result.cells.push((q, r, lat, lon));
                }
            }
        }
        result
    }
}

/// Inclusive hex row range `(min_r, max_r)` spanning the bounds' latitude extent.
fn row_bounds(bounds: RasterBounds, resolution_m: f64) -> (i32, i32) {
    let min_r = (bounds.south * GRID_LAT_M_PER_DEG / (1.5 * resolution_m)).ceil() as i32;
    let max_r = (bounds.north * GRID_LAT_M_PER_DEG / (1.5 * resolution_m)).floor() as i32;
    (min_r, max_r)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_work_is_bounded_even_for_fine_resolution_and_tall_viewports() {
        for bounds in [
            RasterBounds {
                west: -122.4,
                east: -122.3,
                south: 47.5,
                north: 47.6,
            },
            RasterBounds {
                west: -122.4,
                east: -122.399,
                south: 47.5,
                north: 47.6,
            },
            RasterBounds {
                west: 10.0,
                east: 10.1,
                south: 84.0,
                north: 84.1,
            },
        ] {
            let grid = PreviewGrid::new(bounds, 10.0, 3000);
            assert!(!grid.cells.is_empty());
            assert!(
                grid.cells.len() <= 3000,
                "{} cells exceed the preview budget",
                grid.cells.len()
            );
            assert!(
                grid.cells
                    .iter()
                    .all(|&(_, _, lat, lon)| bounds.contains(lat, lon))
            );
        }
    }

    #[test]
    fn viewport_grid_contains_every_visible_center_at_its_resolution() {
        let bounds = RasterBounds {
            west: -0.002,
            east: 0.003,
            south: -0.002,
            north: 0.003,
        };
        let grid = PreviewGrid::new(bounds, 50.0, 3000);
        let mut expected = Vec::new();
        for q in -20..=20 {
            for r in -20..=20 {
                let (lat, lon) = hex_to_latlon_global(q, r, 50.0);
                if bounds.contains(lat, lon) {
                    expected.push((q, r, lat, lon));
                }
            }
        }
        assert_eq!(grid.resolution_m, 50.0);
        let mut actual = grid.cells;
        actual.sort_by_key(|cell| (cell.0, cell.1));
        assert_eq!(actual, expected);
    }

    #[test]
    fn non_overlapping_viewport_has_no_preview_cells() {
        let bounds = RasterBounds {
            west: 2.0,
            east: 1.0,
            south: 3.0,
            north: 4.0,
        };
        assert!(PreviewGrid::new(bounds, 10.0, 3000).cells.is_empty());
    }
}
