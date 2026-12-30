use super::*;
use crate::engine::site_assumptions::{EvaluatedSiteOrigin, SiteOriginReference};
use std::time::{Duration, Instant};

include!("oracle.rs");

fn result(id: usize, score: f32) -> SiteFinderResult {
    SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: (!id.is_multiple_of(2)).then_some(EvaluatedSiteOrigin {
                lat: 47.25 + id as f64 * 0.001,
                lon: -122.75 - id as f64 * 0.001,
                elevation_m: id as f64 * 0.25,
                reference: [
                    SiteOriginReference::Terrain,
                    SiteOriginReference::AverageTerrain,
                    SiteOriginReference::CanopyTop,
                ][id % 3],
            }),
        }),
        lat: 47.0 + id as f64 * 0.001,
        lon: -122.0 - id as f64 * 0.001,
        score,
        base_score: id as f32 + 0.125,
        count_good: id as u32,
        count_fair: (id % 3) as u32,
        count_marg: (id % 5) as u32,
        count_none: (id % 7) as u32,
        count_unavailable: (id % 11) as u32,
        resolution_m: id as f64 + 30.0,
    }
}

fn assert_rows(
    actual: &(impl crate::site_results::SiteResultSource + ?Sized),
    expected: &(impl crate::site_results::SiteResultSource + ?Sized),
) {
    assert_eq!(actual.len(), expected.len());
    for (actual, expected) in actual.iter().zip(expected.iter()) {
        assert_eq!(
            serde_json::to_value(actual).unwrap(),
            serde_json::to_value(expected).unwrap()
        );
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
        match (actual.evaluated_origin, expected.evaluated_origin) {
            (None, None) => {}
            (Some(actual), Some(expected)) => {
                assert_eq!(actual.lat.to_bits(), expected.lat.to_bits());
                assert_eq!(actual.lon.to_bits(), expected.lon.to_bits());
                assert_eq!(actual.elevation_m.to_bits(), expected.elevation_m.to_bits());
                assert_eq!(actual.reference, expected.reference);
            }
            _ => panic!("evaluated origin availability changed"),
        }
        let target = expected
            .evaluated_origin
            .map(|origin| (origin.lat, origin.lon))
            .unwrap_or((expected.lat, expected.lon));
        let actual_target = candidate_position(actual);
        assert_eq!(actual_target.0.to_bits(), target.0.to_bits());
        assert_eq!(actual_target.1.to_bits(), target.1.to_bits());
    }
}

fn ready(
    cache: &mut TopSitesCache,
    revision: u64,
    base: &Arc<crate::site_results::SiteResults>,
    overlays: &Arc<crate::site_results::SiteResults>,
) -> Arc<[SiteFinderResult]> {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(rows) = cache.frame(revision, base, overlays, Wake::noop) {
            return rows;
        }
        assert!(Instant::now() < deadline, "ranking did not finish");
        std::thread::yield_now();
    }
}

#[test]
fn exact_rows_match_current_helper_for_empty_short_tied_and_unusual_scores() {
    let scores = [
        -0.0,
        0.0,
        -3.0,
        -1.0,
        5.0,
        5.0,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::from_bits(0x7fc0_0001),
        f32::from_bits(0xffc0_0001),
        f32::from_bits(0x7f80_0001),
    ];
    let mut comparisons = 0;
    for base_len in [0, 1, 6, 17, 129] {
        for overlay_len in [0, 1, 7, 13] {
            for offset in 0..3 {
                let base: Arc<crate::site_results::SiteResults> = Arc::new(
                    (0..base_len)
                        .map(|i| result(i, scores[(i + offset) % scores.len()]))
                        .collect(),
                );
                let overlays: Arc<crate::site_results::SiteResults> = Arc::new(
                    (0..overlay_len)
                        .map(|i| result(i + 1000, scores[(i + offset * 2) % scores.len()]))
                        .collect(),
                );
                let expected = oracle_top_site_results(base.iter().chain(overlays.iter()), 10);
                let actual = ready(&mut TopSitesCache::default(), 1, &base, &overlays);
                assert_rows(&actual, &expected);
                comparisons += 1;
            }
        }
    }
    assert_eq!(comparisons, 60);
    eprintln!("PA05 exact authoritative-helper row/click comparisons: {comparisons}");
}

