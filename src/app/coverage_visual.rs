//! Spatial display smoothing, applied to a snapshot on the coverage worker.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::coverage_bands::CoverageColorScale;
use crate::jobs::{CoverageMergeMode, HexCell};

/// Parameters for [`blur_coverage_hexes`]. `radius` is in hex steps; `resolution_m` is the grid
/// the cells were evaluated on (it can differ from the requested one if the worker coarsened it).
pub(super) struct CoverageBlur {
    pub radius: usize,
    pub resolution_m: f64,
    /// `Some` recolors from the averaged margin; `None` averages the cells' RGB (categorical fills).
    pub color_scale: Option<CoverageColorScale>,
}

/// The style belongs to a run's cells, not to the current controls: users can
/// change the controls while replacement coverage is still being calculated.
#[derive(Clone, Copy)]
pub(crate) struct CoverageVisualStyle {
    pub resolution_m: f64,
    pub color_scale: Option<CoverageColorScale>,
}

impl CoverageVisualStyle {
    /// Adopts the worker's effective grid resolution. `None` (e.g. progress-only messages) and
    /// non-finite or non-positive values are ignored so a bad update can't break hex lookup.
    pub fn apply_grid_resolution(&mut self, resolution_m: Option<f64>) {
        if let Some(resolution_m) = resolution_m
            && resolution_m.is_finite()
            && resolution_m > 0.0
        {
            self.resolution_m = resolution_m;
        }
    }

    /// Captures the style from the run itself, so later control changes don't recolor its cells.
    pub fn from_run(run: &crate::coverage_run::CoverageRun) -> Self {
        let fade_colors = uses_fade_colors(run.merge_mode, run.nodes.len());
        Self {
            resolution_m: run.hex_resolution_m,
            color_scale: fade_colors.then_some(CoverageColorScale {
                good: run.snr_good,
                fair: run.snr_fair,
                marginal: run.snr_marginal,
                smooth: run.smooth_coverage_colors,
            }),
        }
    }
}

/// Smoothing options for [`process_coverage_hexes`]; `1` and `0` disable cluster filtering and
/// blur respectively.
pub(super) struct CoverageVisualSettings {
    pub min_cluster_size: usize,
    pub blur_radius: usize,
    pub style: CoverageVisualStyle,
}

/// Returns visible coverage with small clusters removed, then blurred.
///
/// Runs on the coverage worker, never the UI thread. Only cells with a visible fill count
/// toward edge-connected clusters or contribute to blur. `unavailable_offline` cells skip both
/// steps and are appended last, unchanged.
#[cfg(test)]
pub(super) fn process_coverage_hexes(
    hexes: &[HexCell],
    settings: CoverageVisualSettings,
) -> Vec<HexCell> {
    process_coverage_hexes_cancellable(hexes, settings, &AtomicBool::new(false))
        .expect("an unset cancel flag never cancels")
}

/// How many cells a smoothing loop handles between looks at the cancel flag.
const CANCEL_CHECK_INTERVAL: usize = 2048;

