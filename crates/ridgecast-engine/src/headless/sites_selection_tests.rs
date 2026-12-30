//! PC08 compares the real selection and public outcome against the former full sort.
use super::*;
use crate::engine::site_assumptions::{
    EvaluatedSiteOrigin, SiteOriginReference, SiteScanAssumptions,
};
use crate::headless::jobs::{JobState, JobStore};
use std::cell::RefCell;

include!("sites_selection_oracle.rs");

#[derive(Debug, Default)]
struct SelectionWork {
    raw_rows: usize,
    score_comparisons: usize,
    sorted_rows: usize,
    partition_rows: usize,
}

// Per-thread counters, so parallel tests do not see each other's work. `select_candidates`
// calls the `record_*` hooks under `cfg(test)`; tests drain them with `take_work`.
thread_local! {
    static WORK: RefCell<SelectionWork> = RefCell::default();
}

pub(super) fn record_row() {
    WORK.with_borrow_mut(|work| work.raw_rows += 1);
}
pub(super) fn record_comparison() {
    WORK.with_borrow_mut(|work| work.score_comparisons += 1);
}
pub(super) fn record_sort(rows: usize) {
    WORK.with_borrow_mut(|work| work.sorted_rows += rows);
}
pub(super) fn record_partition(rows: usize) {
    WORK.with_borrow_mut(|work| work.partition_rows += rows);
}
fn take_work() -> SelectionWork {
    WORK.with_borrow_mut(std::mem::take)
}

/// A result for `place` (places 1e-5 degrees apart, so distinct after 1e-6 rounding) whose
/// other fields derive from `id`, so a swapped or dropped row shows up in a bitwise compare.
fn result(id: usize, place: usize, score: f32) -> SiteFinderResult {
    let lat = 47.0 + place as f64 * 0.00001;
    let lon = -122.0 - place as f64 * 0.00001;
    SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: (!id.is_multiple_of(3)).then_some(EvaluatedSiteOrigin {
                lat: lat + 0.00000001,
                lon: lon - 0.00000001,
                elevation_m: id as f64 * 0.125 - 30.0,
                reference: [
                    SiteOriginReference::Terrain,
                    SiteOriginReference::AverageTerrain,
                    SiteOriginReference::CanopyTop,
                ][id % 3],
            }),
        }),
        lat,
        lon,
        score,
        base_score: id as f32 + 0.125,
        count_good: (id % 11) as u32,
        count_fair: (id % 13) as u32,
        count_marg: (id % 17) as u32,
        count_none: (id % 19) as u32,
        count_unavailable: (id % 23) as u32,
        resolution_m: 50.0 + id as f64 * 0.01,
    }
}

fn search(keep_best: usize) -> SiteSearch {
    let mut search = SiteSearch::new(Bounds::around(47.669, -122.384, 4_000.0), 915.0);
    search.keep_best = keep_best;
    search.grade_by_population = true;
    search.factor_in_noise = true;
    search.water_weight = 0.3;
    search.existing_coverage = Some(ExistingCoverageSource {
        points: std::sync::Arc::new(vec![(47.669, -122.384, 12.0)]),
        resolution_m: 75.0,
        cutoff_db: 7.0,
    });
    search
}

fn assumptions(search: &SiteSearch) -> SiteScanAssumptions {
    SiteScanAssumptions {
        version: 1,
        radio: search.radio.clone(),
        propagation: Default::default(),
        land_cover: Default::default(),
        ambient_noise: search.ambient_noise.clone(),
        terrain_sources: serde_json::json!({"fixture": "local-channel"}),
        placement: None,
        water_source_identity: None,
        population_sources: vec![],
        bounds: search.bounds.as_engine_tuple(),
        frequency_mhz: search.frequency_mhz,
        range_m: search.range_m,
        resolution_m: search.resolution_m,
        thresholds_db: [
            search.snr_good_db,
            search.snr_fair_db,
            search.snr_marginal_db,
        ],
        sampling: search.sample_mode,
        use_land_cover_clutter: search.use_land_cover_clutter,
        grade_by_population: search.grade_by_population,
        target_points: None,
        exclude_fully_water: true,
        factor_in_noise: search.factor_in_noise,
        water_weight: search.water_weight,
        coastline_attenuation: true,
        coastline_falloff_m: 321.0,
        backend: "fixture-backend".into(),
        coverage_exclusion: Some("retained coverage".into()),
        coverage_cutoff_db: None,
        cluster_jealousy: 0.3,
        cluster_radius: 4,
        refinement_depth: 2,
        data_availability: "local fixture; no providers".into(),
    }
}

