//! Finding where a network falls short over an area of interest.
//!
//! "How much do we cover" is a total and "where should we put a node" is a
//! recommendation. **"Where are the weak spots"** is neither: it locates and
//! ranks the problems, which is what someone asks when they have a service area
//! in mind — a town, a ZIP code, a valley — and want to know what is wrong with
//! their network *now*.
//!
//! # The distinction this module exists to preserve
//!
//! Ground a coverage run never evaluated is not a gap. It is simply unknown, and
//! reporting it as a hole would invent a problem — or, worse, hide a real one
//! behind a number that looks thorough. So an area of interest reaching beyond
//! the coverage extent is reported as *not evaluated*, separately and loudly,
//! and never folded into the gap list.
//!
//! The same applies within the extent: a cell whose terrain was unavailable
//! offline carries no prediction, and is counted apart from cells that were
//! evaluated and found wanting.

use super::artifacts::CoverageArtifact;
use super::engine::Engine;
use super::session::{Bounds, Session};
use crate::graph::models::NodeId;
use std::collections::{HashMap, HashSet};

/// How a cell inside the area of interest came out.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CellVerdict {
    Served,
    Weak,
    /// Evaluated, but terrain was missing, so there is no prediction.
    NoData,
}

/// One coverage cell inside the area of interest.
#[derive(Clone, Copy, Debug)]
struct AreaCell {
    /// Position in the coverage artifact, so the polygon can be recovered.
    index: usize,
    lat: f64,
    lon: f64,
    verdict: CellVerdict,
    margin_db: Option<f64>,
}

/// One contiguous area the network serves poorly.
#[derive(Clone, Debug, serde::Serialize)]
pub struct CoverageGap {
    /// Largest first.
    pub rank: usize,
    pub center_lat: f64,
    pub center_lon: f64,
    pub area_km2: f64,
    pub cell_count: usize,
    /// People living in the gap, when population data covers it.
    pub population: Option<f64>,
    /// The best margin anywhere in the gap, in dB. Still below the threshold by
    /// definition; a gap at -2 dB is a different problem from one at -40.
    pub best_margin_db: Option<f64>,
    pub worst_margin_db: Option<f64>,
    /// The closest existing node, which is usually where a fix starts.
    pub nearest_node: Option<String>,
    pub nearest_node_distance_m: Option<f64>,
    /// The extent of this gap, for a caller that wants to scan it for sites.
    pub bounds: Bounds,
}

/// What an area of interest looks like against a network's coverage.
#[derive(Clone, Debug, serde::Serialize)]
pub struct GapReport {
    pub area: Bounds,
    /// Margin at or above which a cell counts as served, in dB.
    pub threshold_db: f64,
    pub served_cells: usize,
    pub weak_cells: usize,
    /// Evaluated, but with no prediction because terrain was unavailable.
    pub no_data_cells: usize,
    /// Share of the evaluated cells that are served, as a percentage.
    pub served_percent: Option<f64>,
    pub served_area_km2: f64,
    pub weak_area_km2: f64,
    pub population_in_gaps: Option<f64>,
    /// Weak spots, largest first.
    pub gaps: Vec<CoverageGap>,
    /// True when the area of interest reaches beyond what the coverage run
    /// evaluated. The part outside is unknown, not uncovered.
    pub area_partly_unevaluated: bool,
    pub notes: Vec<String>,
    pub summary: String,
}

/// How many gaps to report individually.
const MAX_REPORTED_GAPS: usize = 10;

