use super::*;
use crate::app::units::UnitSystem;
use crate::engine::population::PopulationManager;
use crate::jobs::{BestUnitCoverage, CoverageNodeSummary};
use std::cell::RefCell;

include!("partition_oracle.rs");

/// Counts of cells and ids the code under test visited, used to prove per-site stats scan the
/// cell list once rather than once per caption. Thread-local via `WORK`; the `record_*`
/// functions are called from non-test code under `cfg(test)`.
#[derive(Default, Debug)]
struct Work {
    tally_visits: usize,
    partition_visits: usize,
    requested_visits: usize,
}
thread_local! {
    static WORK: RefCell<Work> = RefCell::default();
}
pub(crate) fn record_tally_visit() {
    WORK.with_borrow_mut(|work| work.tally_visits += 1);
}
pub(crate) fn record_partition_visit() {
    WORK.with_borrow_mut(|work| work.partition_visits += 1);
    PARTITION_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook();
        }
    });
}
pub(crate) fn record_requested_visit() {
    WORK.with_borrow_mut(|work| work.requested_visits += 1);
    REQUEST_HOOK.with_borrow_mut(|hook| {
        if let Some(hook) = hook {
            hook();
        }
    });
}
fn take_work() -> Work {
    WORK.with_borrow_mut(std::mem::take)
}

/// A tiny square cell on a deterministic grid. SNR cycles through finite, NaN and infinite
/// values and some cells use a bogus winner index, to exercise the odd inputs the oracle handles.
fn cell(index: usize, owner: Option<u32>) -> HexCell {
    let lat = 0.05 + (index % 20) as f64 * 0.04;
    let lon = 0.05 + (index / 20 % 20) as f64 * 0.04;
    let side = 0.0001 + (index % 11) as f64 * 0.000003;
    HexCell {
        polygon: vec![
            (lat, lon),
            (lat, lon + side),
            (lat + side, lon + side),
            (lat + side, lon),
        ],
        color_rgba: (1, 2, 3, if index.is_multiple_of(3) { 0 } else { 128 }),
        snr_db: [
            25.0,
            15.0,
            5.0,
            -5.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ][index % 7],
        unavailable_offline: index.is_multiple_of(19),
        best_unit: owner.map(|id| BestUnitCoverage {
            nodes: Arc::from(vec![CoverageNodeSummary {
                id,
                name: format!("site-{id}"),
            }]),
            winner_index: if index.is_multiple_of(23) { 255 } else { 0 },
            margins: vec![],
            directional_margins: vec![],
        }),
    }
}
fn cells(count: usize) -> Vec<HexCell> {
    (0..count)
        .map(|index| {
            let mut cell = cell(index, (index % 13 != 0).then_some(index as u32 % 7));
            if index % 17 == 0 {
                cell.polygon.clear();
            }
            cell
        })
        .collect()
}
fn legend(count: usize) -> LegendRequest {
    LegendRequest {
        style: LegendStyle::Callout,
        entries: (0..count)
            .map(|index| LegendEntry {
                lat: 0.0,
                lon: 0.0,
                lines: vec![format!("caption-{index}")],
            })
            .collect(),
        summary: Some(vec!["existing summary".into()]),
    }
}
fn stats(ids: Vec<u32>) -> CoverageStatsRequest {
    CoverageStatsRequest {
        detail: StatsDetail::TotalsWithShare,
        card: true,
        per_site: ids,
        thresholds: BandThresholds {
            good: 20.0,
            fair: 10.0,
            marginal: 0.0,
        },
        hex_res_m: 12.5,
        units: UnitSystem::Metric,
        population: None,
        free_space_centers: Arc::new(vec![(0.1, 0.1), (0.2, 0.2), (0.25, 0.35)]),
    }
}
fn equal_legends(actual: &LegendRequest, expected: &LegendRequest) {
    assert_eq!(actual.summary, expected.summary);
    assert_eq!(actual.entries.len(), expected.entries.len());
    for (actual, expected) in actual.entries.iter().zip(&expected.entries) {
        assert_eq!(actual.lines, expected.lines);
        assert_eq!(actual.lat.to_bits(), expected.lat.to_bits());
        assert_eq!(actual.lon.to_bits(), expected.lon.to_bits());
    }
}
fn population_fixture() -> (Arc<PopulationManager>, tempfile::TempDir) {
    use tiff::encoder::{TiffEncoder, colortype::Gray32Float};
    use tiff::tags::Tag;
    let directory = tempfile::tempdir().unwrap();
    for (country, factor) in [("usa", 1.0), ("can", 4.0)] {
        let path = directory
            .path()
            .join(format!("{country}_ppp_2020_UNadj_constrained.tif"));
        let mut encoder = TiffEncoder::new(std::fs::File::create(path).unwrap()).unwrap();
        let mut image = encoder.new_image::<Gray32Float>(64, 64).unwrap();
        image.rows_per_strip(64).unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelPixelScaleTag, &[1.0 / 64.0, 1.0 / 64.0, 0.0][..])
            .unwrap();
        image
            .encoder()
            .write_tag(Tag::ModelTiepointTag, &[0.0, 0.0, 0.0, 0.0, 1.0, 0.0][..])
            .unwrap();
        let data: Vec<f32> = (0..4096)
            .map(|i| {
                factor
                    * match i % 3 {
                        0 => 0.03125,
                        1 => 524288.0,
                        _ => (i % 97) as f32 + 0.1,
                    }
            })
            .collect();
        image.write_data(&data).unwrap();
    }
    let population = Arc::new(PopulationManager::with_sources(
        Some(directory.path().into()),
        vec![],
    ));
    assert!(population.load_cached_country("USA"));
    assert!(population.load_cached_country("CAN"));
    assert_eq!(population.loaded_raster_bounds().len(), 2);
    assert!(population.sum_population_from_centers_with_resolution(&[(0.2, 0.2)], 12.5) > 0.0);
    (population, directory)
}