#[test]
fn finite_zero_negative_and_base_before_overlay_ties_remain_clickable() {
    let mut origin = result(1, 3.0);
    Arc::make_mut(&mut origin.explanation).evaluated_origin = Some(EvaluatedSiteOrigin {
        lat: 42.25,
        lon: -122.75,
        elevation_m: -0.0,
        reference: SiteOriginReference::CanopyTop,
    });
    let base: Arc<crate::site_results::SiteResults> =
        Arc::new(crate::site_results::SiteResults::from(vec![
            origin,
            result(2, 3.0),
            result(3, -0.0),
            result(4, 0.0),
            result(5, -1.0),
            result(6, f32::NAN),
        ]));
    let overlays: Arc<crate::site_results::SiteResults> =
        Arc::new(crate::site_results::SiteResults::from(vec![
            result(7, 3.0),
            result(8, 0.0),
            result(9, -2.0),
            result(10, f32::INFINITY),
        ]));
    let actual = ready(&mut TopSitesCache::default(), 1, &base, &overlays);
    assert_eq!(
        actual
            .iter()
            .map(|site| site.count_good)
            .collect::<Vec<_>>(),
        [1, 2, 7, 3, 4, 8, 5, 9]
    );
    assert_eq!(candidate_position(&actual[0]), (42.25, -122.75));
    assert_eq!(candidate_position(&actual[1]), (base[1].lat, base[1].lon));
    assert_rows(
        &actual,
        &oracle_top_site_results(base.iter().chain(overlays.iter()), 10),
    );
}

#[test]
fn unchanged_completed_frames_do_no_more_ranking_work() {
    let base: Arc<crate::site_results::SiteResults> =
        Arc::new((0..4000).map(|i| result(i, (i % 97) as f32)).collect());
    let overlays: Arc<crate::site_results::SiteResults> =
        Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    let first = ready(&mut cache, 9, &base, &overlays);
    let mut same_allocation = true;
    for _ in 0..1000 {
        let frame = cache
            .frame(9, &base, &overlays, Wake::noop)
            .expect("warm frame stays ready");
        same_allocation &= Arc::ptr_eq(&first, &frame);
    }
    eprintln!(
        "PA05 completed-frame work: cold + 1000 unchanged frames visited {} rows",
        cache.row_visits
    );
    assert_eq!(
        cache.row_visits, 4000,
        "unchanged frames must not rescan completed results"
    );
    assert!(
        same_allocation,
        "warm frames borrow the exact retained ten rows"
    );
}

#[test]
fn cold_ranking_runs_off_the_requesting_ui_thread() {
    let base: Arc<crate::site_results::SiteResults> =
        Arc::new((0..10_000).map(|i| result(i, (i % 113) as f32)).collect());
    let overlays: Arc<crate::site_results::SiteResults> =
        Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    assert!(
        cache.frame(1, &base, &overlays, Wake::noop).is_none(),
        "cold frame must be pending, never synchronously scan rows"
    );
    ready(&mut cache, 1, &base, &overlays);
    assert_ne!(
        cache.ready.as_ref().unwrap().thread,
        std::thread::current().id()
    );
}

struct HeldJob {
    base: Arc<crate::site_results::SiteResults>,
    overlays: Arc<crate::site_results::SiteResults>,
    cancel: CancellationToken,
    sender: mpsc::Sender<Option<RankedSites>>,
}

impl HeldJob {
    // A finished worker may race cancellation and still send a complete result.
    fn finish_ignoring_cancel(self) -> usize {
        let ranked = rank_rows(
            self.base.iter().chain(self.overlays.iter()),
            &CancellationToken::new(),
        )
        .unwrap();
        let visits = ranked.visits;
        self.sender.send(Some(ranked)).unwrap();
        visits
    }
}

fn held_frame(
    cache: &mut TopSitesCache,
    revision: u64,
    base: &Arc<crate::site_results::SiteResults>,
    overlays: &Arc<crate::site_results::SiteResults>,
    jobs: &mut Vec<HeldJob>,
) -> Option<Arc<[SiteFinderResult]>> {
    cache.update_with(ResultsKey::new(revision, base, overlays), |cancel| {
        let (sender, receiver) = mpsc::channel();
        jobs.push(HeldJob {
            base: base.clone(),
            overlays: overlays.clone(),
            cancel,
            sender,
        });
        receiver
    })
}

fn finish(
    cache: &mut TopSitesCache,
    revision: u64,
    base: &Arc<crate::site_results::SiteResults>,
    overlays: &Arc<crate::site_results::SiteResults>,
    jobs: &mut Vec<HeldJob>,
) -> Arc<[SiteFinderResult]> {
    assert_eq!(jobs.len(), 1);
    jobs.pop().unwrap().finish_ignoring_cancel();
    let rows = held_frame(cache, revision, base, overlays, jobs).unwrap();
    assert!(jobs.is_empty());
    rows
}