/// Polygon branch of find_coverage_gaps. Keep the historical centre-based
/// rectangle and its ranked clusters separate from fractional area totals.
pub fn summarize_polygon(
    engine: &Engine,
    session: &Session,
    coverage: &CoverageArtifact,
    layer_id: &str,
    threshold_db: f64,
    cancel: &crate::analysis::jobs::CancellationToken,
) -> Result<crate::analysis::areas::AreaStudy, String> {
    use crate::analysis::{
        areas::summarize_layer,
        builder::{build_snapshot_cancellable, margin_policy},
        readiness::{AnalysisNeed, prepare_service},
    };
    if !(-3276.8..=3276.7).contains(&threshold_db) {
        return Err("Polygon threshold_db must be between -3276.8 and 3276.7 dB.".into());
    }
    let mut layers = session
        .mesh
        .config
        .vector_overlays
        .iter()
        .filter(|v| v.id == layer_id);
    let layer = layers
        .next()
        .ok_or("Unknown area_layer_id. Choose an imported polygon layer in this network.")?;
    if layer_id.trim().is_empty() || layers.next().is_some() {
        return Err("area_layer_id must identify one imported polygon layer.".into());
    }
    coverage.validate_binding_current(session, engine, || !cancel.is_canceled())?;
    let provenance = coverage
        .provenance
        .as_ref()
        .ok_or("Historical coverage is missing its receiver. Recalculate coverage.")?;
    let (snapshot, _) = build_snapshot_cancellable(&session.mesh, &Default::default(), cancel)
        .map_err(|e| e.to_string())?;
    let (source, expected) = coverage.service_binding(session, &snapshot, cancel).ok_or(
        "This polygon study needs a completed two-way coverage receipt. Recalculate coverage.",
    )?;
    let policy = margin_policy(threshold_db);
    let prepared = prepare_service(
        &snapshot,
        AnalysisNeed {
            service: true,
            ..Default::default()
        },
        Some((source, &expected, &coverage.cells)),
        &policy,
        Some(engine.population()),
        cancel,
    )
    .map_err(|e| e.to_string())?;
    summarize_layer(
        layer,
        session.mesh.config.facilities.as_deref().map(Vec::as_slice),
        &prepared,
        provenance.receiver.antenna_height_agl,
        &policy,
        cancel,
    )
    .map_err(|e| e.to_string())
}

/// The coverage cells whose centres fall inside `area`, classified.
fn cells_inside(coverage: &CoverageArtifact, area: Bounds, threshold_db: f64) -> Vec<AreaCell> {
    coverage
        .cells
        .iter()
        .enumerate()
        .filter_map(|(index, cell)| {
            let (lat, lon) = cell.center();
            if lat < area.min_lat || lat > area.max_lat || lon < area.min_lon || lon > area.max_lon
            {
                return None;
            }
            let verdict = if cell.unavailable_offline {
                CellVerdict::NoData
            } else if cell.snr_db >= threshold_db {
                CellVerdict::Served
            } else {
                CellVerdict::Weak
            };
            Some(AreaCell {
                index,
                lat,
                lon,
                verdict,
                margin_db: (!cell.unavailable_offline).then_some(cell.snr_db),
            })
        })
        .collect()
}

/// Locates the weak spots inside `area`, using a retained coverage result.
///
/// `threshold_db` decides what counts as served. It is required here; callers that let the
/// user omit it default to the network's own "fair" band, because that is the level the same
/// network's coverage map already calls usable.
///
/// Returns `Err` for an invalid area, an empty coverage result, or an area containing no
/// coverage cell centres (unknown ground, not uncovered ground). Reads cached population data,
/// so run it on a worker.
pub fn find_gaps(
    engine: &Engine,
    session: &Session,
    coverage: &CoverageArtifact,
    area: Bounds,
    threshold_db: f64,
) -> Result<GapReport, String> {
    find_gaps_with_clusters(
        engine.population(),
        session,
        coverage,
        area,
        threshold_db,
        cluster_weak,
    )
}