#[test]
fn caption_owner_scans_do_not_multiply_by_caption_count() {
    let hexes: Vec<_> = (0..4096)
        .map(|index| cell(index, Some(index as u32 % 64)))
        .collect();
    let stats = stats((0..64).collect());
    let mut actual = legend(64);
    let mut expected = legend(64);
    legacy_apply(&stats, &hexes, &mut expected, None);
    take_work();
    apply_coverage_stats_cancellable(&stats, &hexes, &mut actual, None);
    equal_legends(&actual, &expected);
    let work = take_work();
    println!(
        "PA14 actual tally candidate visits={} partition visits={}; old baseline={}",
        work.tally_visits,
        work.partition_visits,
        65 * hexes.len()
    );
    assert!(
        work.tally_visits <= 2 * hexes.len(),
        "per-caption full scans persist: {work:?}"
    );
}

#[test]
fn all_stats_caption_lines_match_frozen_full_scan_oracle() {
    let hexes = cells(300);
    let (population, _directory) = population_fixture();
    let empty = Arc::new(PopulationManager::with_sources(
        Some(tempfile::tempdir().unwrap().path().into()),
        vec![],
    ));
    let mut comparisons = 0;
    for detail in StatsDetail::ALL {
        for units in [UnitSystem::Metric, UnitSystem::UsCustomary] {
            for card in [false, true] {
                for manager in [None, Some(empty.clone()), Some(population.clone())] {
                    for (ids, entry_count) in [
                        (vec![], 2),
                        (vec![0, 1, 0, 99], 6),
                        (vec![6, 2, 4, 5, 3], 3),
                    ] {
                        for control in [None, Some(crate::export_job::ExportControl::default())] {
                            let mut stats = stats(ids.clone());
                            stats.detail = detail;
                            stats.units = units;
                            stats.card = card;
                            stats.population = manager.clone();
                            let mut actual = legend(entry_count);
                            let mut expected = legend(entry_count);
                            legacy_apply(&stats, &hexes, &mut expected, control.as_ref());
                            apply_coverage_stats_cancellable(
                                &stats,
                                &hexes,
                                &mut actual,
                                control.as_ref(),
                            );
                            equal_legends(&actual, &expected);
                            comparisons += 1;
                        }
                    }
                }
            }
        }
    }
    println!("PA14 exact caption/summary comparisons={comparisons}");
}

fn tally_bits(tally: coverage_stats::CoverageTally) -> Vec<(u64, Option<u64>)> {
    tally
        .bands
        .into_iter()
        .chain([tally.total, tally.free_space])
        .map(|value| (value.area_km2.to_bits(), value.population.map(f64::to_bits)))
        .collect()
}