/// [`process_coverage_hexes`] that gives up with `None` once `cancel` is set, so a superseded
/// smoothing pass (blur radius up to 20 visits over a thousand neighbors per cell) stops
/// instead of running to completion for a result nobody will read.
pub(super) fn process_coverage_hexes_cancellable(
    hexes: &[HexCell],
    settings: CoverageVisualSettings,
    cancel: &AtomicBool,
) -> Option<Vec<HexCell>> {
    let min_cluster = settings.min_cluster_size;
    let blur_radius = settings.blur_radius;
    let style = settings.style;
    let cov_res = style.resolution_m;
    let (mut unavailable, mut processed): (Vec<_>, Vec<_>) = hexes
        .iter()
        .filter(|cell| cell.unavailable_offline || cell.color_rgba.3 > 0)
        .cloned()
        .partition(|cell| cell.unavailable_offline);

    if min_cluster > 1 || blur_radius > 0 {
        let mut hex_map = std::collections::HashMap::new();
        for (i, hex) in processed.iter().enumerate() {
            let (lat, lon) = hex.center();
            let (q, r) = crate::engine::site_finder::latlon_to_hex_global(lat, lon, cov_res);
            hex_map.insert((q, r), i);
        }

        // Minimum cluster size
        if min_cluster > 1 {
            let mut visited = vec![false; processed.len()];
            let mut to_keep = vec![false; processed.len()];

            for i in 0..processed.len() {
                if i % CANCEL_CHECK_INTERVAL == 0 && cancel.load(Ordering::Relaxed) {
                    return None;
                }
                if visited[i] {
                    continue;
                }
                let mut cluster = Vec::new();
                let mut queue = vec![i];
                visited[i] = true;

                while let Some(curr) = queue.pop() {
                    cluster.push(curr);
                    let (lat, lon) = processed[curr].center();
                    let (q, r) =
                        crate::engine::site_finder::latlon_to_hex_global(lat, lon, cov_res);

                    let neighbors = [
                        (q + 1, r),
                        (q + 1, r - 1),
                        (q, r - 1),
                        (q - 1, r),
                        (q - 1, r + 1),
                        (q, r + 1),
                    ];
                    for n in &neighbors {
                        if let Some(&ni) = hex_map.get(n)
                            && !visited[ni]
                        {
                            visited[ni] = true;
                            queue.push(ni);
                        }
                    }
                }

                if cluster.len() >= min_cluster {
                    for idx in cluster {
                        to_keep[idx] = true;
                    }
                }
            }

            let mut filtered = Vec::new();
            let mut new_hex_map = std::collections::HashMap::new();
            for (i, keep) in to_keep.iter().enumerate() {
                if *keep {
                    let (lat, lon) = processed[i].center();
                    let (q, r) =
                        crate::engine::site_finder::latlon_to_hex_global(lat, lon, cov_res);
                    new_hex_map.insert((q, r), filtered.len());
                    filtered.push(processed[i].clone());
                }
            }
            processed = filtered;
            hex_map = new_hex_map;
        }

        // Blur
        if blur_radius > 0
            && !blur_coverage_hexes(
                &mut processed,
                &hex_map,
                CoverageBlur {
                    radius: blur_radius,
                    resolution_m: cov_res,
                    color_scale: style.color_scale,
                },
                cancel,
            )
        {
            return None;
        }
    }

    processed.append(&mut unavailable);
    Some(processed)
}

/// Whether fills come from the fade-margin color scale. Ownership and redundancy fills encode
/// categories rather than fade margins, except that with one node there is only one owner.
fn uses_fade_colors(mode: CoverageMergeMode, node_count: usize) -> bool {
    match mode {
        CoverageMergeMode::MaxFadeMargin => true,
        CoverageMergeMode::Redundancy => false,
        CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage => node_count == 1,
    }
}