fn assert_origin_bits(actual: Option<EvaluatedSiteOrigin>, expected: Option<EvaluatedSiteOrigin>) {
    match (actual, expected) {
        (None, None) => {}
        (Some(actual), Some(expected)) => {
            assert_eq!(actual.lat.to_bits(), expected.lat.to_bits());
            assert_eq!(actual.lon.to_bits(), expected.lon.to_bits());
            assert_eq!(actual.elevation_m.to_bits(), expected.elevation_m.to_bits());
            assert_eq!(actual.reference, expected.reference);
        }
        other => panic!("origin availability changed: {other:?}"),
    }
}

fn assert_raw_bits(actual: &SiteFinderResult, expected: &SiteFinderResult) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_origin_bits(actual.evaluated_origin, expected.evaluated_origin);
    assert_eq!(actual.lat.to_bits(), expected.lat.to_bits());
    assert_eq!(actual.lon.to_bits(), expected.lon.to_bits());
    assert_eq!(actual.score.to_bits(), expected.score.to_bits());
    assert_eq!(actual.base_score.to_bits(), expected.base_score.to_bits());
    assert_eq!(actual.count_good, expected.count_good);
    assert_eq!(actual.count_fair, expected.count_fair);
    assert_eq!(actual.count_marg, expected.count_marg);
    assert_eq!(actual.count_none, expected.count_none);
    assert_eq!(actual.count_unavailable, expected.count_unavailable);
    assert_eq!(
        actual.resolution_m.to_bits(),
        expected.resolution_m.to_bits()
    );
}

fn assert_outcome_bits(actual: &SiteSearchOutcome, expected: &SiteSearchOutcome) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap()
    );
    assert_eq!(actual.scan_assumptions, expected.scan_assumptions);
    assert_eq!(
        actual.bounds.min_lat.to_bits(),
        expected.bounds.min_lat.to_bits()
    );
    assert_eq!(
        actual.bounds.max_lat.to_bits(),
        expected.bounds.max_lat.to_bits()
    );
    assert_eq!(
        actual.bounds.min_lon.to_bits(),
        expected.bounds.min_lon.to_bits()
    );
    assert_eq!(
        actual.bounds.max_lon.to_bits(),
        expected.bounds.max_lon.to_bits()
    );
    assert_eq!(actual.distinct_candidates, expected.distinct_candidates);
    assert_eq!(
        actual.resolution_m.to_bits(),
        expected.resolution_m.to_bits()
    );
    assert_eq!(actual.range_m.to_bits(), expected.range_m.to_bits());
    assert_eq!(
        actual.frequency_mhz.to_bits(),
        expected.frequency_mhz.to_bits()
    );
    assert_eq!(actual.cells_evaluated, expected.cells_evaluated);
    assert_eq!(actual.assumptions, expected.assumptions);
    assert_eq!(actual.stopped_early, expected.stopped_early);
    assert_eq!(actual.summary, expected.summary);
    assert_eq!(actual.candidates.len(), expected.candidates.len());
    for (actual, expected) in actual.candidates.iter().zip(&expected.candidates) {
        assert_origin_bits(actual.evaluated_origin, expected.evaluated_origin);
        assert_eq!(actual.rank, expected.rank);
        assert_eq!(actual.lat.to_bits(), expected.lat.to_bits());
        assert_eq!(actual.lon.to_bits(), expected.lon.to_bits());
        assert_eq!(actual.score.to_bits(), expected.score.to_bits());
        assert_eq!(actual.cells_good, expected.cells_good);
        assert_eq!(actual.cells_fair, expected.cells_fair);
        assert_eq!(actual.cells_marginal, expected.cells_marginal);
        assert_eq!(actual.cells_none, expected.cells_none);
        assert_eq!(actual.cells_unavailable, expected.cells_unavailable);
        assert_eq!(
            actual.covered_fraction.to_bits(),
            expected.covered_fraction.to_bits()
        );
        assert_eq!(
            actual.resolution_m.to_bits(),
            expected.resolution_m.to_bits()
        );
    }
}

fn compare_selection(raw: &[SiteFinderResult], keep: usize) -> SelectionWork {
    let (expected_count, expected, _) = legacy_selection(raw, keep);
    take_work();
    let (count, actual) = select_candidates(raw, keep);
    let work = take_work();
    assert_eq!(count, expected_count);
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.into_iter().zip(&expected) {
        assert_raw_bits(actual, expected);
        assert!(
            raw.iter().any(|original| std::ptr::eq(actual, original)),
            "selected payload must borrow its original input"
        );
    }
    work
}