// Keep the captured raw traversal available to exact legacy-report regressions.
fn find_gaps_with_clusters(
    population: &crate::engine::population::PopulationManager,
    session: &Session,
    coverage: &CoverageArtifact,
    area: Bounds,
    threshold_db: f64,
    cluster: impl FnOnce(&[AreaCell], f64) -> Vec<Vec<AreaCell>>,
) -> Result<GapReport, String> {
    area.validate()?;
    if coverage.cells.is_empty() {
        return Err(
            "this coverage result has no cells, so there is nothing to compare the area against"
                .to_string(),
        );
    }

    let inside = cells_inside(coverage, area, threshold_db);

    if inside.is_empty() {
        return Err(format!(
            "the coverage result {} does not reach this area at all, so nothing can be said \
             about it. Run start_coverage over nodes near the area first — an area with no \
             coverage cells is unknown, not uncovered.",
            coverage.id
        ));
    }

    let cell_area_km2 =
        crate::coverage_run::HEX_AREA_PER_RADIUS_SQUARED * (coverage.resolution_m / 1000.0).powi(2);
    let served_cells = count(&inside, CellVerdict::Served);
    let weak_cells = count(&inside, CellVerdict::Weak);
    let no_data_cells = count(&inside, CellVerdict::NoData);
    let evaluated = served_cells + weak_cells;

    // Whether the coverage run actually spans the area asked about. Its own
    // bounds are the honest test: a run centred elsewhere can still drop a few
    // cells inside the area without having evaluated most of it. A legacy artifact with no
    // recorded bounds is treated as partial, never as complete.
    let area_partly_unevaluated = coverage
        .bounds
        .map(|covered| {
            covered.min_lat > area.min_lat
                || covered.max_lat < area.max_lat
                || covered.min_lon > area.min_lon
                || covered.max_lon < area.max_lon
        })
        .unwrap_or(true);

    let mut clusters = cluster(&inside, coverage.resolution_m);
    // Stable ordering keeps traversal-order ties, and sorting whole clusters
    // preserves cell order for the retained floating-point sums.
    clusters.sort_by_key(|cluster| std::cmp::Reverse(cluster.len()));
    let total_gaps = clusters.len();
    let mut gaps: Vec<CoverageGap> = clusters
        .into_iter()
        .take(MAX_REPORTED_GAPS)
        .map(|cluster| build_gap(population, session, &cluster, coverage, cell_area_km2))
        .collect();
    for (index, gap) in gaps.iter_mut().enumerate() {
        gap.rank = index + 1;
    }

    let population_in_gaps = gaps
        .iter()
        .filter_map(|gap| gap.population)
        .fold(None, |total, value| Some(total.unwrap_or(0.0) + value));

    let served_percent = if evaluated > 0 {
        Some(served_cells as f64 / evaluated as f64 * 100.0)
    } else {
        None
    };

    let mut notes = Vec::new();
    if area_partly_unevaluated {
        notes.push(
            "The area reaches beyond what this coverage run evaluated. The part outside is \
             unknown, not uncovered: re-run start_coverage with a range that spans the whole area \
             before treating this as complete."
                .to_string(),
        );
    }
    if no_data_cells > 0 {
        notes.push(format!(
            "{no_data_cells} cell(s) inside the area carry no prediction because terrain was \
             unavailable. They are counted apart from the gaps rather than assumed to be either."
        ));
    }
    if total_gaps > gaps.len() {
        notes.push(format!(
            "{total_gaps} distinct weak spots were found; the {} largest are listed.",
            gaps.len()
        ));
    }
    notes.push(format!(
        "A cell counts as served at {threshold_db:.1} dB of fade margin or better, for the \
         receiver the coverage run assumed."
    ));

    let summary = headline(
        gaps.first(),
        Tally {
            served_cells,
            weak_cells,
            no_data_cells,
            total_gaps,
            served_percent,
        },
        threshold_db,
    );

    Ok(GapReport {
        area,
        threshold_db,
        served_cells,
        weak_cells,
        no_data_cells,
        served_percent,
        served_area_km2: served_cells as f64 * cell_area_km2,
        weak_area_km2: weak_cells as f64 * cell_area_km2,
        population_in_gaps,
        gaps,
        area_partly_unevaluated,
        notes,
        summary,
    })
}

/// The cell counts an area reduces to, for the one-line verdict.
struct Tally {
    served_cells: usize,
    weak_cells: usize,
    no_data_cells: usize,
    total_gaps: usize,
    served_percent: Option<f64>,
}

