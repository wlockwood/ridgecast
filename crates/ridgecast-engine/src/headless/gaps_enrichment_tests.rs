//! PC06 regressions: both report paths receive one captured clustering result.
//! HashMap traversal is intentionally not stabilized by either the tests or production.

use super::*;
use crate::engine::population::PopulationManager;
use crate::graph::{models::NodeProfile, routing::MeshNetwork};
use crate::headless::{CoverageId, SessionId};
use crate::jobs::{CoverageMergeMode, HexCell};
use std::cell::RefCell;

// Frozen pre-PC06 report path from 081f345aeeea6ac70588462b5efa465194082bea.
// Only the population dependency and captured-cluster input are substituted.
include!("gaps_enrichment_oracle.rs");

#[derive(Debug, Default)]
struct EnrichmentWork {
    clusters: Vec<Vec<usize>>,
    nearest_node_evaluations: usize,
    population_calls: usize,
    population_centers: usize,
}

// Thread-local so parallel tests do not see each other's counts; the `record_*` hooks are
// called from `build_gap` under `cfg(test)` only.
thread_local! {
    static WORK: RefCell<EnrichmentWork> = RefCell::default();
}

pub(super) fn record_gap(cluster: &[AreaCell]) {
    WORK.with_borrow_mut(|work| {
        work.clusters
            .push(cluster.iter().map(|cell| cell.index).collect());
    });
}

pub(super) fn record_node() {
    WORK.with_borrow_mut(|work| work.nearest_node_evaluations += 1);
}

pub(super) fn record_population(centers: usize) {
    WORK.with_borrow_mut(|work| {
        work.population_calls += 1;
        work.population_centers += centers;
    });
}

fn take_work() -> EnrichmentWork {
    WORK.with_borrow_mut(std::mem::take)
}

fn population_fixture(loaded: bool) -> (PopulationManager, tempfile::TempDir) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let directory = tempfile::tempdir().unwrap();
    if loaded {
        let path = directory.path().join("usa_ppp_2020_UNadj_constrained.tif");
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(1024, 128).unwrap();
        // One strip removes unrelated random chunk-summation order from the oracle.
        image.rows_per_strip(128).unwrap();
        image
            .encoder()
            .write_tag(
                Tag::ModelPixelScaleTag,
                &[1.0 / 1024.0, 1.0 / 128.0, 0.0][..],
            )
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0][..])
            .unwrap();
        let data: Vec<f32> = (0..1024 * 128)
            .map(|index| match index % 3 {
                0 => 0.03125,
                1 => 524_288.0,
                _ => (index % 97) as f32 + 0.1,
            })
            .collect();
        image.write_data(&data).unwrap();
    }
    let population = PopulationManager::with_sources(Some(directory.path().into()), vec![]);
    assert!(population.sources().is_empty());
    if loaded {
        assert!(population.load_cached_country("USA"));
    }
    assert_eq!(population.has_loaded_data(), loaded);
    assert!(!population.is_loading_data());
    (population, directory)
}

fn session(enabled_nodes: usize) -> Session {
    let mut mesh = MeshNetwork::new();
    for index in 0..enabled_nodes + 1 {
        mesh.add_node(NodeProfile {
            id: index as NodeId + 1,
            name: format!("node-{index}"),
            // The first two enabled nodes are co-located to exercise nearest ties.
            lat: 0.25 + index.saturating_sub(1) as f64 * 0.02,
            lon: 0.5,
            enabled: index < enabled_nodes,
            ..Default::default()
        });
    }
    Session {
        id: SessionId::from_client_string("pc06"),
        origin: None,
        migrated_on_load: false,
        dirty: false,
        mesh,
        solve_generation: 0,
    }
}

fn area() -> Bounds {
    Bounds {
        min_lat: 0.0,
        max_lat: 1.0,
        min_lon: 0.0,
        max_lon: 1.0,
    }
}

fn cell(lat: f64, lon: f64, margin: f64, missing: bool) -> HexCell {
    HexCell {
        polygon: vec![(lat, lon), (lat, lon)],
        color_rgba: (11, 22, 33, 44),
        snr_db: margin,
        unavailable_offline: missing,
        best_unit: None,
    }
}