/// Deterministic xorshift shuffle, so the arrival order (and therefore tie-breaking) is
/// reproducible without a random-number dependency.
fn shuffle(results: &mut [SiteFinderResult], mut state: u64) {
    for index in (1..results.len()).rev() {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        results.swap(index, state as usize % (index + 1));
    }
}

fn repeated_results(places: usize, rounds: usize) -> Vec<SiteFinderResult> {
    let mut raw: Vec<_> = (0..places * rounds)
        .map(|index| result(index, index % places, ((index * 37) % 997) as f32 * 0.125))
        .collect();
    shuffle(&mut raw, 0x1234_abcd_5678_9876);
    raw
}

#[test]
fn representatives_keep_highest_scores_and_earliest_exact_ties() {
    let raw = vec![
        result(1, 1, 2.0),
        result(2, 1, 4.0),
        result(3, 1, 3.0),
        result(4, 1, 4.0),
        result(5, 2, 4.0),
        result(6, 3, 4.0),
        result(7, 2, 1.0),
    ];
    let (distinct, selected) = select_candidates(&raw, 200);
    assert_eq!(distinct, 3);
    assert_eq!(
        selected
            .iter()
            .map(|r| r.base_score.to_bits())
            .collect::<Vec<_>>(),
        [2.125f32, 5.125, 6.125].map(f32::to_bits)
    );
    compare_selection(&raw, 200);
}

#[test]
fn score_total_order_preserves_nan_payloads_infinities_and_signed_zero() {
    let scores = [
        f32::from_bits(0xffc0_0002),
        f32::NEG_INFINITY,
        -0.0,
        0.0,
        f32::INFINITY,
        f32::from_bits(0x7f80_0001),
        f32::from_bits(0x7fc0_0001),
        f32::from_bits(0x7fc0_0002),
        f32::from_bits(0xff80_0001),
        -3.0,
        3.0,
    ];
    let raw: Vec<_> = scores
        .into_iter()
        .enumerate()
        .map(|(i, score)| result(i, i, score))
        .collect();
    for keep in [0, 1, 2, 7, 11, 200, usize::MAX] {
        compare_selection(&raw, keep);
    }
    let duplicates = vec![
        result(1, 1, -0.0),
        result(2, 1, 0.0),
        result(3, 1, -0.0),
        result(4, 2, scores[6]),
        result(5, 2, scores[6]),
        result(6, 2, scores[7]),
        result(7, 3, scores[0]),
        result(8, 3, f32::NEG_INFINITY),
    ];
    let (distinct, selected) = select_candidates(&duplicates, 200);
    assert_eq!(distinct, 3);
    assert_eq!(
        selected
            .iter()
            .map(|r| r.base_score.to_bits())
            .collect::<Vec<_>>(),
        [6.125f32, 2.125, 8.125].map(f32::to_bits)
    );
    compare_selection(&duplicates, 200);
}

#[test]
fn exact_rounded_coordinate_keys_keep_boundary_and_saturating_cast_behavior() {
    let coordinates = [
        (-0.0000005001, 0.0),
        (-0.0000005, -0.0),
        (-0.0000004999, 0.0),
        (0.0000004999, -0.0),
        (0.0000005, 0.0),
        (0.0000005001, 0.0),
        (0.0, -0.0000005),
        (-0.0, 0.0000005),
        (f64::NAN, 0.0),
        (f64::INFINITY, 0.0),
        (f64::NEG_INFINITY, 0.0),
        (f64::MAX, 0.0),
        (-f64::MAX, 0.0),
    ];
    let raw: Vec<_> = coordinates
        .into_iter()
        .enumerate()
        .map(|(i, (lat, lon))| SiteFinderResult {
            lat,
            lon,
            ..result(i, i, i as f32)
        })
        .collect();
    let (distinct, _) = select_candidates(&raw, 200);
    assert_eq!(distinct, 7);
    for keep in [0, 1, 7, 8, 200] {
        compare_selection(&raw, keep);
    }
}