/// The one-line verdict for an area.
///
/// Pulled out of `find_gaps` because the distinction it draws -- between ground
/// that is served and ground nobody measured -- is subtle enough to deserve
/// testing on its own, and this is the line a caller is most likely to quote
/// verbatim. Everything it needs is already counted, so unlike `find_gaps` it
/// needs no engine and no terrain.
fn headline(worst: Option<&CoverageGap>, tally: Tally, threshold_db: f64) -> String {
    let Tally {
        served_cells,
        weak_cells,
        no_data_cells,
        total_gaps,
        served_percent,
    } = tally;
    match worst {
        // Before the all-clear: "0 of 0 cells fall short" is vacuously true
        // and reads as "this area is fine", when the honest answer is that
        // nobody looked. Conflating the two is the confusion this module
        // exists to prevent, and the note further down is too easy to skip.
        None if served_cells == 0 && no_data_cells > 0 => format!(
            "Nothing here was evaluated: all {no_data_cells} cell(s) in this area lack terrain \
             data, so whether it is served is unknown. This is not a clean bill of health."
        ),
        None if weak_cells == 0 => format!(
            "No weak spots: all {served_cells} evaluated cell(s) in this area reach \
             {threshold_db:.1} dB or better."
        ),
        None => {
            format!(
                "{weak_cells} weak cell(s) in this area, too scattered to form a distinct spot."
            )
        }
        Some(worst) => format!(
            "{}% of this area is served. The largest weak spot is {:.2} km^2 around {:.4}, \
             {:.4}{}{}. {total_gaps} weak spot(s) in total.",
            served_percent
                .map(|p| format!("{p:.0}"))
                .unwrap_or_else(|| "?".into()),
            worst.area_km2,
            worst.center_lat,
            worst.center_lon,
            // A gap that rounds to zero people is a real answer, but "about 0
            // people" reads as a formatting slip rather than as rural ground.
            match worst.population {
                Some(people) if people >= 1.0 => format!(", about {people:.0} people"),
                Some(_) => ", almost nobody living in it".to_string(),
                None => String::new(),
            },
            worst
                .nearest_node
                .as_ref()
                .map(|node| format!(", nearest node {node}"))
                .unwrap_or_default()
        ),
    }
}
fn count(cells: &[AreaCell], verdict: CellVerdict) -> usize {
    cells.iter().filter(|cell| cell.verdict == verdict).count()
}

/// Groups weak cells into contiguous clusters.
///
/// Cells are snapped to a lattice at the coverage resolution and flood-filled
/// across the eight neighbouring lattice positions, so two weak patches separated
/// by served ground are reported as the separate problems they are rather than as
/// one large one.
fn cluster_weak(cells: &[AreaCell], resolution_m: f64) -> Vec<Vec<AreaCell>> {
    let weak: Vec<AreaCell> = cells
        .iter()
        .copied()
        .filter(|cell| cell.verdict == CellVerdict::Weak)
        .collect();
    if weak.is_empty() {
        return Vec::new();
    }

    // One longitude step sized at the mean latitude is accurate enough across a service area;
    // the cos clamp keeps the step finite near the poles.
    let mid_lat = weak.iter().map(|cell| cell.lat).sum::<f64>() / weak.len() as f64;
    let lat_step = (resolution_m / 111_320.0).max(f64::MIN_POSITIVE);
    let lon_step = (resolution_m / (111_320.0 * mid_lat.to_radians().cos().abs().max(0.01)))
        .max(f64::MIN_POSITIVE);

    let key_of = |lat: f64, lon: f64| -> (i64, i64) {
        (
            (lat / lat_step).round() as i64,
            (lon / lon_step).round() as i64,
        )
    };
    let mut by_key: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
    for (index, cell) in weak.iter().enumerate() {
        by_key
            .entry(key_of(cell.lat, cell.lon))
            .or_default()
            .push(index);
    }

    let mut seen: HashSet<(i64, i64)> = HashSet::new();
    let mut clusters = Vec::new();
    // Sorted so equal-sized gaps are always numbered the same way. `HashMap` iteration order
    // varies per map, and `find_gaps` and `gap_cells` cluster separately, so an unsorted walk
    // could rank the same gap differently in a report and in its map.
    let mut starts: Vec<(i64, i64)> = by_key.keys().copied().collect();
    starts.sort_unstable();
    for start in starts {
        if !seen.insert(start) {
            continue;
        }
        let mut cluster = Vec::new();
        let mut queue = vec![start];
        while let Some(key) = queue.pop() {
            if let Some(indices) = by_key.get(&key) {
                for index in indices {
                    cluster.push(weak[*index]);
                }
            }
            for delta_row in -1..=1 {
                for delta_col in -1..=1 {
                    if delta_row == 0 && delta_col == 0 {
                        continue;
                    }
                    let neighbour = (key.0 + delta_row, key.1 + delta_col);
                    if by_key.contains_key(&neighbour) && seen.insert(neighbour) {
                        queue.push(neighbour);
                    }
                }
            }
        }
        clusters.push(cluster);
    }
    clusters
}

