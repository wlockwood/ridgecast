use super::*;

/// Per-cell margins of every node that reaches the cell, kept for Best Unit style merges.
pub type BestUnitMargins = std::collections::HashMap<(i32, i32), PendingCoverageMargins>;

pub type Rgba = (u8, u8, u8, u8);

/// Qualitative colors used to distinguish Best Unit and Unique Coverage owners.
///
/// Use vivid warm and purple hues to keep coverage distinct from basemap water and vegetation.
/// The first few entries span the widest range of hues for maps with only a few owners.
pub const BEST_UNIT_PALETTE: [Rgba; 12] = [
    (255, 208, 0, 255),  // golden yellow
    (150, 36, 239, 255), // violet
    (229, 31, 53, 255),  // scarlet
    (255, 64, 191, 255), // hot pink
    (255, 129, 0, 255),  // orange
    (237, 0, 255, 255),  // fuchsia
    (255, 114, 92, 255), // coral
    (198, 64, 0, 255),   // burnt orange
    (255, 236, 36, 255), // lemon yellow
    (206, 0, 95, 255),   // raspberry
    (207, 98, 255, 255), // orchid
    (255, 182, 64, 255), // amber
];

/// Avoid allocating a `Vec` (and its capacity) for the common single-owner
/// cell. The vector is created only when a second node reaches that cell.
pub enum PendingCoverageMargins {
    One(CoverageNodeMargin),
    Many(Vec<CoverageNodeMargin>),
}

impl PendingCoverageMargins {
    pub fn push(&mut self, margin: CoverageNodeMargin) {
        match self {
            Self::One(first) => {
                *self = Self::Many(vec![*first, margin]);
            }
            Self::Many(margins) => margins.push(margin),
        }
    }

    pub fn into_vec(self) -> Vec<CoverageNodeMargin> {
        match self {
            Self::One(margin) => vec![margin],
            Self::Many(margins) => margins,
        }
    }

    #[cfg(test)]
    pub(super) fn as_slice(&self) -> &[CoverageNodeMargin] {
        match self {
            Self::One(margin) => std::slice::from_ref(margin),
            Self::Many(margins) => margins,
        }
    }
}

/// Three of a hex's six neighbors, so visiting each cell counts every shared edge exactly once.
pub const FORWARD_HEX_NEIGHBORS: [(i32, i32); 3] = [(1, 0), (0, 1), (1, -1)];

/// Records that `node_id` reaches `hex` with `fade_margin_db`: appends to the retained
/// per-node margins (when tracked) and keeps the strongest margin as the cell's owner in `grid`.
pub fn record_reachable_node(
    grid: &mut CoverageGrid,
    margins: &mut Option<BestUnitMargins>,
    hex: (i32, i32),
    node_index: u32,
    node_id: crate::graph::models::NodeId,
    fade_margin_db: f64,
) {
    if let Some(margins) = margins {
        let margin = CoverageNodeMargin {
            node_index,
            fade_margin_db: fade_margin_db as f32,
        };
        match margins.entry(hex) {
            std::collections::hash_map::Entry::Occupied(mut entry) => entry.get_mut().push(margin),
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(PendingCoverageMargins::One(margin));
            }
        }
    }

    let entry = grid.entry(hex).or_insert_with(|| (fade_margin_db, node_id));
    if fade_margin_db > entry.0 {
        *entry = (fade_margin_db, node_id);
    }
}

/// Colors Best Unit owners with the built-in palette. Live coverage uses the user's palette;
/// this fixed-palette entry point keeps the coloring tests independent of app state.
#[cfg(test)]
pub fn assign_best_unit_colors(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    grid: &CoverageGrid,
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    assign_best_unit_colors_from_palette(node_ids, grid, &BEST_UNIT_PALETTE)
}

/// Colors owners straight from a coverage grid. Live coverage measures the boundary graph once
/// and keeps it; this shorthand exists for tests that start from a grid.
pub fn assign_best_unit_colors_from_palette(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    grid: &CoverageGrid,
    palette: &[Rgba],
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    assign_best_unit_colors_from_adjacency(node_ids, &best_unit_adjacency(grid), palette)
}