#[test]
fn complete_public_outcomes_match_legacy_for_limits_ties_and_partial_runs() {
    let mut fixtures = vec![
        vec![],
        vec![result(0, 0, 0.0)],
        vec![result(1, 1, 1.0), result(2, 1, 2.0), result(3, 1, 1.5)],
        vec![result(1, 1, 3.0), result(2, 1, 2.0), result(3, 1, 1.0)],
        (0..257).map(|i| result(i, i, 1.0)).collect(),
        (0..33)
            .map(|i| {
                result(
                    i,
                    i % 4,
                    f32::from_bits(
                        [
                            0xffc0_0001,
                            0xff80_0001,
                            0xff80_0000,
                            0x8000_0000,
                            0,
                            0x7f80_0000,
                            0x7f80_0001,
                            0x7fc0_0001,
                        ][i % 8],
                    ),
                )
            })
            .collect(),
    ];
    for count in [1, 15, 199, 200, 201, 513] {
        fixtures.push(repeated_results(count, 4));
    }
    let mut comparisons = 0;
    for raw in &fixtures {
        for keep in [0, 1, 2, 15, 199, 200, 201, usize::MAX] {
            compare_selection(raw, keep);
            let search = search(keep);
            for stopped in [false, true] {
                let metadata = (!stopped).then(|| assumptions(&search));
                let actual = build_search_outcome(&search, raw, 7_321, metadata.clone(), stopped);
                let expected = legacy_outcome(&search, raw, 7_321, metadata, stopped);
                assert_outcome_bits(&actual, &expected);
                comparisons += 1;
            }
        }
    }
    assert_eq!(comparisons, 192);
    println!("PC08 complete outcome comparisons: {comparisons}");
}

#[test]
fn large_duplicate_stream_scans_all_rows_but_only_sorts_requested_prefix() {
    let mut raw = repeated_results(4_000, 8);
    raw.push(result(32_000, 9_000, f32::MAX)); // Last arrival must win and count.
    let (distinct, expected, legacy_comparisons) = legacy_selection(&raw, 15);
    take_work();
    let (actual_distinct, actual) = select_candidates(&raw, 15);
    let work = take_work();
    assert_eq!(distinct, 4_001);
    assert_eq!(actual_distinct, distinct);
    assert_eq!(actual.len(), 15);
    assert_eq!(actual[0].base_score.to_bits(), 32_000.125f32.to_bits());
    for (actual, expected) in actual.iter().zip(&expected) {
        assert_raw_bits(actual, expected);
    }
    println!(
        "PC08 executed work: raw rows {}, distinct {}, comparison calls {} -> {}, rows passed to full sort {} -> {}, partition rows {}",
        raw.len(),
        distinct,
        legacy_comparisons,
        work.score_comparisons,
        raw.len(),
        work.sorted_rows,
        work.partition_rows
    );
    assert_eq!(work.raw_rows, 32_001, "never cap the raw scan");
    assert_eq!(
        work.sorted_rows, 15,
        "only the returned prefix may be fully sorted"
    );
    assert_eq!(work.partition_rows, 4_001);
    assert!(
        work.score_comparisons < legacy_comparisons / 2,
        "executed comparison work must fall substantially for this duplicate-heavy fixture"
    );
}

fn update(results: Vec<SiteFinderResult>, evaluated: usize, finished: bool) -> SiteFinderUpdate {
    SiteFinderUpdate {
        refinement_seeds: Vec::new(),
        snapshot: None,
        assumptions: None,
        results,
        evaluated_cells: evaluated,
        total_cells: 100,
        is_finished: finished,
        phase: None,
    }
}

/// Feeds `updates` to `collect_search_results` on a job thread, then disconnects the sender.
///
/// The job is held at a gate until any cancel has been issued, so cancellation is already set
/// when collection starts.
fn run_disconnected_stream(
    search: SiteSearch,
    updates: Vec<SiteFinderUpdate>,
    canceled: bool,
) -> Result<SiteSearchOutcome, String> {
    let store = JobStore::new();
    let (sender, receiver) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let (outcome_tx, outcome_rx) = mpsc::channel();
    for update in updates {
        sender.send(update).unwrap();
    }
    drop(sender);
    let id = store
        .spawn("pc08", "local selection fixture", move |context| {
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            outcome_tx
                .send(collect_search_results(&search, &context, receiver, None))
                .unwrap();
            Ok(serde_json::Value::Null)
        })
        .unwrap();
    if canceled {
        assert!(store.cancel(&id).unwrap());
    }
    release_tx.send(()).unwrap();
    outcome_rx.recv_timeout(Duration::from_secs(5)).unwrap()
}