#[test]
fn many_superseding_requests_hold_one_worker_and_only_the_latest_weak_key() {
    let mut base = Arc::new(crate::site_results::SiteResults::from(vec![
        result(1, 1.0),
        result(2, 2.0),
    ]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    let mut jobs = Vec::new();
    assert!(held_frame(&mut cache, 0, &base, &overlays, &mut jobs).is_none());
    let mut retired = Vec::new();
    for revision in 1..=100 {
        retired.push(Arc::downgrade(&base));
        base = Arc::new(crate::site_results::SiteResults::from(vec![
            result(revision as usize * 2, 5.0),
            result(revision as usize * 2 + 1, 6.0),
        ]));
        assert!(held_frame(&mut cache, revision, &base, &overlays, &mut jobs).is_none());
        assert_eq!(
            jobs.len(),
            1,
            "cancellation does not release admission before acknowledgement"
        );
        assert!(jobs[0].cancel.is_canceled());
        assert_eq!(
            Arc::strong_count(&base),
            1,
            "pending keys must not pin another raw snapshot"
        );
    }
    assert!(
        retired.iter().skip(1).all(|old| old.upgrade().is_none()),
        "superseded pending snapshots must be released"
    );
    let old_visits = jobs.pop().unwrap().finish_ignoring_cancel();
    assert!(
        held_frame(&mut cache, 100, &base, &overlays, &mut jobs).is_none(),
        "stale completion cannot become a clickable frame"
    );
    assert_eq!(jobs.len(), 1);
    let rows = finish(&mut cache, 100, &base, &overlays, &mut jobs);
    assert_rows(&rows, &oracle_top_site_results(base.iter(), 10));
    assert_eq!(old_visits, 2);
    assert_eq!(cache.row_visits, 2);
    eprintln!(
        "PA05 supersession: 101 requested snapshots, 2 real ranking executions, max1 active, zero strong pending captures"
    );
}

#[test]
fn equal_length_replacement_and_in_place_publication_refresh_complete_payloads() {
    let mut cache = TopSitesCache::default();
    let mut base = Arc::new(crate::site_results::SiteResults::from(vec![
        result(1, 1.0),
        result(2, 2.0),
    ]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let original = ready(&mut cache, 1, &base, &overlays);
    base = Arc::new(crate::site_results::SiteResults::from(vec![
        result(3, 7.0),
        result(4, 6.0),
    ]));
    assert!(
        cache.frame(1, &base, &overlays, Wake::noop).is_none(),
        "Weak identity catches replacement even if a caller kept the revision/count"
    );
    let replaced = ready(&mut cache, 1, &base, &overlays);
    assert!(!Arc::ptr_eq(&original, &replaced));
    assert_rows(&replaced, &oracle_top_site_results(base.iter(), 10));

    // The app invalidates before edits. With the worker gone and weak keys
    // released, this is a genuine same-allocation edit, not a replacement Arc.
    cache.invalidate();
    let allocation = Arc::as_ptr(&base);
    let raw = Arc::get_mut(&mut base).unwrap();
    raw[0].score = -5.0;
    raw[1].base_score = -0.0;
    Arc::make_mut(&mut raw[1].explanation).evaluated_origin = Some(EvaluatedSiteOrigin {
        lat: 1.25,
        lon: -2.5,
        elevation_m: 123.5,
        reference: SiteOriginReference::AverageTerrain,
    });
    assert_eq!(allocation, Arc::as_ptr(&base));
    let edited = ready(&mut cache, 2, &base, &overlays);
    assert_rows(&edited, &oracle_top_site_results(base.iter(), 10));
    assert_eq!(candidate_position(&edited[0]), (1.25, -2.5));
    assert_eq!(
        Arc::strong_count(&base),
        1,
        "completed cache must not force producer COW"
    );
}

#[test]
fn streaming_overlay_final_replacement_suppression_and_clear_invalidate() {
    let mut cache = TopSitesCache::default();
    let base = Arc::new(crate::site_results::SiteResults::from(vec![
        result(1, 1.0),
        result(2, 2.0),
    ]));
    let mut overlays = Arc::new(crate::site_results::SiteResults::from(vec![result(3, 3.0)]));
    ready(&mut cache, 0, &base, &overlays);
    cache.invalidate();
    Arc::make_mut(&mut overlays).extend([result(4, 4.0), result(5, 5.0)]);
    assert_rows(
        &ready(&mut cache, 1, &base, &overlays),
        &oracle_top_site_results(base.iter().chain(overlays.iter()), 10),
    );
    cache.invalidate();
    Arc::make_mut(&mut overlays).truncate(1);
    Arc::make_mut(&mut overlays).extend([result(6, 6.0), result(7, 7.0)]);
    assert_rows(
        &ready(&mut cache, 2, &base, &overlays),
        &oracle_top_site_results(base.iter().chain(overlays.iter()), 10),
    );
    cache.invalidate();
    let mut suppressed = (*overlays).clone();
    for site in suppressed.iter_mut() {
        site.score = -site.base_score;
    }
    overlays = Arc::new(suppressed);
    assert_rows(
        &ready(&mut cache, 3, &base, &overlays),
        &oracle_top_site_results(base.iter().chain(overlays.iter()), 10),
    );
    cache.invalidate();
    let empty = Arc::new(crate::site_results::SiteResults::from(vec![]));
    assert!(ready(&mut cache, 4, &empty, &empty).is_empty());
}

#[test]
fn same_key_return_after_new_generation_rejects_old_completed_work() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![result(1, 1.0)]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    let mut jobs = Vec::new();
    held_frame(&mut cache, 1, &base, &overlays, &mut jobs);
    let old_generation = cache.generation;
    held_frame(&mut cache, 2, &base, &overlays, &mut jobs);
    held_frame(&mut cache, 1, &base, &overlays, &mut jobs);
    assert_ne!(cache.generation, old_generation);
    jobs.pop().unwrap().finish_ignoring_cancel();
    assert!(held_frame(&mut cache, 1, &base, &overlays, &mut jobs).is_none());
    assert_eq!(
        jobs.len(),
        1,
        "the old same-key generation is not current work"
    );
    assert_rows(&finish(&mut cache, 1, &base, &overlays, &mut jobs), &base);
}

#[test]
fn canceled_scan_stops_reading_and_never_returns_a_partial_ranking() {
    let raw: Vec<_> = (0..1000).map(|i| result(i, i as f32)).collect();
    let cancel = CancellationToken::new();
    let mut consumed = 0;
    let rows = raw.iter().inspect(|_| {
        consumed += 1;
        if consumed == 17 {
            cancel.cancel();
        }
    });
    assert!(rank_rows(rows, &cancel).is_none());
    assert_eq!(
        consumed, 17,
        "cooperative cancellation must stop the raw scan"
    );
}

#[test]
fn dropped_cache_cancels_work_and_disconnected_worker_can_retry() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![result(1, 1.0)]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    let mut jobs = Vec::new();
    held_frame(&mut cache, 1, &base, &overlays, &mut jobs);
    let cancel = jobs[0].cancel.clone();
    drop(jobs.pop().unwrap());
    assert!(held_frame(&mut cache, 1, &base, &overlays, &mut jobs).is_none());
    assert!(cancel.is_canceled());
    assert_eq!(jobs.len(), 1);
    let cancel = jobs[0].cancel.clone();
    drop(cache);
    assert!(cancel.is_canceled());
}

#[test]
fn native_completion_repaints_once_and_warm_frames_hold_no_raw_capture() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let notifications = Arc::new(AtomicUsize::new(0));
    let notified = notifications.clone();
    let wake = Wake::new(move || {
        notified.fetch_add(1, Ordering::SeqCst);
    });
    let base = Arc::new((0..20_000).map(|i| result(i, (i % 29) as f32)).collect());
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = TopSitesCache::default();
    assert!(cache.frame(1, &base, &overlays, || wake.clone()).is_none());
    let deadline = Instant::now() + Duration::from_secs(5);
    while notifications.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    let rows = ready(&mut cache, 1, &base, &overlays);
    assert_eq!(cache.row_visits, 20_000);
    assert_eq!(Arc::strong_count(&base), 1);
    assert_eq!(Arc::strong_count(&overlays), 1);
    for _ in 0..1000 {
        let warm = cache
            .frame(1, &base, &overlays, || {
                panic!("warm opacity/window frames must not launch or create a wake")
            })
            .unwrap();
        assert!(Arc::ptr_eq(&rows, &warm));
    }
    assert_eq!(notifications.load(Ordering::SeqCst), 1);
    assert_eq!(cache.row_visits, 20_000);
    eprintln!(
        "PA05 native work: 20000 cold row visits, 0 additional visits across1000 warm frames, 1 worker repaint, raw Arc strong counts1"
    );
}