/// Replaces each visible cell's margin with the mean over the hexagon of `radius` steps around it.
///
/// `hex_map` maps global axial hex coordinates to indices in `cells`; missing neighbors are
/// skipped rather than counted as zero, so edges don't fade. Every cell reads the pre-blur
/// snapshot, making the result independent of cell order.
///
/// Stops early and returns `false` once `cancel` is set; the cells are then partly blurred and
/// must be discarded.
pub(super) fn blur_coverage_hexes(
    cells: &mut [HexCell],
    hex_map: &HashMap<(i32, i32), usize>,
    settings: CoverageBlur,
    cancel: &AtomicBool,
) -> bool {
    if settings.radius == 0 {
        return true;
    }
    // Only values read by the blur belong in the snapshot; polygon and Best
    // Unit payloads stay in their original cells.
    struct BlurSample {
        hex_coord: (i32, i32),
        snr_db: f64,
        color_rgba: (u8, u8, u8, u8),
    }
    let old: Vec<_> = cells
        .iter()
        .map(|cell| {
            let (lat, lon) = cell.center();
            BlurSample {
                hex_coord: crate::engine::site_finder::latlon_to_hex_global(
                    lat,
                    lon,
                    settings.resolution_m,
                ),
                snr_db: cell.snr_db,
                color_rgba: cell.color_rgba,
            }
        })
        .collect();
    for (i, cell) in cells.iter_mut().enumerate() {
        if i % CANCEL_CHECK_INTERVAL == 0 && cancel.load(Ordering::Relaxed) {
            return false;
        }
        let mut sum_snr = 0.0;
        let mut count = 0.0;
        let mut sum_r = 0.0;
        let mut sum_g = 0.0;
        let mut sum_b = 0.0;
        let mut sum_a = 0.0;
        let (q, r) = old[i].hex_coord;
        let radius = settings.radius as i32;
        for dq in -radius..=radius {
            for dr in -radius..=radius {
                if (dq + dr).abs() <= radius
                    && let Some(&ni) = hex_map.get(&(q + dq, r + dr))
                {
                    sum_snr += old[ni].snr_db;
                    if settings.color_scale.is_none() {
                        sum_r += old[ni].color_rgba.0 as f64;
                        sum_g += old[ni].color_rgba.1 as f64;
                        sum_b += old[ni].color_rgba.2 as f64;
                    }
                    sum_a += old[ni].color_rgba.3 as f64;
                    count += 1.0;
                }
            }
        }
        if count > 0.0 {
            cell.snr_db = sum_snr / count;
            let alpha = (sum_a / count).round() as u8;
            // The displayed margin and its fill must describe the same value.
            // RGB averaging cannot preserve a nonlinear, piecewise color scale.
            cell.color_rgba = if let Some(scale) = settings.color_scale {
                scale.color_rgba(cell.snr_db, alpha)
            } else {
                (
                    (sum_r / count).round() as u8,
                    (sum_g / count).round() as u8,
                    (sum_b / count).round() as u8,
                    alpha,
                )
            };
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCALE: CoverageColorScale = CoverageColorScale {
        good: 20.0,
        fair: 10.0,
        marginal: 5.0,
        smooth: true,
    };

    fn coarse_cells(resolution_m: f64, coordinates: &[(i32, i32)]) -> Vec<HexCell> {
        let (q, r) = crate::engine::site_finder::latlon_to_hex_global(46.18, -123.82, resolution_m);
        coordinates
            .iter()
            .map(|&(dq, dr)| HexCell {
                polygon: crate::engine::site_finder::hex_cell_polygon(q + dq, r + dr, resolution_m)
                    .to_vec(),
                color_rgba: (255, 100, 0, 150),
                snr_db: 5.0,
                unavailable_offline: false,
                best_unit: None,
            })
            .collect()
    }

    #[test]
    fn effective_grid_preserves_connected_clusters_above_size_one() {
        // Connected component of four cells, one isolated cell, and one
        // unavailable cell, at a real-world grid origin far from (0, 0).
        // The worker coarsened the requested 100 m grid to 300 m.
        let mut cells = coarse_cells(300.0, &[(0, 0), (1, 0), (2, 0), (3, 0), (20, 0), (4, 0)]);
        cells[5].unavailable_offline = true;
        cells[5].color_rgba = (140, 80, 200, 180);
        let mut style = CoverageVisualStyle {
            resolution_m: 100.0,
            color_scale: Some(SCALE),
        };
        style.apply_grid_resolution(Some(300.0));
        // Progress-only messages must not replace the known result grid.
        style.apply_grid_resolution(None);
        for min_cluster_size in 1..=20 {
            let processed = process_coverage_hexes(
                &cells,
                CoverageVisualSettings {
                    min_cluster_size,
                    blur_radius: 0,
                    style,
                },
            );
            let available = processed
                .iter()
                .filter(|cell| !cell.unavailable_offline)
                .count();
            let expected = match min_cluster_size {
                1 => 5,
                2..=4 => 4,
                _ => 0,
            };
            assert_eq!(
                available, expected,
                "minimum cluster size {min_cluster_size}"
            );
            assert_eq!(processed.len(), expected + 1);
            assert_eq!(processed.last().unwrap().color_rgba, (140, 80, 200, 180));
        }
    }

    #[test]
    fn effective_grid_finds_blur_neighbors_after_cluster_filtering() {
        let mut cells = coarse_cells(300.0, &[(0, 0), (1, 0), (20, 0)]);
        cells[0].snr_db = 0.0;
        cells[0].color_rgba = (228, 63, 0, 150);
        cells[1].snr_db = 30.0;
        cells[1].color_rgba = (0, 200, 0, 150);
        let mut style = CoverageVisualStyle {
            resolution_m: 100.0,
            color_scale: Some(SCALE),
        };
        style.apply_grid_resolution(Some(300.0));
        let processed = process_coverage_hexes(
            &cells,
            CoverageVisualSettings {
                min_cluster_size: 2,
                blur_radius: 1,
                style,
            },
        );
        assert_eq!(processed.len(), 2);
        for cell in processed {
            assert_eq!(cell.snr_db, 15.0);
            assert_eq!(cell.color_rgba, (137, 201, 0, 150));
        }
    }

    #[test]
    fn invalid_grid_updates_preserve_connected_coverage() {
        let cells = coarse_cells(300.0, &[(0, 0), (1, 0)]);
        let mut style = CoverageVisualStyle {
            resolution_m: 100.0,
            color_scale: Some(SCALE),
        };
        style.apply_grid_resolution(Some(300.0));
        for update in [
            None,
            Some(0.0),
            Some(-1.0),
            Some(f64::NAN),
            Some(f64::INFINITY),
            Some(f64::NEG_INFINITY),
        ] {
            style.apply_grid_resolution(update);
            let processed = process_coverage_hexes(
                &cells,
                CoverageVisualSettings {
                    min_cluster_size: 2,
                    blur_radius: 0,
                    style,
                },
            );
            assert_eq!(processed.len(), 2, "grid update {update:?}");
        }
    }

    #[test]
    fn blur_keeps_hidden_hexes_outside_the_visible_footprint() {
        let mut cells = coarse_cells(300.0, &[(0, 0), (1, 0), (2, 0)]);
        cells[0].snr_db = 0.0;
        cells[0].color_rgba = (228, 63, 0, 150);
        for hidden in &mut cells[1..] {
            hidden.snr_db = 30.0;
            hidden.color_rgba = (0, 0, 0, 0);
        }

        for color_scale in [Some(SCALE), None] {
            for blur_radius in [1, 2, 20, 0] {
                let processed = process_coverage_hexes(
                    &cells,
                    CoverageVisualSettings {
                        min_cluster_size: 1,
                        blur_radius,
                        style: CoverageVisualStyle {
                            resolution_m: 300.0,
                            color_scale,
                        },
                    },
                );

                assert_eq!(processed.len(), 1, "blur radius {blur_radius}");
                assert_eq!(processed[0].polygon, cells[0].polygon);
                assert_eq!(processed[0].color_rgba, (228, 63, 0, 150));
                assert_eq!(processed[0].snr_db, 0.0);
            }
        }
    }

    #[test]
    fn minimum_cluster_size_counts_only_edge_connected_visible_hexes() {
        let mut cells = coarse_cells(300.0, &[(0, 0), (1, 0), (2, 0), (3, 0)]);
        cells[1].color_rgba = (0, 0, 0, 0);
        // Palette opacity can be partial and the cell still counts.
        cells[3].color_rgba.3 = 1;
        let style = CoverageVisualStyle {
            resolution_m: 300.0,
            color_scale: None,
        };

        for blur_radius in [0, 2] {
            for min_cluster_size in [2, 3] {
                let processed = process_coverage_hexes(
                    &cells,
                    CoverageVisualSettings {
                        min_cluster_size,
                        blur_radius,
                        style,
                    },
                );
                if min_cluster_size == 2 {
                    assert_eq!(processed.len(), 2);
                    assert_eq!(processed[0].polygon, cells[2].polygon);
                    assert_eq!(processed[1].polygon, cells[3].polygon);
                } else {
                    assert!(processed.is_empty());
                }
            }
        }
    }

    fn cell(q: i32, margin: f64, color: (u8, u8, u8, u8)) -> HexCell {
        HexCell {
            polygon: crate::engine::site_finder::hex_cell_polygon(q, 0, 100.0).to_vec(),
            color_rgba: color,
            snr_db: margin,
            unavailable_offline: false,
            best_unit: None,
        }
    }

    fn blur(cells: &mut [HexCell], color_scale: Option<CoverageColorScale>) {
        let hex_map = cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let (lat, lon) = cell.center();
                (
                    crate::engine::site_finder::latlon_to_hex_global(lat, lon, 100.0),
                    i,
                )
            })
            .collect();
        assert!(blur_coverage_hexes(
            cells,
            &hex_map,
            CoverageBlur {
                radius: 1,
                resolution_m: 100.0,
                color_scale,
            },
            &AtomicBool::new(false),
        ));
    }

    #[test]
    fn a_cancelled_smoothing_pass_stops_instead_of_returning_a_partial_result() {
        let cells = coarse_cells(300.0, &[(0, 0), (1, 0), (2, 0)]);
        let settings = |blur_radius, min_cluster_size| CoverageVisualSettings {
            min_cluster_size,
            blur_radius,
            style: CoverageVisualStyle {
                resolution_m: 300.0,
                color_scale: None,
            },
        };
        let cancelled = AtomicBool::new(true);
        assert!(process_coverage_hexes_cancellable(&cells, settings(3, 1), &cancelled).is_none());
        assert!(process_coverage_hexes_cancellable(&cells, settings(0, 2), &cancelled).is_none());
        // Nothing to smooth means nothing to cancel.
        assert!(process_coverage_hexes_cancellable(&cells, settings(0, 1), &cancelled).is_some());
        let live = AtomicBool::new(false);
        let done = process_coverage_hexes_cancellable(&cells, settings(1, 2), &live).unwrap();
        assert_eq!(done.len(), 3);
    }

    #[test]
    fn boundary_fill_matches_averaged_margin_on_smooth_scale() {
        // Only two neighbors exist at this boundary. Averaging their RGB
        // independently would yield (114, 132, 0), unrelated to the 15 dB fill.
        let mut cells = [
            cell(0, 0.0, (228, 63, 0, 150)),
            cell(1, 30.0, (0, 200, 0, 150)),
        ];
        blur(&mut cells, Some(SCALE));
        for cell in cells {
            assert_eq!(cell.snr_db, 15.0);
            assert_eq!(cell.color_rgba, (137, 201, 0, 150));
        }
    }

    #[test]
    fn discrete_fill_uses_band_of_averaged_margin() {
        let mut cells = [
            cell(0, 0.0, (200, 0, 0, 150)),
            cell(1, 20.0, (0, 200, 0, 150)),
        ];
        blur(
            &mut cells,
            Some(CoverageColorScale {
                smooth: false,
                ..SCALE
            }),
        );
        for cell in cells {
            assert_eq!(cell.snr_db, 10.0);
            assert_eq!(cell.color_rgba, (200, 200, 0, 150));
        }
    }

    #[test]
    fn categorical_blur_keeps_existing_color_and_opacity_averaging() {
        let mut cells = [
            cell(0, 0.0, (0, 0, 0, 50)),
            cell(1, 30.0, (20, 40, 200, 150)),
        ];
        blur(&mut cells, None);
        for cell in cells {
            assert_eq!(cell.snr_db, 15.0);
            assert_eq!(cell.color_rgba, (10, 20, 100, 100));
        }
    }

    #[test]
    fn absent_neighbors_do_not_dilute_an_isolated_cell() {
        let mut cells = [cell(0, 5.0, (255, 100, 0, 83))];
        blur(&mut cells, Some(SCALE));
        assert_eq!(cells[0].snr_db, 5.0);
        assert_eq!(cells[0].color_rgba, (255, 100, 0, 83));
    }

    #[test]
    fn fade_color_preserves_averaged_opacity() {
        let mut cells = [
            cell(0, 0.0, (228, 63, 0, 40)),
            cell(1, 30.0, (0, 200, 0, 150)),
        ];
        blur(&mut cells, Some(SCALE));
        for cell in cells {
            assert_eq!(cell.color_rgba, (137, 201, 0, 95));
        }
    }

    #[test]
    fn fade_colors_apply_only_to_margin_modes() {
        for node_count in [1, 2] {
            assert!(uses_fade_colors(
                CoverageMergeMode::MaxFadeMargin,
                node_count
            ));
            for mode in [
                CoverageMergeMode::BestUnit,
                CoverageMergeMode::UniqueCoverage,
            ] {
                assert_eq!(uses_fade_colors(mode, node_count), node_count == 1);
            }
            assert!(!uses_fade_colors(CoverageMergeMode::Redundancy, node_count));
        }
    }
}