#[test]
fn final_complete_message_replaces_previews_and_keeps_assumptions() {
    for canceled in [false, true] {
        let search = search(2);
        let final_results = vec![result(1, 1, 3.0), result(2, 1, 4.0), result(3, 2, 2.0)];
        let mut final_update = update(final_results.clone(), 87, true);
        final_update.assumptions = Some(assumptions(&search));
        let expected = legacy_outcome(
            &search,
            &final_results,
            87,
            final_update.assumptions.clone(),
            canceled,
        );
        let outcome = run_disconnected_stream(
            search,
            vec![
                update(vec![result(99, 99, f32::MAX)], 50, false),
                final_update,
                update(vec![result(100, 100, f32::MAX)], 100, true),
            ],
            canceled,
        )
        .unwrap();
        assert_outcome_bits(&outcome, &expected);
        assert_eq!(outcome.distinct_candidates, 2);
    }
}

#[test]
fn active_cancel_on_timeout_keeps_partial_ranked_results_counts_and_assumptions() {
    let store = JobStore::new();
    let search = search(2);
    let raw = vec![result(1, 1, 1.0), result(2, 2, 3.0), result(3, 1, 4.0)];
    let expected = legacy_outcome(&search, &raw, 23, Some(assumptions(&search)), true);
    let (sender, receiver) = mpsc::channel();
    let (outcome_tx, outcome_rx) = mpsc::channel();
    let mut preview = update(raw, 23, false);
    // The worker has frozen these inputs before evaluating the partial rows.
    preview.assumptions = Some(assumptions(&search));
    sender.send(preview).unwrap();
    let id = store
        .spawn("pc08", "cancel partial selection", move |context| {
            outcome_tx
                .send(collect_search_results(&search, &context, receiver, None))
                .unwrap();
            Ok(serde_json::Value::Null)
        })
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if matches!(store.report(&id).unwrap().state, JobState::Running { progress: Some(progress), .. } if progress.completed == 23)
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "preview must be processed before cancellation"
        );
        std::thread::yield_now();
    }
    assert!(store.cancel(&id).unwrap());
    // Keep sender connected: cancellation must be noticed by the actual timeout branch.
    let outcome = outcome_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    drop(sender);
    assert_outcome_bits(&outcome, &expected);
    assert!(outcome.summary.contains("stopped early"));
}

#[test]
fn terminal_failures_preserve_partial_candidates_and_frozen_assumptions() {
    let search = search(2);
    let partial = vec![result(1, 1, 4.0), result(2, 2, 3.0)];
    for terminal_has_rows in [false, true] {
        let mut preview = update(partial.clone(), 23, false);
        preview.assumptions = Some(assumptions(&search));
        let terminal_rows = if terminal_has_rows {
            vec![result(3, 3, 5.0)]
        } else {
            Vec::new()
        };
        let mut terminal = update(terminal_rows.clone(), 27, true);
        terminal.phase = Some(crate::jobs::SiteFinderPhase::Failed(
            "fixture failure".into(),
        ));
        let outcome =
            run_disconnected_stream(search.clone(), vec![preview, terminal], false).unwrap();
        let expected_rows = if terminal_has_rows {
            &terminal_rows
        } else {
            &partial
        };
        assert_eq!(outcome.distinct_candidates, expected_rows.len());
        assert_eq!(outcome.candidates[0].score, expected_rows[0].score);
        assert_eq!(outcome.cells_evaluated, 27);
        assert!(outcome.stopped_early);
        assert_eq!(outcome.scan_assumptions, Some(assumptions(&search)));
        let failure = outcome.failure_reason.unwrap();
        assert_eq!(failure.phase, "site_finder");
        assert_eq!(failure.message, "fixture failure");
    }
}

#[test]
fn disconnected_partial_empty_and_completed_empty_keep_existing_errors() {
    let raw = vec![result(1, 1, 1.0), result(2, 1, 2.0)];
    let search = search(0);
    let expected = legacy_outcome(&search, &raw, 11, None, true);
    let outcome =
        run_disconnected_stream(search.clone(), vec![update(raw, 11, false)], false).unwrap();
    assert_outcome_bits(&outcome, &expected);
    for canceled in [false, true] {
        let error = run_disconnected_stream(search.clone(), vec![], canceled).unwrap_err();
        assert_eq!(
            error,
            if canceled {
                "cancelled"
            } else {
                "the scan produced no candidates before stopping; the area may have no terrain data"
            }
        );
    }
    let outcome =
        run_disconnected_stream(search.clone(), vec![update(vec![], 17, true)], false).unwrap();
    assert_outcome_bits(&outcome, &legacy_outcome(&search, &[], 17, None, false));
}