fn coverage(sizes: &[usize], extent: Option<Bounds>) -> CoverageArtifact {
    let mut cells = Vec::new();
    for (ordinal, &size) in sizes.iter().enumerate() {
        for member in 0..size {
            cells.push(cell(
                0.1 + ordinal as f64 * 0.02,
                0.4 + member as f64 * 50.0 / 111_320.0,
                -0.125 - ordinal as f64 * 0.2 - member as f64 * 0.3,
                false,
            ));
        }
    }
    cells.push(cell(0.8, 0.8, 10.0, false));
    cells.push(cell(0.9, 0.9, -999.0, true));
    cells.push(cell(2.0, 2.0, -50.0, false)); // Outside the requested area.
    CoverageArtifact {
        id: CoverageId::placeholder(),
        session_id: SessionId::from_client_string("pc06"),
        cells,
        resolution_m: 50.0,
        range_m: 8_000.0,
        snr_good: 20.0,
        snr_fair: 10.0,
        snr_marginal: 0.0,
        merge_mode: CoverageMergeMode::BestUnit,
        node_ids: vec![1],
        created_unix: 0,
        bounds: extent,
        provenance: None,
    }
}

fn assert_bounds_bits(actual: Bounds, expected: Bounds) {
    assert_eq!(actual.min_lat.to_bits(), expected.min_lat.to_bits());
    assert_eq!(actual.max_lat.to_bits(), expected.max_lat.to_bits());
    assert_eq!(actual.min_lon.to_bits(), expected.min_lon.to_bits());
    assert_eq!(actual.max_lon.to_bits(), expected.max_lon.to_bits());
}

fn assert_report_bits(actual: &GapReport, expected: &GapReport) {
    // The serialized comparison additionally catches future fields not listed below.
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_bounds_bits(actual.area, expected.area);
    assert_eq!(
        actual.threshold_db.to_bits(),
        expected.threshold_db.to_bits()
    );
    assert_eq!(actual.served_cells, expected.served_cells);
    assert_eq!(actual.weak_cells, expected.weak_cells);
    assert_eq!(actual.no_data_cells, expected.no_data_cells);
    assert_eq!(
        actual.served_percent.map(f64::to_bits),
        expected.served_percent.map(f64::to_bits)
    );
    assert_eq!(
        actual.served_area_km2.to_bits(),
        expected.served_area_km2.to_bits()
    );
    assert_eq!(
        actual.weak_area_km2.to_bits(),
        expected.weak_area_km2.to_bits()
    );
    assert_eq!(
        actual.population_in_gaps.map(f64::to_bits),
        expected.population_in_gaps.map(f64::to_bits)
    );
    assert_eq!(
        actual.area_partly_unevaluated,
        expected.area_partly_unevaluated
    );
    assert_eq!(actual.notes, expected.notes);
    assert_eq!(actual.summary, expected.summary);
    assert_eq!(actual.gaps.len(), expected.gaps.len());
    for (actual, expected) in actual.gaps.iter().zip(&expected.gaps) {
        assert_eq!(actual.rank, expected.rank);
        assert_eq!(actual.cell_count, expected.cell_count);
        assert_eq!(actual.center_lat.to_bits(), expected.center_lat.to_bits());
        assert_eq!(actual.center_lon.to_bits(), expected.center_lon.to_bits());
        assert_eq!(actual.area_km2.to_bits(), expected.area_km2.to_bits());
        assert_eq!(
            actual.population.map(f64::to_bits),
            expected.population.map(f64::to_bits)
        );
        assert_eq!(
            actual.best_margin_db.map(f64::to_bits),
            expected.best_margin_db.map(f64::to_bits)
        );
        assert_eq!(
            actual.worst_margin_db.map(f64::to_bits),
            expected.worst_margin_db.map(f64::to_bits)
        );
        assert_eq!(actual.nearest_node, expected.nearest_node);
        assert_eq!(
            actual.nearest_node_distance_m.map(f64::to_bits),
            expected.nearest_node_distance_m.map(f64::to_bits)
        );
        assert_bounds_bits(actual.bounds, expected.bounds);
    }
}