/// Describes one cluster as a gap a person can act on.
fn build_gap(
    population: &crate::engine::population::PopulationManager,
    session: &Session,
    cluster: &[AreaCell],
    coverage: &CoverageArtifact,
    cell_area_km2: f64,
) -> CoverageGap {
    #[cfg(test)]
    enrichment_tests::record_gap(cluster);
    let count = cluster.len().max(1) as f64;
    let center_lat = cluster.iter().map(|cell| cell.lat).sum::<f64>() / count;
    let center_lon = cluster.iter().map(|cell| cell.lon).sum::<f64>() / count;

    let margins: Vec<f64> = cluster.iter().filter_map(|cell| cell.margin_db).collect();
    let centers: Vec<(f64, f64)> = cluster.iter().map(|cell| (cell.lat, cell.lon)).collect();

    let (nearest_node, nearest_node_distance_m) = session
        .mesh
        .nodes()
        .filter(|node| node.enabled)
        .map(|node| {
            #[cfg(test)]
            enrichment_tests::record_node();
            (
                node.name.clone(),
                crate::engine::terrain::haversine_distance_m(
                    node.lat, node.lon, center_lat, center_lon,
                ),
            )
        })
        .min_by(|left, right| left.1.total_cmp(&right.1))
        .map(|(name, distance)| (Some(name), Some(distance)))
        .unwrap_or((None, None));

    let bounds = Bounds {
        min_lat: cluster
            .iter()
            .map(|cell| cell.lat)
            .fold(f64::INFINITY, f64::min),
        max_lat: cluster
            .iter()
            .map(|cell| cell.lat)
            .fold(f64::NEG_INFINITY, f64::max),
        min_lon: cluster
            .iter()
            .map(|cell| cell.lon)
            .fold(f64::INFINITY, f64::min),
        max_lon: cluster
            .iter()
            .map(|cell| cell.lon)
            .fold(f64::NEG_INFINITY, f64::max),
    };

    CoverageGap {
        // Assigned by the caller once the gaps are ordered.
        rank: 0,
        center_lat,
        center_lon,
        area_km2: cluster.len() as f64 * cell_area_km2,
        cell_count: cluster.len(),
        population: (!centers.is_empty()).then(|| {
            #[cfg(test)]
            enrichment_tests::record_population(centers.len());
            population.sum_population_from_centers_with_resolution(&centers, coverage.resolution_m)
        }),
        best_margin_db: margins.iter().copied().reduce(f64::max),
        worst_margin_db: margins.iter().copied().reduce(f64::min),
        nearest_node,
        nearest_node_distance_m,
        bounds,
    }
}

/// One poorly served cell, tagged with the weak spot it belongs to.
#[derive(Clone)]
pub struct RankedGapCell {
    /// Which weak spot this belongs to, matching `rank` in [`CoverageGap`].
    pub gap_rank: usize,
    pub cell: crate::jobs::HexCell,
}

/// The poorly served cells inside `area`, each tagged with its weak spot.
///
/// This is an inverted coverage map: the same cells a coverage layer would draw,
/// restricted to the ones that fall short. Clustered and ranked the same way
/// [`find_gaps`] does, so a map and the report that accompanies it agree about
/// which spot is which.
///
/// Cells with no prediction are excluded for the reason they always are: unknown
/// ground is not a hole, and drawing it as one would show a problem that may not
/// exist.
pub fn gap_cells(
    coverage: &CoverageArtifact,
    area: Bounds,
    threshold_db: f64,
) -> Result<Vec<RankedGapCell>, String> {
    area.validate()?;
    let inside = cells_inside(coverage, area, threshold_db);
    let mut clusters = cluster_weak(&inside, coverage.resolution_m);
    clusters.sort_by_key(|cluster| std::cmp::Reverse(cluster.len()));

    Ok(clusters
        .iter()
        .enumerate()
        .flat_map(|(position, cluster)| {
            cluster.iter().filter_map(move |area_cell| {
                coverage
                    .cells
                    .get(area_cell.index)
                    .map(|cell| RankedGapCell {
                        gap_rank: position + 1,
                        cell: cell.clone(),
                    })
            })
        })
        .collect())
}

/// The margin the network itself calls usable, for a caller that does not choose.
pub fn default_threshold(session: &Session) -> f64 {
    session.mesh.config.snr_color_fair
}

