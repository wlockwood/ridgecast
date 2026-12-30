use super::*;
use std::collections::{HashMap, HashSet};

fn ownership_grid(cells: &[((i32, i32), crate::graph::models::NodeId)]) -> CoverageGrid {
    cells
        .iter()
        .map(|&(hex, owner)| (hex, (0.0, owner)))
        .collect()
}

fn conflicting_boundaries(
    grid: &CoverageGrid,
    colors: &HashMap<crate::graph::models::NodeId, Rgba>,
) -> usize {
    grid.iter()
        .map(|(&(q, r), (_, owner))| {
            FORWARD_HEX_NEIGHBORS
                .iter()
                .filter_map(|&(dq, dr)| grid.get(&(q + dq, r + dr)))
                .filter(|(_, neighbor)| {
                    owner != neighbor && colors.get(owner) == colors.get(neighbor)
                })
                .count()
        })
        .sum()
}

#[test]
fn best_unit_palette_uses_vivid_colors_away_from_blue_and_green() {
    for (index, &(r, g, b, alpha)) in BEST_UNIT_PALETTE.iter().enumerate() {
        let brightest = r.max(g).max(b);
        let darkest = r.min(g).min(b);
        // Warm colors are red-dominant. For violet through magenta, red must
        // be at least halfway from green to blue to keep the hue out of blue.
        let warm_or_purple = r >= g && r - g >= b.saturating_sub(r);
        assert!(
            alpha == 255 && brightest >= 195 && brightest - darkest >= 150 && warm_or_purple,
            "owner color {} should be vivid and outside blue and green: ({r}, {g}, {b}, {alpha})",
            index + 1
        );
    }
}

#[test]
fn adjacent_owners_receive_different_colors() {
    let grid = ownership_grid(&[
        ((0, 0), 1),
        ((1, 0), 2),
        ((2, 0), 3),
        ((1, -1), 4),
        ((10, 10), 5),
    ]);
    let colors = assign_best_unit_colors([1, 2, 3, 4, 5], &grid);

    assert_eq!(conflicting_boundaries(&grid, &colors), 0);
    assert_eq!(
        colors.values().copied().collect::<HashSet<_>>().len(),
        colors.len(),
        "palette colors should not be reused before the palette is exhausted"
    );
}

#[test]
fn weighted_coloring_minimizes_unavoidable_boundary_conflicts() {
    // These three cells form a triangle, so two colors must leave exactly one conflict.
    let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((0, 1), 3)]);
    let palette = [(10, 20, 200, 150), (230, 80, 20, 150)];
    let colors = assign_best_unit_colors_from_palette([1, 2, 3], &grid, &palette);

    assert_eq!(conflicting_boundaries(&grid, &colors), 1);
}

#[test]
fn owners_are_colored_from_the_supplied_palette() {
    let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((10, 10), 3)]);
    let palette = [(7, 8, 9, 40), (200, 100, 50, 40)];
    let colors = assign_best_unit_colors_from_palette([1, 2, 3], &grid, &palette);

    assert_eq!(colors.len(), 3);
    assert!(
        colors.values().all(|color| palette.contains(color)),
        "every owner must be colored from the supplied palette"
    );
    assert_eq!(conflicting_boundaries(&grid, &colors), 0);
}

#[test]
fn recoloring_from_a_retained_adjacency_matches_recalculating() {
    let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2), ((2, 0), 3), ((1, -1), 4)]);
    let ids = [1, 2, 3, 4];
    // A palette edit re-colors the coverage already on the map from the retained boundary
    // graph, so it has to produce exactly what a fresh calculation would.
    let edited = [(1, 2, 3, 90), (250, 250, 0, 90), (0, 128, 128, 90)];

    let recolored =
        assign_best_unit_colors_from_adjacency(ids, &best_unit_adjacency(&grid), &edited);
    let recalculated = assign_best_unit_colors_from_palette(ids, &grid, &edited);

    assert_eq!(recolored, recalculated);
    assert!(recolored.values().all(|color| edited.contains(color)));
}

#[test]
fn a_single_color_palette_still_colors_every_owner() {
    let grid = ownership_grid(&[((0, 0), 1), ((1, 0), 2)]);
    let palette = [(64, 64, 64, 150)];
    let colors = assign_best_unit_colors_from_palette([1, 2], &grid, &palette);

    assert_eq!(colors.len(), 2);
    assert!(colors.values().all(|&color| color == palette[0]));
}

#[test]
fn best_unit_cell_retains_every_reachable_nodes_margin() {
    let mut grid = CoverageGrid::new();
    let mut margins = Some(BestUnitMargins::new());
    // Index into the node list and the node's own id are different
    // things: the margins are addressed by position, the grid records the
    // winning id.
    record_reachable_node(&mut grid, &mut margins, (4, -2), 0, 1, 3.5);
    record_reachable_node(&mut grid, &mut margins, (4, -2), 1, 2, 12.25);
    record_reachable_node(&mut grid, &mut margins, (4, -2), 2, 3, 7.75);

    assert_eq!(grid.get(&(4, -2)), Some(&(12.25, 2)));
    let retained = margins.as_ref().unwrap()[&(4, -2)].as_slice();
    assert_eq!(retained.len(), 3);
    assert_eq!(retained[0].node_index, 0);
    assert_eq!(retained[0].fade_margin_db, 3.5);
    assert_eq!(retained[1].node_index, 1);
    assert_eq!(retained[1].fade_margin_db, 12.25);
    assert_eq!(retained[2].node_index, 2);
    assert_eq!(retained[2].fade_margin_db, 7.75);
}
