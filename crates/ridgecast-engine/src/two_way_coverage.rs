//! Two-way service joins exact directional results before choosing an owner.
//! Directional cache entries remain separate; no reverse-path approximation is used.
use crate::calc_phases::{CalcPhase, PhaseUpdate};
use crate::coverage_run::{
    CoverageRangeProbe, CoverageRun, JointCoveragePass, JointCoverageResults,
};
use crate::jobs::{
    BestUnitCoverage, CoverageMergeMode, CoverageMode, CoverageNodeDirectionalMargins,
    CoverageNodeMargin, CoverageNodeSummary, CoverageUpdate, HexCell, Wake,
};
use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc,
    mpsc::{SyncSender, sync_channel},
};

/// Directional runs retain the per-site margins needed by the two-way join.
pub(crate) const DIRECTIONAL_MERGE_MODE: CoverageMergeMode = CoverageMergeMode::BestUnit;

/// Identifies a hex cell by the bit patterns of its first polygon vertex (lat, lon). Both
/// directional runs use the same grid, so the same cell yields bit-identical keys.
type CellKey = (u64, u64);
type DirectionalCells = HashMap<CellKey, HexCell>;
struct DirectionalCoverage {
    cells: DirectionalCells,
    grid_resolution_m: f64,
    solved_new_coverage: bool,
    unavailable_paths: usize,
    surface_fallback_radios: usize,
    modeled_obstruction_paths: usize,
    modeled_obstruction_missing_paths: usize,
    glo_surface_suppressed_paths: usize,
}

fn key(cell: &HexCell) -> Option<CellKey> {
    cell.polygon
        .first()
        .map(|&(lat, lon)| (lat.to_bits(), lon.to_bits()))
}

/// Only matching serving-site indices contribute to two-way service.
///
/// Returns the two-way margins (the weaker of TX and RX per site, so the worse direction limits
/// the link), sorted best first with node index as the tie-break, plus the per-direction margins
/// for every site seen in either direction. Non-finite margins count as absent, and a site
/// missing one direction gets no two-way margin.
pub fn same_site_margins(
    tx: &[CoverageNodeMargin],
    rx: &[CoverageNodeMargin],
) -> (Vec<CoverageNodeMargin>, Vec<CoverageNodeDirectionalMargins>) {
    let mut joined: BTreeMap<u32, (Option<f32>, Option<f32>)> = BTreeMap::new();
    for margin in tx {
        joined.entry(margin.node_index).or_default().0 = margin
            .fade_margin_db
            .is_finite()
            .then_some(margin.fade_margin_db);
    }
    for margin in rx {
        joined.entry(margin.node_index).or_default().1 = margin
            .fade_margin_db
            .is_finite()
            .then_some(margin.fade_margin_db);
    }
    let directional: Vec<_> = joined
        .into_iter()
        .map(
            |(node_index, (tx_margin_db, rx_margin_db))| CoverageNodeDirectionalMargins {
                node_index,
                tx_margin_db,
                rx_margin_db,
            },
        )
        .collect();
    let mut margins: Vec<_> = directional
        .iter()
        .filter_map(|value| {
            Some(CoverageNodeMargin {
                node_index: value.node_index,
                fade_margin_db: value.tx_margin_db?.min(value.rx_margin_db?),
            })
        })
        .collect();
    margins.sort_by(|a, b| {
        b.fade_margin_db
            .total_cmp(&a.fade_margin_db)
            .then_with(|| a.node_index.cmp(&b.node_index))
    });
    (margins, directional)
}