/// Measures how much visible boundary each pair of Best Unit owners shares.
///
/// `adjacency[a][b]` is the number of hex edges owners `a` and `b` share.
pub fn best_unit_adjacency(grid: &CoverageGrid) -> BestUnitAdjacency {
    let mut adjacency: BestUnitAdjacency = std::collections::HashMap::new();
    for (&(q, r), (_, owner)) in grid {
        for (dq, dr) in FORWARD_HEX_NEIGHBORS {
            let Some((_, neighbor)) = grid.get(&(q + dq, r + dr)) else {
                continue;
            };
            if owner == neighbor {
                continue;
            }
            *adjacency
                .entry(*owner)
                .or_default()
                .entry(*neighbor)
                .or_default() += 1;
            *adjacency
                .entry(*neighbor)
                .or_default()
                .entry(*owner)
                .or_default() += 1;
        }
    }
    adjacency
}

/// Colors Best Unit owners using their visible shared-boundary lengths as conflict weights.
///
/// This is a deterministic weighted DSATUR pass followed by local improvement. Exact minimum
/// graph coloring is exponential; this heuristic prioritizes the owners with the most constrained
/// boundaries and, when every choice has a conflict, sacrifices the shortest shared boundaries.
///
/// Taking the measured boundary graph rather than the coverage grid lets a palette edit re-color
/// finished coverage without recalculating propagation.
pub fn assign_best_unit_colors_from_adjacency(
    node_ids: impl IntoIterator<Item = crate::graph::models::NodeId>,
    adjacency: &BestUnitAdjacency,
    palette: &[Rgba],
) -> std::collections::HashMap<crate::graph::models::NodeId, Rgba> {
    debug_assert!(!palette.is_empty());
    if palette.is_empty() {
        return std::collections::HashMap::new();
    }

    let mut ids: Vec<crate::graph::models::NodeId> = node_ids.into_iter().collect();
    ids.sort();
    ids.dedup();

    let mut assignments: std::collections::HashMap<crate::graph::models::NodeId, usize> =
        std::collections::HashMap::new();
    let mut usage = vec![0usize; palette.len()];

    while assignments.len() < ids.len() {
        // DSATUR chooses the owner touching the greatest number of colors already assigned.
        // Weighted and unweighted degree break ties before the stable node ID.
        let next = *ids
            .iter()
            .filter(|id| !assignments.contains_key(*id))
            .max_by(|a, b| {
                let rank = |id: &crate::graph::models::NodeId| {
                    let neighbors = adjacency.get(id);
                    let saturation = neighbors
                        .into_iter()
                        .flat_map(|entries| entries.keys())
                        .filter_map(|neighbor| assignments.get(neighbor))
                        .copied()
                        .collect::<std::collections::HashSet<_>>()
                        .len();
                    let weighted_degree = neighbors
                        .map(|entries| entries.values().sum())
                        .unwrap_or(0usize);
                    let degree = neighbors.map(|entries| entries.len()).unwrap_or(0);
                    (saturation, weighted_degree, degree)
                };
                rank(a).cmp(&rank(b)).then_with(|| b.cmp(a))
            })
            .expect("an uncolored ID exists while the loop is incomplete");

        let neighbors = adjacency.get(&next);
        let color = (0..palette.len())
            .min_by_key(|&candidate| {
                let conflict_weight = neighbors
                    .into_iter()
                    .flat_map(|entries| entries.iter())
                    .filter_map(|(neighbor, weight)| {
                        (assignments.get(neighbor) == Some(&candidate)).then_some(*weight)
                    })
                    .sum::<usize>();
                (conflict_weight, usage[candidate], candidate)
            })
            .expect("the palette is non-empty");
        assignments.insert(next, color);
        usage[color] += 1;
    }

    // Improve any unavoidable conflicts. Only strictly lower boundary cost is accepted, so this
    // converges and cannot oscillate between equally good assignments.
    loop {
        let mut changed = false;
        for id in &ids {
            let current = assignments[id];
            let conflict_cost = |candidate: usize| {
                adjacency
                    .get(id)
                    .into_iter()
                    .flat_map(|entries| entries.iter())
                    .filter_map(|(neighbor, weight)| {
                        (assignments.get(neighbor) == Some(&candidate)).then_some(*weight)
                    })
                    .sum::<usize>()
            };
            let current_cost = conflict_cost(current);
            let best = (0..palette.len())
                .min_by_key(|&candidate| (conflict_cost(candidate), candidate))
                .expect("the palette is non-empty");
            if conflict_cost(best) < current_cost {
                assignments.insert(*id, best);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    assignments
        .into_iter()
        .map(|(id, color)| (id, palette[color]))
        .collect()
}