fn captured(coverage: &CoverageArtifact, threshold: f64) -> Vec<Vec<AreaCell>> {
    cluster_weak(
        &cells_inside(coverage, area(), threshold),
        coverage.resolution_m,
    )
}

fn compare_reports(
    population: &PopulationManager,
    session: &Session,
    coverage: &CoverageArtifact,
    raw: &[Vec<AreaCell>],
) -> (GapReport, EnrichmentWork, EnrichmentWork) {
    take_work();
    // Candidate runs first so the first comparison exercises cold raster reads.
    let actual = find_gaps_with_clusters(population, session, coverage, area(), 0.0, |_, _| {
        raw.to_vec()
    })
    .unwrap();
    let after = take_work();
    let expected =
        legacy_find_gaps(population, session, coverage, area(), 0.0, raw.to_vec()).unwrap();
    let before = take_work();
    assert_report_bits(&actual, &expected);
    (actual, before, after)
}

#[test]
fn full_reports_match_same_raw_clusters_cold_and_warm() {
    let shapes = [
        vec![],
        vec![3],
        vec![1, 4, 2, 3, 1, 4, 2, 3, 1],
        vec![2; 10],
        vec![2; 14],
        (0..24).map(|i| i % 4 + 1).collect(),
    ];
    let extents = [
        Some(area()),
        Some(Bounds {
            max_lat: 0.75,
            ..area()
        }),
        None,
    ];
    let mut comparisons = 0;
    for loaded in [false, true] {
        for enabled in [0, 7] {
            let session = session(enabled);
            for shape in &shapes {
                for extent in extents {
                    // Separate fixtures ensure each case starts cold, then repeats warm.
                    let (population, _directory) = population_fixture(loaded);
                    let coverage = coverage(shape, extent);
                    let raw = captured(&coverage, 0.0);
                    assert_eq!(
                        raw.len(),
                        shape.len(),
                        "fixture must have the requested distinct patches"
                    );
                    for _ in 0..2 {
                        let (report, _, _) =
                            compare_reports(&population, &session, &coverage, &raw);
                        assert_eq!(report.weak_cells, shape.iter().sum::<usize>());
                        assert_eq!(report.served_cells, 1);
                        assert_eq!(report.no_data_cells, 1);
                        if !shape.is_empty() {
                            // Preserve existing missing-population behavior: Some(0.0).
                            assert_eq!(report.population_in_gaps.unwrap() > 0.0, loaded);
                        } else {
                            assert_eq!(report.population_in_gaps, None);
                        }
                        comparisons += 1;
                    }
                }
            }
        }
    }
    assert_eq!(comparisons, 144);
    println!("PC06 complete same-cluster report comparisons: {comparisons}");
}

#[test]
fn discarded_clusters_do_not_run_enrichment() {
    let sizes: Vec<_> = (0..24).map(|i| i % 4 + 1).collect();
    let coverage = coverage(&sizes, None);
    let raw = captured(&coverage, 0.0);
    assert_eq!(raw.len(), 24);
    let (population, _directory) = population_fixture(true);
    let (report, before, after) = compare_reports(&population, &session(7), &coverage, &raw);
    println!(
        "PC06 executed enrichment: clusters {} -> {}, nearest-node evaluations {} -> {}, population calls {} -> {}, population centers {} -> {}",
        before.clusters.len(),
        after.clusters.len(),
        before.nearest_node_evaluations,
        after.nearest_node_evaluations,
        before.population_calls,
        after.population_calls,
        before.population_centers,
        after.population_centers
    );
    assert_eq!(before.clusters.len(), 24);
    assert_eq!(before.nearest_node_evaluations, 168);
    assert_eq!(before.population_calls, 24);
    assert_eq!(before.population_centers, 60);
    assert_eq!(
        after.clusters.len(),
        10,
        "discarded clusters must never enter build_gap"
    );
    assert_eq!(after.nearest_node_evaluations, 70);
    assert_eq!(after.population_calls, 10);
    assert_eq!(after.population_centers, 36);
    let mut retained = raw.clone();
    retained.sort_by_key(|cluster| std::cmp::Reverse(cluster.len()));
    let retained: Vec<Vec<usize>> = retained
        .into_iter()
        .take(10)
        .map(|cluster| cluster.into_iter().map(|cell| cell.index).collect())
        .collect();
    assert_eq!(
        after.clusters, retained,
        "stable ties and every internal cell traversal must survive"
    );
    assert_eq!(report.weak_cells, 60);
    assert!(
        report
            .notes
            .iter()
            .any(|note| note == "24 distinct weak spots were found; the 10 largest are listed.")
    );
    assert!(report.summary.contains("24"));
}