/// Runs one directional coverage on its own thread and gathers its cells, forwarding progress
/// to `outer`. Returns `None` on cancel (the run's version no longer matches), a disconnected
/// channel, or an inconsistent grid. Polls with a 100 ms timeout so cancellation is noticed
/// even while the run is silent.
fn collect_direction(
    run: CoverageRun,
    outer: &SyncSender<CoverageUpdate>,
    wake: &Wake,
    joint: JointCoveragePass,
    probe: Option<CoverageRangeProbe>,
) -> Option<DirectionalCoverage> {
    let flag = run.cancel_flag.clone();
    let version = run.version;
    let produce = joint.produce;
    let (sender, receiver) = sync_channel(2);
    let worker_wake = wake.clone();
    std::thread::spawn(move || run.run_direction(sender, worker_wake, Some(joint), probe));
    let mut cells = HashMap::new();
    let mut grid_resolution_m = None;
    loop {
        if flag.load(Ordering::Relaxed) != version {
            return None;
        }
        match receiver.recv_timeout(std::time::Duration::from_millis(100)) {
            Ok(mut update) => {
                if let Some(resolution) = update.grid_resolution_m {
                    if !resolution.is_finite()
                        || resolution <= 0.0
                        || grid_resolution_m.is_some_and(|previous| previous != resolution)
                    {
                        eprintln!("Directional coverage reported an inconsistent grid");
                        return None;
                    }
                    grid_resolution_m = Some(resolution);
                }
                for cell in update.hexes.drain(..) {
                    if let Some(key) = key(&cell) {
                        cells.insert(key, cell);
                    }
                }
                if update.is_finished {
                    return Some(DirectionalCoverage {
                        cells,
                        grid_resolution_m: grid_resolution_m?,
                        solved_new_coverage: update.solved_new_coverage,
                        unavailable_paths: update
                            .outcome
                            .map_or(0, |outcome| outcome.unavailable_paths),
                        surface_fallback_radios: update
                            .outcome
                            .map_or(0, |outcome| outcome.surface_fallback_radios),
                        modeled_obstruction_paths: update
                            .outcome
                            .map_or(0, |outcome| outcome.modeled_obstruction_paths),
                        modeled_obstruction_missing_paths: update
                            .outcome
                            .map_or(0, |outcome| outcome.modeled_obstruction_missing_paths),
                        glo_surface_suppressed_paths: update
                            .outcome
                            .map_or(0, |outcome| outcome.glo_surface_suppressed_paths),
                    });
                }
                if !produce {
                    continue;
                }
                // Forward the producer's per-node progress and completion for
                // the joint solve. Only the joint run reports map assembly.
                update.grid_resolution_m = None;
                update
                    .phases
                    .retain(|phase| phase.phase != CalcPhase::AssemblingMap);
                if outer.send(update).is_err() {
                    return None;
                }
                wake.notify();
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return None,
        }
    }
}

/// Two-way coverage entry point; runs on a coverage worker thread, not the UI thread.
///
/// Computes both directional margins during one profile traversal. RX grid assembly consumes
/// a bounded stream of those completed node grids concurrently; it never prepares or solves
/// another terrain profile. Joins the directional maps per cell with `same_site_margins`, then
/// streams the joined cells in chunks and a final update. Nothing is sent after cancellation,
/// and failures (cancel, grid mismatch) end the run silently without a finished update.
pub(crate) fn run_with_range_probe(
    mut request: CoverageRun,
    sender: SyncSender<CoverageUpdate>,
    wake: Wake,
    probe: Option<CoverageRangeProbe>,
) {
    let terrain_revision = request.terrain.configuration_revision();
    request.shared_surface_context = request
        .shared_surface_context
        .for_run(&request.nodes, &request.propagation);
    let start = std::time::Instant::now();
    // Only the TX pass carries the budget and missing-terrain callbacks so they fire once.
    let mut tx_run = directional_copy(&request, CoverageMode::TxCoverage);
    tx_run.on_budget_exceeded = request.on_budget_exceeded.take();
    tx_run.on_missing_terrain = request.on_missing_terrain.take();
    let results = Arc::new(JointCoverageResults::default());
    let rx_run = directional_copy(&request, CoverageMode::RxCoverage);
    let rx_sender = sender.clone();
    let rx_wake = wake.clone();
    let rx_results = results.clone();
    // RX only assembles completed grids. Consuming them while TX solves bounds the
    // handoff even when selected nodes have much finer grids than the merged map.
    let rx_collector = std::thread::spawn(move || {
        collect_direction(
            rx_run,
            &rx_sender,
            &rx_wake,
            JointCoveragePass {
                results: rx_results,
                produce: false,
            },
            None,
        )
    });
    let Some(tx_coverage) = collect_direction(
        tx_run,
        &sender,
        &wake,
        JointCoveragePass {
            results: results.clone(),
            produce: true,
        },
        probe,
    ) else {
        return;
    };
    let mut assembling = update(
        &request,
        tx_coverage.grid_resolution_m,
        Vec::new(),
        false,
        None,
    );
    assembling.grid_resolution_m = None;
    assembling.phases = vec![PhaseUpdate::started(CalcPhase::AssemblingMap)];
    if request.cancel_flag.load(Ordering::Relaxed) != request.version
        || sender.send(assembling).is_err()
    {
        return;
    }
    wake.notify();
    let Ok(Some(rx_coverage)) = rx_collector.join() else {
        return;
    };
    if tx_coverage.grid_resolution_m != rx_coverage.grid_resolution_m {
        eprintln!("TX and RX coverage grids differ; cannot join two-way coverage");
        return;
    }
    let grid_resolution_m = tx_coverage.grid_resolution_m;
    let mut tx_cells = tx_coverage.cells;
    let mut rx_cells = rx_coverage.cells;
    if request.cancel_flag.load(Ordering::Relaxed) != request.version {
        return;
    }
    let nodes: Arc<[CoverageNodeSummary]> = request
        .nodes
        .iter()
        .map(|node| CoverageNodeSummary {
            id: node.id,
            name: node.name.clone(),
        })
        .collect::<Vec<_>>()
        .into();
    let mut keys: Vec<_> = tx_cells.keys().chain(rx_cells.keys()).copied().collect();
    keys.sort_unstable();
    keys.dedup();
    use crate::coverage_bands::STANDARD_COVERAGE_ALPHA;
    use rayon::prelude::*;
    let colors = crate::coverage_bands::CoverageColorScale {
        good: request.snr_good,
        fair: request.snr_fair,
        marginal: request.snr_marginal,
        smooth: request.smooth_coverage_colors,
    };
    let threshold = if request.merge_mode == CoverageMergeMode::MaxFadeMargin {
        request.snr_threshold
    } else {
        request.best_unit_threshold
    };

    struct TwoWayNodeFs<'a> {
        node: &'a crate::graph::models::ResolvedNodeProfile,
        range_m: f64,
        min_lat: f64,
        max_lat: f64,
        lon_margin: f64,
        min_budget_db: f64,
    }

    let node_fs: Vec<TwoWayNodeFs<'_>> = request
        .nodes
        .iter()
        .map(|node| {
            let range_m = node.coverage_range_m.unwrap_or(request.range_m);
            let lat_margin = range_m / 110_000.0 + 0.001;
            let min_lat = (node.lat - lat_margin).max(-90.0);
            let max_lat = (node.lat + lat_margin).min(90.0);
            let max_abs_lat = min_lat.abs().max(max_lat.abs());
            let cos_lat = max_abs_lat.to_radians().cos();
            let lon_margin = if max_abs_lat >= 89.0 || !cos_lat.is_finite() || cos_lat < 0.01 {
                360.0
            } else {
                range_m / (111_000.0 * cos_lat) + 0.001
            };
            let tx_budget = crate::engine::link_budget::free_space_budget_db(
                node,
                &request.test_node,
                request.frequency_mhz,
            );
            let rx_budget = crate::engine::link_budget::free_space_budget_db(
                &request.test_node,
                node,
                request.frequency_mhz,
            );
            TwoWayNodeFs {
                node,
                range_m,
                min_lat,
                max_lat,
                lon_margin,
                min_budget_db: tx_budget.min(rx_budget),
            }
        })
        .collect();

    let pairs: Vec<(Option<HexCell>, Option<HexCell>)> = keys
        .into_iter()
        .map(|key| (tx_cells.remove(&key), rx_cells.remove(&key)))
        .collect();
    let canceled = AtomicBool::new(false);
    let joined: Vec<_> = pairs
        .into_par_iter()
        .map(|(tx, rx)| {
            if canceled.load(Ordering::Relaxed)
                || request.cancel_flag.load(Ordering::Relaxed) != request.version
            {
                canceled.store(true, Ordering::Relaxed);
                return None;
            }
            let tx_margins = tx
                .as_ref()
                .and_then(|cell| cell.best_unit.as_ref())
                .map_or(&[][..], |details| &details.margins);
            let rx_margins = rx
                .as_ref()
                .and_then(|cell| cell.best_unit.as_ref())
                .map_or(&[][..], |details| &details.margins);
            let (margins, directional_margins) = same_site_margins(tx_margins, rx_margins);
            let mut cell = tx.or(rx)?;
            let winner = margins
                .first()
                .map(|margin| (margin.node_index, margin.fade_margin_db));
            // -300 dB is the "no two-way service" sentinel.
            cell.snr_db = winner.map_or(-300.0, |(_, margin)| margin as f64);
            cell.unavailable_offline = winner.is_none();
            let (lat, lon) = cell.center();
            let served = winner.is_some_and(|(_, margin)| margin as f64 >= threshold);
            let owner_entry = if served && let Some((owner, margin)) = winner {
                Some((
                    crate::engine::site_finder::latlon_to_hex_global(lat, lon, grid_resolution_m),
                    (margin as f64, request.nodes[owner as usize].id),
                ))
            } else {
                None
            };
            cell.color_rgba = if !served {
                (0, 0, 0, 0)
            } else {
                colors.color_rgba(cell.snr_db, STANDARD_COVERAGE_ALPHA)
            };
            if request.merge_mode == CoverageMergeMode::Redundancy && served {
                let count = margins
                    .iter()
                    .filter(|margin| margin.fade_margin_db as f64 >= request.snr_marginal)
                    .count();
                cell.color_rgba = match count {
                    0 => (255, 0, 0, STANDARD_COVERAGE_ALPHA),
                    1 => (255, 255, 0, STANDARD_COVERAGE_ALPHA),
                    2 => (255, 165, 0, STANDARD_COVERAGE_ALPHA),
                    _ => (0, 200, 0, STANDARD_COVERAGE_ALPHA),
                };
            }
            if request.merge_mode == CoverageMergeMode::UniqueCoverage && served {
                let owner = winner.map(|(owner, _)| request.nodes[owner as usize].id);
                let qualifying = margins
                    .iter()
                    .filter(|margin| margin.fade_margin_db as f64 >= request.snr_marginal)
                    .count();
                if qualifying != 1
                    || owner.is_some_and(|id| {
                        request
                            .target_nodes
                            .as_ref()
                            .is_some_and(|targets| !targets.contains(&id))
                    })
                {
                    cell.color_rgba = (0, 0, 0, 0);
                }
            }
            // A denominator also requires the same site in both free-space directions.
            let free_space_center = node_fs
                .iter()
                .any(|fs| {
                    if lat < fs.min_lat || lat > fs.max_lat {
                        return false;
                    }
                    let dlon = ((lon - fs.node.lon + 180.0).rem_euclid(360.0) - 180.0).abs();
                    if dlon > fs.lon_margin {
                        return false;
                    }
                    let distance = crate::engine::terrain::haversine_distance_m(
                        fs.node.lat,
                        fs.node.lon,
                        lat,
                        lon,
                    );
                    if distance > fs.range_m {
                        return false;
                    }
                    let bearing =
                        crate::graph::models::bearing_deg(fs.node.lat, fs.node.lon, lat, lon);
                    let pattern = fs.node.pattern_offset_for_ray_db(bearing, 0.0)
                        + request
                            .test_node
                            .pattern_offset_for_ray_db((bearing + 180.0).rem_euclid(360.0), 0.0);
                    crate::engine::link_budget::free_space_snr_db(
                        fs.min_budget_db,
                        distance,
                        pattern,
                    ) > request.snr_marginal
                })
                .then_some((lat, lon));
            cell.best_unit = Some(BestUnitCoverage {
                nodes: nodes.clone(),
                winner_index: winner.map_or(0, |(owner, _)| owner),
                margins,
                directional_margins,
            });
            Some((cell, owner_entry, free_space_center))
        })
        .collect();
    if canceled.load(Ordering::Relaxed)
        || request.cancel_flag.load(Ordering::Relaxed) != request.version
    {
        return;
    }

    let mut cells = Vec::with_capacity(joined.len());
    let mut free_space_centers = Vec::new();
    let mut ownership = crate::coverage_run::CoverageGrid::new();
    let mut visible_cells = 0;
    for (cell, owner_entry, free_space_center) in joined.into_iter().flatten() {
        if let Some((hex, owner)) = owner_entry {
            ownership.insert(hex, owner);
        }
        if let Some(center) = free_space_center {
            free_space_centers.push(center);
        }
        visible_cells += usize::from(cell.color_rgba.3 > 0 && !cell.unavailable_offline);
        cells.push(cell);
    }
    let adjacency = crate::coverage_run::best_unit_adjacency(&ownership);
    let owner_colors = crate::coverage_run::assign_best_unit_colors_from_palette(
        request.nodes.iter().map(|node| node.id),
        &ownership,
        &request.best_unit_palette,
    );
    for chunk in cells.chunks_mut(4_000) {
        if request.cancel_flag.load(Ordering::Relaxed) != request.version {
            return;
        }
        if request.nodes.len() > 1
            && matches!(
                request.merge_mode,
                CoverageMergeMode::BestUnit | CoverageMergeMode::UniqueCoverage
            )
        {
            for cell in chunk.iter_mut().filter(|cell| cell.color_rgba.3 > 0) {
                if let Some(owner) = cell
                    .best_unit
                    .as_ref()
                    .and_then(|details| details.nodes.get(details.winner_index as usize))
                    && let Some(&color) = owner_colors.get(&owner.id)
                {
                    cell.color_rgba = color;
                }
            }
        }
        if sender
            .send(update(
                &request,
                grid_resolution_m,
                chunk.to_vec(),
                false,
                None,
            ))
            .is_err()
        {
            return;
        }
        wake.notify();
    }
    let mut final_update = update(
        &request,
        grid_resolution_m,
        Vec::new(),
        true,
        Some(start.elapsed().as_millis() as u64),
    );
    final_update.solved_new_coverage =
        tx_coverage.solved_new_coverage || rx_coverage.solved_new_coverage;
    final_update.outcome = Some(crate::jobs::CoverageOutcome {
        service: request.service_receipt(
            terrain_revision,
            &results,
            grid_resolution_m,
            cells.len(),
        ),
        visible_cells,
        unavailable_paths: tx_coverage.unavailable_paths + rx_coverage.unavailable_paths,
        surface_fallback_radios: tx_coverage.surface_fallback_radios,
        modeled_obstruction_paths: tx_coverage.modeled_obstruction_paths
            + rx_coverage.modeled_obstruction_paths,
        modeled_obstruction_missing_paths: tx_coverage.modeled_obstruction_missing_paths
            + rx_coverage.modeled_obstruction_missing_paths,
        glo_surface_suppressed_paths: tx_coverage.glo_surface_suppressed_paths
            + rx_coverage.glo_surface_suppressed_paths,
    });
    final_update.free_space_centers = Some(free_space_centers);
    final_update.best_unit_node_colors = Some(owner_colors.into_iter().collect());
    final_update.best_unit_adjacency = Some(adjacency);
    final_update.phases = vec![PhaseUpdate::finished(CalcPhase::AssemblingMap)];
    if request.cancel_flag.load(Ordering::Relaxed) == request.version {
        let _ = sender.send(final_update);
        wake.notify();
    }
}