#[test]
fn raw_tally_bits_and_population_chunk_order_match_frozen_oracle() {
    let (population, _directory) = population_fixture();
    let mut comparisons = 0;
    for count in [0, 300, 3300] {
        let mut hexes = cells(count);
        // One owner has over 1024 accepted centers in the largest fixture.
        for cell in &mut hexes {
            if let Some(owner) = &mut cell.best_unit {
                owner.nodes = Arc::from(vec![CoverageNodeSummary {
                    id: 1,
                    name: "one".into(),
                }]);
            }
        }
        let stats = stats(vec![1, 1, 99]);
        let partitions = partition_owner_cells(&hexes, &stats.per_site, None).unwrap();
        for manager in [None, Some(population.as_ref())] {
            for control in [None, Some(crate::export_job::ExportControl::default())] {
                let expected = coverage_stats::partition_oracle::legacy_tally_cancellable(
                    &hexes,
                    |_| true,
                    &stats.free_space_centers,
                    stats.thresholds,
                    manager,
                    stats.hex_res_m,
                    control.as_ref(),
                );
                let actual = coverage_stats::tally_cancellable(
                    &hexes,
                    |_| true,
                    &stats.free_space_centers,
                    stats.thresholds,
                    manager,
                    stats.hex_res_m,
                    control.as_ref(),
                );
                assert_eq!(tally_bits(actual), tally_bits(expected));
                for id in [1, 99] {
                    let expected = coverage_stats::partition_oracle::legacy_tally_cancellable(
                        &hexes,
                        |cell| coverage_stats::cell_owner(cell) == Some(id),
                        &[],
                        stats.thresholds,
                        manager,
                        stats.hex_res_m,
                        control.as_ref(),
                    );
                    let owned = partitions.get(&id).map_or(&[][..], Vec::as_slice);
                    let actual = coverage_stats::tally_from_cells_cancellable(
                        owned.iter().copied(),
                        |_| true,
                        &[],
                        stats.thresholds,
                        manager,
                        stats.hex_res_m,
                        control.as_ref(),
                    );
                    assert_eq!(tally_bits(actual), tally_bits(expected));
                    comparisons += 1;
                }
            }
        }
    }
    assert_eq!(comparisons, 24);
    println!(
        "PA14 raw area/population bit comparisons={comparisons} site tallies plus12 whole-run tallies; 3300-cell fixture crosses1024 population chunks"
    );
}

type PartitionHook = Box<dyn FnMut()>;
thread_local! { static PARTITION_HOOK: RefCell<Option<PartitionHook>> = const { RefCell::new(None) }; }
thread_local! { static REQUEST_HOOK: RefCell<Option<PartitionHook>> = const { RefCell::new(None) }; }
struct HookGuard;
impl Drop for HookGuard {
    fn drop(&mut self) {
        PARTITION_HOOK.with_borrow_mut(|hook| *hook = None);
        REQUEST_HOOK.with_borrow_mut(|hook| *hook = None);
    }
}

#[test]
fn partitions_borrow_exact_original_order_and_only_captioned_owners() {
    let hexes = cells(300);
    take_work();
    let partitions = partition_owner_cells(&hexes, &[1, 1, 99], None).unwrap();
    let work = take_work();
    assert_eq!(work.partition_visits, hexes.len());
    assert_eq!(partitions.len(), 1);
    let actual = &partitions[&1];
    let expected: Vec<_> = hexes
        .iter()
        .filter(|cell| coverage_stats::cell_owner(cell) == Some(1))
        .collect();
    assert_eq!(actual.len(), expected.len());
    assert!(
        actual
            .iter()
            .zip(&expected)
            .all(|(a, b)| std::ptr::eq(*a, *b))
    );
    take_work();
    assert!(partition_owner_cells(&hexes, &[], None).unwrap().is_empty());
    assert_eq!(take_work().partition_visits, 0);
    let mut actual = legend(0);
    take_work();
    apply_coverage_stats_cancellable(&stats(vec![1, 2, 3]), &hexes, &mut actual, None);
    assert_eq!(
        take_work().partition_visits,
        0,
        "zip's empty side must avoid partitioning"
    );
}

#[test]
fn cancellation_is_checked_on_ownerless_partition_rows() {
    let hexes: Vec<_> = (0..10000).map(|index| cell(index, None)).collect();
    let control = crate::export_job::ExportControl::default();
    let cancel = control.clone();
    let mut rows = 0;
    let _guard = HookGuard;
    PARTITION_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            rows += 1;
            if rows == 37 {
                cancel.cancel();
            }
        }))
    });
    take_work();
    assert!(partition_owner_cells(&hexes, &[1], Some(&control)).is_none());
    assert_eq!(take_work().partition_visits, 37);
    assert!(control.canceled());
}

#[test]
fn cancellation_stops_caption_identity_inventory_before_cell_work() {
    let requested: Vec<_> = (0..10000).collect();
    let hexes = cells(300);
    let control = crate::export_job::ExportControl::default();
    let cancel = control.clone();
    let mut ids = 0;
    let _guard = HookGuard;
    REQUEST_HOOK.with_borrow_mut(|hook| {
        *hook = Some(Box::new(move || {
            ids += 1;
            if ids == 37 {
                cancel.cancel();
            }
        }))
    });
    take_work();
    assert!(partition_owner_cells(&hexes, &requested, Some(&control)).is_none());
    let work = take_work();
    assert_eq!(work.requested_visits, 37);
    assert_eq!(work.partition_visits, 0);
    take_work();
    assert!(partition_owner_cells(&hexes, &requested, Some(&control)).is_none());
    let work = take_work();
    assert_eq!(
        work.requested_visits, 0,
        "pre-canceled job must not walk captions"
    );
    assert_eq!(work.partition_visits, 0);
}