/// Nodes inside an area, so a caller can see what is already there. Includes disabled nodes,
/// unlike the nearest-node search in a gap report.
pub fn nodes_in_area(session: &Session, area: Bounds) -> Vec<(NodeId, String)> {
    session
        .mesh
        .nodes()
        .filter(|node| {
            node.lat >= area.min_lat
                && node.lat <= area.max_lat
                && node.lon >= area.min_lon
                && node.lon <= area.max_lon
        })
        .map(|node| (node.id, node.name.clone()))
        .collect()
}

#[cfg(test)]
#[path = "gaps_enrichment_tests.rs"]
mod enrichment_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn weak_at(lat: f64, lon: f64, margin: f64) -> AreaCell {
        AreaCell {
            index: 0,
            lat,
            lon,
            verdict: CellVerdict::Weak,
            margin_db: Some(margin),
        }
    }

    fn cell_at(lat: f64, lon: f64, verdict: CellVerdict, margin: Option<f64>) -> AreaCell {
        AreaCell {
            index: 0,
            lat,
            lon,
            verdict,
            margin_db: margin,
        }
    }

    /// Two weak patches a long way apart must stay two problems.
    #[test]
    fn separate_weak_patches_are_reported_separately() {
        let cells = vec![
            weak_at(47.400, -122.000, 2.0),
            weak_at(47.401, -122.000, 1.0),
            // Far enough away to be its own cluster at 100 m cells.
            weak_at(47.500, -122.000, 3.0),
            weak_at(47.501, -122.000, 4.0),
        ];
        let clusters = cluster_weak(&cells, 100.0);
        assert_eq!(clusters.len(), 2, "{clusters:?}");
    }

    #[test]
    fn equal_sized_spots_come_out_in_a_stable_order() {
        let cells: Vec<AreaCell> = (0..12)
            .flat_map(|spot| {
                let lat = 47.0 + spot as f64 * 0.05;
                [
                    weak_at(lat, -122.0, 1.0),
                    weak_at(lat + 0.0005, -122.0, 1.0),
                ]
            })
            .collect();
        let order = |clusters: &[Vec<AreaCell>]| -> Vec<i64> {
            clusters
                .iter()
                .map(|cluster| (cluster[0].lat * 1000.0).round() as i64)
                .collect()
        };
        let first = order(&cluster_weak(&cells, 100.0));
        assert_eq!(first.len(), 12);
        for _ in 0..8 {
            assert_eq!(order(&cluster_weak(&cells, 100.0)), first);
        }
    }

    #[test]
    fn adjacent_weak_cells_form_one_spot() {
        // Three cells in a row, one resolution step apart.
        let step = 100.0 / 111_320.0;
        let cells = vec![
            weak_at(47.400, -122.0, 2.0),
            weak_at(47.400 + step, -122.0, 2.0),
            weak_at(47.400 + step * 2.0, -122.0, 2.0),
        ];
        let clusters = cluster_weak(&cells, 100.0);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].len(), 3);
    }

    #[test]
    fn served_cells_never_join_a_gap() {
        let cells = vec![
            weak_at(47.400, -122.0, 2.0),
            cell_at(47.401, -122.0, CellVerdict::Served, Some(30.0)),
            cell_at(47.402, -122.0, CellVerdict::NoData, None),
        ];
        let clusters = cluster_weak(&cells, 100.0);
        assert_eq!(clusters.len(), 1);
        assert_eq!(clusters[0].len(), 1, "only the weak cell belongs to a gap");
    }

    #[test]
    fn a_fully_served_area_produces_no_clusters() {
        let cells = vec![
            cell_at(47.400, -122.0, CellVerdict::Served, Some(25.0)),
            cell_at(47.401, -122.0, CellVerdict::Served, Some(30.0)),
        ];
        assert!(cluster_weak(&cells, 100.0).is_empty());
    }

    #[test]
    fn cells_with_no_prediction_are_not_treated_as_weak() {
        // A cell whose terrain was unavailable is unknown. Counting it as a gap
        // would invent a problem that may not exist.
        let cells = vec![
            cell_at(47.400, -122.0, CellVerdict::NoData, None),
            cell_at(47.401, -122.0, CellVerdict::NoData, None),
        ];
        assert!(cluster_weak(&cells, 100.0).is_empty());
        assert_eq!(count(&cells, CellVerdict::NoData), 2);
        assert_eq!(count(&cells, CellVerdict::Weak), 0);
    }

    #[test]
    fn the_default_threshold_is_the_networks_own_fair_band() {
        use crate::graph::routing::MeshNetwork;
        let mut mesh = MeshNetwork::new();
        mesh.config.snr_color_fair = 11.0;
        let session = Session {
            id: serde_json::from_value(serde_json::Value::String("s-1".to_string())).unwrap(),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh,
            solve_generation: 0,
        };
        // Matching the band the same network's coverage map calls usable keeps
        // the two answers consistent.
        assert_eq!(default_threshold(&session), 11.0);
    }

    /// The flag exists to stop "we never looked" being read as "it is covered".
    /// It must not do the opposite either: an area that was fully evaluated and
    /// found dead has been looked at, and saying otherwise sends a caller off to
    /// re-run coverage it already has.
    #[test]
    fn an_area_evaluated_and_found_dead_is_not_called_unevaluated() {
        let artifact = artifact_over(
            Bounds {
                min_lat: 47.30,
                min_lon: -122.10,
                max_lat: 47.50,
                max_lon: -121.90,
            },
            // Every cell far below any threshold: evaluated, and all of it dead.
            vec![(47.35, -122.05, -20.0), (47.45, -121.95, -18.0)],
        );
        let area = Bounds {
            min_lat: 47.34,
            min_lon: -122.06,
            max_lat: 47.46,
            max_lon: -121.94,
        };
        let inside = cells_inside(&artifact, area, 10.0);
        assert_eq!(inside.len(), 2, "both cells fall inside the area");
        assert_eq!(count(&inside, CellVerdict::Weak), 2);

        let spans = artifact
            .bounds
            .map(|covered| {
                covered.min_lat <= area.min_lat
                    && covered.max_lat >= area.max_lat
                    && covered.min_lon <= area.min_lon
                    && covered.max_lon >= area.max_lon
            })
            .unwrap_or(false);
        assert!(
            spans,
            "a run that evaluated this ground must report an extent covering it"
        );
    }

    #[test]
    fn an_area_with_no_terrain_data_is_not_reported_as_having_no_weak_spots() {
        // Every cell unmeasured, so served and weak are both zero. "0 of 0
        // cells fall short" is true and reads as an all-clear; it is the
        // opposite of one.
        let verdict = headline(
            None,
            Tally {
                served_cells: 0,
                weak_cells: 0,
                no_data_cells: 42,
                total_gaps: 0,
                served_percent: None,
            },
            10.0,
        );
        assert!(verdict.contains("Nothing here was evaluated"), "{verdict}");
        assert!(
            !verdict.contains("No weak spots"),
            "an unmeasured area must not read as a clean bill of health: {verdict}"
        );
    }

    #[test]
    fn an_area_that_was_measured_and_is_fine_still_gets_the_all_clear() {
        // The counterpart: the all-clear must survive, or the fix above would
        // have replaced one wrong answer with another.
        let verdict = headline(
            None,
            Tally {
                served_cells: 120,
                weak_cells: 0,
                no_data_cells: 0,
                total_gaps: 0,
                served_percent: Some(100.0),
            },
            10.0,
        );
        assert!(verdict.contains("No weak spots"), "{verdict}");
    }

    /// Builds an artifact whose recorded extent is the ground it evaluated.
    fn artifact_over(evaluated_extent: Bounds, cells: Vec<(f64, f64, f64)>) -> CoverageArtifact {
        CoverageArtifact {
            id: crate::headless::CoverageId::placeholder(),
            session_id: crate::headless::SessionId::from_client_string("s-1"),
            cells: cells
                .into_iter()
                .map(|(lat, lon, snr_db)| crate::jobs::HexCell {
                    polygon: vec![(lat, lon), (lat, lon)],
                    color_rgba: (0, 0, 0, 0),
                    snr_db,
                    unavailable_offline: false,
                    best_unit: None,
                })
                .collect(),
            resolution_m: 100.0,
            range_m: 8_000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: 0.0,
            merge_mode: crate::jobs::CoverageMergeMode::BestUnit,
            node_ids: vec![1],
            created_unix: 0,
            bounds: Some(evaluated_extent),
            provenance: None,
        }
    }
}