/// Builds a joined-coverage update. The two directional passes do not publish node counts.
fn update(
    request: &CoverageRun,
    grid_resolution_m: f64,
    hexes: Vec<HexCell>,
    is_finished: bool,
    duration_ms: Option<u64>,
) -> CoverageUpdate {
    CoverageUpdate {
        processed_units: 0,
        total_units: 0,
        hexes,
        grid_resolution_m: Some(grid_resolution_m),
        is_finished,
        solved_new_coverage: false,
        is_preview: request.is_preview,
        version: request.version,
        duration_ms,
        outcome: None,
        timing: None,
        best_unit_node_colors: None,
        best_unit_adjacency: None,
        free_space_centers: None,
        node_progress: None,
        finished_node: None,
        phases: Vec::new(),
    }
}

/// Copies `request` for a single-direction pass. Thresholds are set to -1e300 and the merge mode
/// to `BestUnit` so every cell's per-site margins come back unfiltered; the real thresholds and
/// merge mode are applied after the join. GPU acceleration is forced off for these passes.
fn directional_copy(request: &CoverageRun, mode: CoverageMode) -> CoverageRun {
    CoverageRun {
        shared_surface_context: request.shared_surface_context.clone(),
        nodes: request.nodes.clone(),
        is_preview: request.is_preview,
        target_nodes: request.target_nodes.clone(),
        policy: request.policy,
        test_node: request.test_node.clone(),
        mode,
        merge_mode: DIRECTIONAL_MERGE_MODE,
        algorithm: request.algorithm,
        frequency_mhz: request.frequency_mhz,
        snr_threshold: -1e300,
        best_unit_threshold: -1e300,
        snr_good: request.snr_good,
        snr_fair: request.snr_fair,
        snr_marginal: request.snr_marginal,
        smooth_coverage_colors: request.smooth_coverage_colors,
        hex_resolution_m: request.hex_resolution_m,
        range_m: request.range_m,
        angular_resolution_deg: request.angular_resolution_deg,
        visible_bounds: request.visible_bounds,
        best_unit_palette: request.best_unit_palette.clone(),
        land_cover_config: request.land_cover_config.clone(),
        propagation: request.propagation.clone(),
        ambient_noise: request.ambient_noise.clone(),
        terrain: request.terrain.clone(),
        land_cover: request.land_cover.clone(),
        cache: request.cache.clone(),
        gpu: None,
        use_gpu_acceleration: false,
        lidar_storage: request.lidar_storage.clone(),
        cancel_flag: request.cancel_flag.clone(),
        version: request.version,
        is_height_study: request.is_height_study,
        study_budget: request.study_budget.clone(),
        on_budget_exceeded: None,
        on_missing_terrain: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn margins(values: &[(u32, f32)]) -> Vec<CoverageNodeMargin> {
        values
            .iter()
            .map(|&(node_index, fade_margin_db)| CoverageNodeMargin {
                node_index,
                fade_margin_db,
            })
            .collect()
    }
    #[test]
    fn different_best_sites_do_not_manufacture_two_way_service() {
        let (combined, raw) = same_site_margins(
            &margins(&[(0, 20.0), (1, -10.0)]),
            &margins(&[(0, -5.0), (1, 30.0)]),
        );
        assert_eq!(combined[0].fade_margin_db, -5.0);
        assert_eq!(combined[0].node_index, 0);
        assert_eq!(raw.len(), 2);
    }
    #[test]
    fn failed_and_missing_directions_remain_available_for_audit() {
        let (combined, raw) = same_site_margins(
            &margins(&[(0, -12.0), (1, 15.0)]),
            &margins(&[(0, 5.0), (2, 25.0)]),
        );
        assert_eq!(combined.len(), 1);
        assert_eq!(combined[0].fade_margin_db, -12.0);
        assert_eq!(raw[1].rx_margin_db, None);
        assert_eq!(raw[2].tx_margin_db, None);
    }
    #[test]
    fn ties_are_stable_by_site_index() {
        let (combined, _) = same_site_margins(
            &margins(&[(5, 10.0), (2, 10.0)]),
            &margins(&[(2, 10.0), (5, 10.0)]),
        );
        assert_eq!(combined[0].node_index, 2);
    }

    #[test]
    fn joint_coverage_matches_independent_directions_and_directional_caches() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRunPolicy};
        use crate::engine::{
            coverage_cache::CoverageCache,
            landcover::{LandCoverConfig, LandCoverManager},
            terrain::{TerrainManager, TerrainManagerConfig},
        };
        use crate::graph::models::NodeProfile;
        use crate::jobs::CoverageAlgorithm;
        use std::sync::{Mutex, atomic::AtomicU64};
        use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        encoder
            .new_image::<Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[120.0; 4])
            .unwrap();
        drop(encoder);
        // A class boundary through the serving site makes the modeled receiver noise vary
        // spatially, while keeping every profile and noise disc within one offline tile.
        let landcover_dir = directory.path().join("landcover");
        std::fs::create_dir_all(&landcover_dir).unwrap();
        let mut nlcd = TiffEncoder::new(
            std::fs::File::create(landcover_dir.join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        let pixels: Vec<u8> = (0..4)
            .flat_map(|_| (0..4000).map(|column| if column < 1000 { 41 } else { 24 }))
            .collect();
        nlcd.new_image::<tiff::encoder::colortype::Gray8>(4000, 4)
            .unwrap()
            .write_data(&pixels)
            .unwrap();
        drop(nlcd);
        let terrain = Arc::new(TerrainManager::with_config_prepared(
            Some(directory.path().into()),
            TerrainManagerConfig {
                enable_3dep: false,
                enable_3dep_s3_mirror: true,
                enable_glo30: false,
                enable_legacy_skadi_fallback: false,
                downloads_offline: true,
                ..Default::default()
            },
        ));
        let landcover = Arc::new(LandCoverManager::new(Some(
            directory.path().join("landcover"),
        )));
        let cache = Arc::new(Mutex::new(CoverageCache::new(directory.path())));
        let node = NodeProfile {
            id: 1,
            lat: 43.25,
            lon: -78.75,
            tx_power_dbm: Some(10.0),
            rx_sensitivity_dbm: Some(-110.0),
            coverage_resolution_m: 250.0,
            ..Default::default()
        }
        .resolve(None);
        let test = NodeProfile {
            tx_power_dbm: Some(30.0),
            rx_sensitivity_dbm: Some(-90.0),
            antenna_height_agl: Some(2.0),
            ..Default::default()
        }
        .resolve(None);
        let request = |mode| {
            let mut propagation = crate::engine::propagation::PropagationSettings::default();
            propagation.itm_dsm.land_cover_blobs = false;
            CoverageRun {
                shared_surface_context: Default::default(),
                nodes: vec![node.clone()],
                is_preview: false,
                target_nodes: None,
                policy: CoverageRunPolicy::Normal,
                test_node: test.clone(),
                mode,
                merge_mode: CoverageMergeMode::BestUnit,
                algorithm: CoverageAlgorithm::VertexGrid,
                frequency_mhz: 146.0,
                snr_threshold: -1000.0,
                best_unit_threshold: -1000.0,
                snr_good: 20.0,
                snr_fair: 10.0,
                snr_marginal: -1000.0,
                smooth_coverage_colors: false,
                hex_resolution_m: 250.0,
                range_m: 500.0,
                angular_resolution_deg: 10.0,
                visible_bounds: None,
                best_unit_palette: BEST_UNIT_PALETTE
                    .iter()
                    .map(|&(r, g, b, _)| (r, g, b, 80))
                    .collect(),
                land_cover_config: LandCoverConfig {
                    enabled: false,
                    ..Default::default()
                },
                propagation,
                ambient_noise: Default::default(),
                terrain: terrain.clone(),
                land_cover: landcover.clone(),
                cache: cache.clone(),
                gpu: None,
                use_gpu_acceleration: false,
                lidar_storage: Default::default(),
                cancel_flag: Arc::new(AtomicU64::new(1)),
                version: 1,
                is_height_study: false,
                study_budget: None,
                on_budget_exceeded: None,
                on_missing_terrain: None,
            }
        };
        let collect_with_probe = |run: CoverageRun, probe| {
            let two_way = run.mode == CoverageMode::TwoWayCoverage && !run.is_preview;
            let (sender, receiver) = sync_channel(4);
            let worker = std::thread::spawn(move || {
                run.run_with_range_probe(sender, Wake::noop(), probe);
            });
            let mut cells = HashMap::new();
            let mut finished = false;
            let mut solved_new_coverage = false;
            let mut grid_resolution = None;
            let mut busy_nodes = std::collections::HashSet::new();
            while let Ok(update) = receiver.recv_timeout(std::time::Duration::from_secs(30)) {
                if let Some((node_id, _, _)) = update.node_progress {
                    busy_nodes.insert(node_id);
                }
                if let Some(node_id) = update.finished_node {
                    busy_nodes.remove(&node_id);
                }
                if !update.hexes.is_empty() || update.is_finished {
                    assert!(
                        busy_nodes.is_empty(),
                        "coverage published results with progress badges for {busy_nodes:?}"
                    );
                    assert!(
                        update.grid_resolution_m.is_some(),
                        "coverage results report their effective grid resolution"
                    );
                }
                if let Some(resolution) = update.grid_resolution_m {
                    if let Some(previous) = grid_resolution {
                        assert_eq!(resolution, previous);
                    }
                    grid_resolution = Some(resolution);
                    for cell in &update.hexes {
                        let south = cell
                            .polygon
                            .iter()
                            .map(|p| p.0)
                            .fold(f64::INFINITY, f64::min);
                        let north = cell
                            .polygon
                            .iter()
                            .map(|p| p.0)
                            .fold(f64::NEG_INFINITY, f64::max);
                        let polygon_resolution =
                            (north - south) * crate::engine::site_finder::GRID_LAT_M_PER_DEG / 2.0;
                        assert!((polygon_resolution - resolution).abs() < 1e-6);
                    }
                } else {
                    assert!(update.hexes.is_empty() && !update.is_finished);
                }
                for cell in update.hexes {
                    if !cell.unavailable_offline && cell.color_rgba.3 != 0 {
                        assert_eq!(
                            cell.color_rgba.3, 255,
                            "visible RF coverage must be fully opaque at creation"
                        );
                    }
                    cells.insert(key(&cell).unwrap(), cell);
                }
                if update.is_finished && two_way {
                    let outcome = update.outcome.unwrap();
                    let receipt = outcome.service.unwrap();
                    assert_eq!(receipt.cells, cells.len());
                    assert_eq!(receipt.radius_m, grid_resolution.unwrap());
                    assert_eq!(receipt.version, update.version);
                    let missing = cells
                        .values()
                        .flat_map(|cell| &cell.best_unit.as_ref().unwrap().directional_margins)
                        .map(|path| {
                            usize::from(path.tx_margin_db.is_none())
                                + usize::from(path.rx_margin_db.is_none())
                        })
                        .sum::<usize>();
                    assert_eq!(missing, outcome.unavailable_paths);
                }
                finished |= update.is_finished;
                solved_new_coverage |= update.solved_new_coverage;
            }
            worker.join().unwrap();
            assert!(finished);
            (cells, grid_resolution.unwrap(), solved_new_coverage)
        };
        let collect = |run| collect_with_probe(run, None);
        use crate::engine::propagation::PropagationModel;
        for model in [
            PropagationModel::ItmLongleyRice,
            PropagationModel::ItuRP1812,
            PropagationModel::ItuRP1812Complete,
        ] {
            for algorithm in [
                CoverageAlgorithm::VertexGrid,
                CoverageAlgorithm::RadialSweep,
            ] {
                for complex in [false, true] {
                    let scenario = |mode| {
                        let mut run = request(mode);
                        run.propagation.model = model;
                        if model == PropagationModel::ItuRP1812Complete {
                            run.propagation.p1812_complete =
                                Some(crate::engine::p1812_complete::P1812Settings {
                                    delta_n_n_per_km: Some(50.0),
                                    sea_level_refractivity_n: Some(320.0),
                                    radio_climatic_zone: Some(
                                        crate::engine::p1812_complete::RadioClimaticZone::Inland,
                                    ),
                                    coast_distance_tx_km: Some(5.0),
                                    coast_distance_rx_km: Some(30.0),
                                    ..Default::default()
                                });
                        }
                        run.algorithm = algorithm;
                        run.angular_resolution_deg = 90.0;
                        if complex {
                            run.frequency_mhz = 30.0;
                            run.land_cover_config.enabled = true;
                            run.ambient_noise.atmospheric = Some(
                                crate::engine::atmospheric::AtmosphericNoiseSettings::prepared(
                                    1, 0,
                                ),
                            );
                            run.nodes[0].antenna_directional = true;
                            run.nodes[0].antenna_azimuth_deg = 70.0;
                            run.nodes[0].antenna_vertical_response = Some(
                                crate::graph::models::VerticalAntennaResponse::new(40.0, 30.0)
                                    .unwrap(),
                            );
                            run.nodes[0].antenna_pattern = Some(Arc::new(
                                serde_json::from_value(serde_json::json!({
                                    "name": "joint coverage pattern",
                                    "azimuth": [
                                        {"angle_deg": 0.0, "relative_gain_db": 0.0},
                                        {"angle_deg": 90.0, "relative_gain_db": -5.0},
                                        {"angle_deg": 180.0, "relative_gain_db": -20.0},
                                        {"angle_deg": 270.0, "relative_gain_db": -10.0}
                                    ],
                                    "elevation": [
                                        {"angle_deg": -90.0, "relative_gain_db": -30.0},
                                        {"angle_deg": 0.0, "relative_gain_db": 0.0},
                                        {"angle_deg": 90.0, "relative_gain_db": -30.0}
                                    ]
                                }))
                                .unwrap(),
                            ));
                            run.test_node.antenna_directional = true;
                            run.test_node.antenna_azimuth_deg = 210.0;
                            let mut other = run.nodes[0].clone();
                            other.id = 2;
                            other.lon += 0.0025;
                            other.tx_power_dbm += 7.0;
                            other.rx_sensitivity_dbm -= 5.0;
                            other.antenna_height_agl = 18.0;
                            other.coverage_range_m = Some(350.0);
                            run.nodes.push(other);
                        }
                        run
                    };
                    // The joint solve runs cold, before either reference direction exists.
                    let (tw, _, cold_solved) = collect(scenario(CoverageMode::TwoWayCoverage));
                    assert!(cold_solved);
                    let (repeat, _, repeat_solved) =
                        collect(scenario(CoverageMode::TwoWayCoverage));
                    assert!(
                        !repeat_solved,
                        "both directional cache entries should bypass solving: {model:?}/{algorithm:?}/complex={complex}"
                    );
                    let independent = |mode| {
                        let mut run = scenario(mode);
                        run.policy = CoverageRunPolicy::Recompute;
                        collect(run).0
                    };
                    let tx = independent(CoverageMode::TxCoverage);
                    let rx = independent(CoverageMode::RxCoverage);
                    assert!(!tw.is_empty());
                    assert_eq!(tw.len(), repeat.len());
                    for (key, cell) in &tw {
                        let tx_margins = tx
                            .get(key)
                            .and_then(|cell| cell.best_unit.as_ref())
                            .map_or(&[][..], |details| &details.margins);
                        let rx_margins = rx
                            .get(key)
                            .and_then(|cell| cell.best_unit.as_ref())
                            .map_or(&[][..], |details| &details.margins);
                        let (expected, directional) = same_site_margins(tx_margins, rx_margins);
                        let details = cell.best_unit.as_ref().unwrap();
                        assert_eq!(
                            details
                                .directional_margins
                                .iter()
                                // A single-direction map omits a site with no samples.
                                .filter(|path| path.tx_margin_db.is_some()
                                    || path.rx_margin_db.is_some())
                                .map(|margin| (
                                    margin.node_index,
                                    margin.tx_margin_db,
                                    margin.rx_margin_db
                                ))
                                .collect::<Vec<_>>(),
                            directional
                                .iter()
                                .map(|margin| (
                                    margin.node_index,
                                    margin.tx_margin_db,
                                    margin.rx_margin_db
                                ))
                                .collect::<Vec<_>>(),
                            "{model:?}/{algorithm:?}/complex={complex}"
                        );
                        assert_eq!(
                            details
                                .margins
                                .iter()
                                .map(|margin| (margin.node_index, margin.fade_margin_db))
                                .collect::<Vec<_>>(),
                            expected
                                .iter()
                                .map(|margin| (margin.node_index, margin.fade_margin_db))
                                .collect::<Vec<_>>()
                        );
                        assert_eq!(
                            cell.snr_db,
                            expected
                                .first()
                                .map_or(-300.0, |margin| margin.fade_margin_db as f64)
                        );
                        assert_eq!(cell.snr_db, repeat[key].snr_db);
                    }
                }
            }
        }
        for direction in [
            CoverageMode::TxCoverage,
            CoverageMode::RxCoverage,
            CoverageMode::TwoWayCoverage,
        ] {
            for question in [
                CoverageMergeMode::MaxFadeMargin,
                CoverageMergeMode::BestUnit,
                CoverageMergeMode::Redundancy,
                CoverageMergeMode::UniqueCoverage,
            ] {
                let mut run = request(direction);
                run.angular_resolution_deg = 90.0;
                run.merge_mode = question;
                let mut other = run.nodes[0].clone();
                other.id = 2;
                other.lon += 0.006;
                run.nodes.push(other);
                if question == CoverageMergeMode::UniqueCoverage {
                    run.target_nodes = Some(std::collections::HashSet::from([1]));
                }
                let (cells, _, _) = collect(run);
                assert!(
                    cells
                        .values()
                        .any(|cell| !cell.unavailable_offline && cell.color_rgba.3 == 255),
                    "expected visible, fully opaque coverage for {direction:?}/{question:?}"
                );
            }
        }
        assert!(
            std::fs::read_dir(directory.path().join("coverage"))
                .unwrap()
                .count()
                >= 2,
            "TX and RX use distinct cache identities"
        );

        // The matrix used 90-degree rays; this untouched 10-degree request has only
        // its TX entry seeded, so the joint pass must fill the missing RX entry.
        let (tx_only, _, tx_solved) = collect(request(CoverageMode::TxCoverage));
        assert!(tx_solved);
        let (probe, saturated) = std::sync::mpsc::channel();
        let (mixed, _, mixed_solved) =
            collect_with_probe(request(CoverageMode::TwoWayCoverage), Some(probe));
        assert!(mixed_solved);
        assert_eq!(saturated.try_iter().collect::<Vec<_>>(), [1]);
        let (probe, saturated) = std::sync::mpsc::channel();
        let (_, _, cached_solved) =
            collect_with_probe(request(CoverageMode::TwoWayCoverage), Some(probe));
        assert!(!cached_solved);
        assert_eq!(saturated.try_iter().collect::<Vec<_>>(), [1]);
        let (rx_after_joint, _, rx_solved) = collect(request(CoverageMode::RxCoverage));
        assert!(
            !rx_solved,
            "the joint pass preserves the standalone RX cache identity"
        );
        for (key, cell) in &mixed {
            assert_eq!(
                cell.snr_db,
                tx_only[key].snr_db.min(rx_after_joint[key].snr_db)
            );
        }

        // Preview budgets coarsen this requested grid. Joined results must
        // retain the directional workers' effective resolution, not 10 m.
        let mut preview = request(CoverageMode::TwoWayCoverage);
        preview.is_preview = true;
        preview.hex_resolution_m = 10.0;
        preview.algorithm = CoverageAlgorithm::RadialSweep;
        preview.angular_resolution_deg = 90.0;
        let (preview_cells, resolution, _) = collect(preview);
        assert!(!preview_cells.is_empty());
        assert!(resolution > 10.0, "the preview grid should be coarsened");

        let mut empty_preview = request(CoverageMode::TwoWayCoverage);
        empty_preview.is_preview = true;
        empty_preview.range_m = 0.0;
        let (empty_cells, resolution, _) = collect(empty_preview);
        assert!(empty_cells.is_empty());
        assert_eq!(resolution, 250.0);
    }
}