#[test]
fn exported_gap_cells_keep_every_cluster_and_original_payload() {
    let sizes: Vec<_> = (0..24).map(|i| i % 4 + 1).collect();
    let coverage = coverage(&sizes, Some(area()));
    let exported = gap_cells(&coverage, area(), 0.0).unwrap();
    assert_eq!(exported.len(), 60);
    let mut ranks = std::collections::BTreeMap::<usize, usize>::new();
    let mut centers = Vec::new();
    for ranked in exported {
        *ranks.entry(ranked.gap_rank).or_default() += 1;
        let original = coverage
            .cells
            .iter()
            .find(|cell| cell.polygon == ranked.cell.polygon)
            .unwrap();
        assert_eq!(ranked.cell.snr_db.to_bits(), original.snr_db.to_bits());
        assert_eq!(ranked.cell.color_rgba, original.color_rgba);
        assert_eq!(
            ranked.cell.unavailable_offline,
            original.unavailable_offline
        );
        assert_eq!(
            serde_json::to_value(&ranked.cell.best_unit).unwrap(),
            serde_json::to_value(&original.best_unit).unwrap()
        );
        let (lat, lon) = ranked.cell.center();
        centers.push((lat.to_bits(), lon.to_bits()));
    }
    assert_eq!(
        ranks.keys().copied().collect::<Vec<_>>(),
        (1..=24).collect::<Vec<_>>()
    );
    let mut sorted_sizes = sizes;
    sorted_sizes.sort_by_key(|size| std::cmp::Reverse(*size));
    assert_eq!(ranks.values().copied().collect::<Vec<_>>(), sorted_sizes);
    let mut expected: Vec<_> = cells_inside(&coverage, area(), 0.0)
        .into_iter()
        .filter(|cell| cell.verdict == CellVerdict::Weak)
        .map(|cell| (cell.lat.to_bits(), cell.lon.to_bits()))
        .collect();
    centers.sort_unstable();
    expected.sort_unstable();
    assert_eq!(centers, expected);
}

#[test]
fn empty_unknown_and_error_reports_match_legacy_without_enrichment() {
    let (population, _directory) = population_fixture(false);
    let session = session(2);
    for missing in [false, true] {
        let mut coverage = coverage(&[], None);
        coverage.cells = vec![cell(0.5, 0.5, 10.0, missing)];
        let (report, before, after) = compare_reports(&population, &session, &coverage, &[]);
        assert!(before.clusters.is_empty() && after.clusters.is_empty());
        assert_eq!(report.population_in_gaps, None);
        assert_eq!(report.served_percent, (!missing).then_some(100.0));
        assert!(report.summary.contains(if missing {
            "Nothing here was evaluated"
        } else {
            "No weak spots"
        }));
    }
    let mut empty = coverage(&[], Some(area()));
    empty.cells.clear();
    let coverage = coverage(&[1], Some(area()));
    for (artifact, bounds) in [
        (&empty, area()),
        (
            &coverage,
            Bounds {
                min_lat: 3.0,
                max_lat: 4.0,
                ..area()
            },
        ),
        (
            &coverage,
            Bounds {
                min_lat: 2.0,
                ..area()
            },
        ),
    ] {
        take_work();
        let old =
            legacy_find_gaps(&population, &session, artifact, bounds, 0.0, vec![]).unwrap_err();
        let new = find_gaps_with_clusters(&population, &session, artifact, bounds, 0.0, |_, _| {
            panic!("invalid requests must not cluster")
        })
        .unwrap_err();
        assert_eq!(new, old);
        assert!(take_work().clusters.is_empty());
    }
}
