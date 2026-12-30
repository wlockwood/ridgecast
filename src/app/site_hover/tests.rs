use super::*;
use crate::engine::site_assumptions::{EvaluatedSiteOrigin, SiteOriginReference};
use std::time::{Duration, Instant};
include!("oracle.rs");

fn row(id: u32, lat: f64, lon: f64, resolution_m: f64) -> SiteFinderResult {
    SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: Some(EvaluatedSiteOrigin {
                lat: lat + 0.0001,
                lon: lon - 0.0002,
                elevation_m: -0.0,
                reference: SiteOriginReference::CanopyTop,
            }),
        }),
        lat,
        lon,
        resolution_m,
        score: f32::from_bits(0x7fc00000 + id),
        base_score: -(id as f32),
        count_good: id,
        count_fair: id + 1,
        count_marg: id + 2,
        count_none: id + 3,
        count_unavailable: id + 4,
    }
}
fn assert_row(actual: Option<SiteFinderResult>, expected: Option<SiteFinderResult>) {
    match (actual, expected) {
        (None, None) => {}
        (Some(a), Some(b)) => {
            assert_eq!(
                [a.lat.to_bits(), a.lon.to_bits(), a.resolution_m.to_bits()],
                [b.lat.to_bits(), b.lon.to_bits(), b.resolution_m.to_bits()]
            );
            assert_eq!(
                [a.score.to_bits(), a.base_score.to_bits()],
                [b.score.to_bits(), b.base_score.to_bits()]
            );
            assert_eq!(
                [
                    a.count_good,
                    a.count_fair,
                    a.count_marg,
                    a.count_none,
                    a.count_unavailable
                ],
                [
                    b.count_good,
                    b.count_fair,
                    b.count_marg,
                    b.count_none,
                    b.count_unavailable
                ]
            );
            match (a.evaluated_origin, b.evaluated_origin) {
                (None, None) => {}
                (Some(a), Some(b)) => {
                    assert_eq!(
                        [a.lat.to_bits(), a.lon.to_bits(), a.elevation_m.to_bits()],
                        [b.lat.to_bits(), b.lon.to_bits(), b.elevation_m.to_bits()]
                    );
                    assert_eq!(a.reference, b.reference);
                }
                _ => panic!("origin availability changed"),
            }
            let a = super::super::site_rankings::candidate_position(&a);
            let b = super::super::site_rankings::candidate_position(&b);
            assert_eq!(
                [a.0.to_bits(), a.1.to_bits()],
                [b.0.to_bits(), b.1.to_bits()]
            );
        }
        _ => panic!("hit availability changed"),
    }
}
fn ready(
    cache: &mut HoverCache,
    revision: u64,
    base: &Arc<crate::site_results::SiteResults>,
    overlays: &Arc<crate::site_results::SiteResults>,
    pointer: (f64, f64),
) -> Option<SiteFinderResult> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Hover::Ready(row) = cache.frame(revision, base, overlays, pointer, Wake::noop) {
            return row;
        }
        assert!(Instant::now() < deadline, "hover worker did not finish");
        std::thread::yield_now();
    }
}
#[test]
fn cold_lookup_does_not_scan_on_ui() {
    let base = Arc::new((0..4000).map(|id| row(id, 47.0, -122.0, 30.0)).collect());
    let mut cache = HoverCache::default();
    assert!(matches!(
        cache.frame(
            1,
            &base,
            &Arc::new(crate::site_results::SiteResults::from(vec![])),
            (0.0, 0.0),
            Wake::noop
        ),
        Hover::Pending
    ));
    assert_eq!(cache.conversions, 0);
}
#[test]
fn warm_misses_convert_pointer_once_per_resolution() {
    let base = Arc::new((0..4000).map(|id| row(id, 47.0, -122.0, 30.0)).collect());
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    assert!(ready(&mut cache, 1, &base, &overlays, (0.0, 0.0)).is_none());
    let before = cache.conversions;
    let mut legacy = 0;
    for _ in 0..100 {
        assert!(
            cache
                .frame(1, &base, &overlays, (0.0, 0.0), Wake::noop)
                .row()
                .is_none()
        );
        legacy += oracle(&base, &overlays, (0.0, 0.0)).1;
    }
    eprintln!(
        "PA06 warm 100 misses: legacy conversions={legacy}, indexed UI conversions={}",
        cache.conversions - before
    );
    assert_eq!(legacy, 800_000);
    assert_eq!(cache.conversions - before, 100);
}
#[test]
fn reverse_order_wins_even_when_last_cell_is_coarser() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![
        row(1, 47.0, -122.0, 300.0),
        row(2, 47.0, -122.0, 10.0),
    ]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![
        row(3, 47.0, -122.0, 5.0),
        row(4, 47.0, -122.0, 300.0),
    ]));
    let actual = ready(
        &mut HoverCache::default(),
        1,
        &base,
        &overlays,
        (47.0, -122.0),
    );
    assert_row(actual.clone(), oracle(&base, &overlays, (47.0, -122.0)).0);
    assert_eq!(actual.unwrap().count_good, 4);
}
#[test]
fn pending_is_distinct_from_a_ready_miss() {
    assert!(!Hover::Pending.is_ready());
    assert!(Hover::Pending.row().is_none());
    assert!(Hover::Ready(None).is_ready());
}

fn indexed(base: &[SiteFinderResult], overlays: &[SiteFinderResult]) -> Arc<HoverIndex> {
    prepare(
        base,
        overlays,
        INDEX_BYTES,
        &CancellationToken::new(),
        &mut Work::default(),
    )
    .unwrap()
    .index
    .unwrap()
}
fn indexed_row(
    index: &HoverIndex,
    base: &[SiteFinderResult],
    overlays: &[SiteFinderResult],
    pointer: (f64, f64),
) -> Option<SiteFinderResult> {
    index
        .lookup(Pointer::new(pointer), None, &mut Work::default())
        .and_then(|ordinal| base.iter().chain(overlays).nth(ordinal))
        .cloned()
}
#[test]
fn complete_payloads_match_reverse_scan_at_boundaries_and_unusual_imports() {
    use crate::engine::site_finder::{hex_cell_polygon, hex_to_latlon_global};
    let resolutions = [
        1.0,
        5.0,
        30.0,
        300.0,
        -30.0,
        0.0,
        -0.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::from_bits(0x7ff8000000000001),
        f64::from_bits(0xfff8000000000002),
        1e-300,
    ];
    let coordinates = [
        (47.0, -122.0),
        (0.0, 0.0),
        (-0.0, -0.0),
        (-90.0, 180.0),
        (f64::NAN, 1.0),
        (1.0, f64::INFINITY),
        (f64::NEG_INFINITY, f64::NAN),
        (f64::MAX, -f64::MAX),
    ];
    let mut comparisons = 0;
    for resolution in resolutions {
        let center = hex_to_latlon_global(170, -60, resolution);
        let mut raw: Vec<_> = coordinates
            .into_iter()
            .chain([center, center])
            .enumerate()
            .map(|(i, (lat, lon))| row(i as u32, lat, lon, resolution))
            .collect();
        Arc::make_mut(&mut raw[0].explanation).evaluated_origin = None;
        let mut positions = coordinates.to_vec();
        positions.push(center);
        for (lat, lon) in hex_cell_polygon(170, -60, resolution) {
            positions.extend([
                (lat, lon),
                (lat.next_up(), lon.next_down()),
                (lat.next_down(), lon.next_up()),
            ]);
        }
        for rotation in 0..3 {
            raw.rotate_left(rotation);
            let (base, overlays) = raw.split_at(4);
            let index = indexed(base, overlays);
            for &pointer in &positions {
                assert_row(
                    indexed_row(&index, base, overlays, pointer),
                    oracle(base, overlays, pointer).0,
                );
                comparisons += 1;
            }
        }
    }
    assert_eq!(comparisons, 972);
    eprintln!(
        "PA06 complete payload/bit/click-target boundary and unusual import comparisons: {comparisons}"
    );
}
#[test]
fn interleaved_resolutions_duplicates_and_misses_choose_global_last_ordinal() {
    let raw: Vec<_> = (0..120)
        .map(|i| {
            let resolution = [300.0, 10.0, 100.0, 5.0, 300.0, 30.0][i % 6];
            let (lat, lon) = if i % 3 == 0 {
                (47.0, -122.0)
            } else {
                (48.0 + i as f64 * 0.01, -121.0)
            };
            row(i as u32, lat, lon, resolution)
        })
        .collect();
    let mut comparisons = 0;
    for split in [0, 1, 59, 119, 120] {
        let (base, overlays) = raw.split_at(split);
        let index = indexed(base, overlays);
        for pointer in [(47.0, -122.0), (0.0, 0.0), (48.01, -121.0), (49.19, -121.0)] {
            assert_row(
                indexed_row(&index, base, overlays, pointer),
                oracle(base, overlays, pointer).0,
            );
            comparisons += 1;
        }
    }
    assert_eq!(comparisons, 20);
}
#[test]
fn compact_index_metadata_is_bounded_and_duplicate_centers_keep_last() {
    let raw: Vec<_> = (0..10_000)
        .map(|i| row(i, 47.0, -122.0, [5.0, 30.0, 300.0][i as usize % 3]))
        .collect();
    let index = indexed(&raw, &[]);
    assert_eq!(index.entries.len(), 3);
    assert_eq!(index.resolutions.len(), 3);
    assert_eq!(index.entries.iter().map(|e| e.ordinal).max(), Some(9999));
    let bytes = index.storage_bytes();
    assert_eq!(
        bytes,
        HoverIndex::overhead()
            + index.entries.capacity() * size_of::<Entry>()
            + index.resolutions.capacity() * 8
    );
    assert!(bytes <= INDEX_BYTES);
    eprintln!(
        "PA06 index storage: Entry={}B, header={}B, rows=10000, unique=3, resolutions=3, retained={bytes}B, budget={INDEX_BYTES}B",
        size_of::<Entry>(),
        HoverIndex::overhead()
    );
    let mut work = Work::default();
    assert!(
        prepare(&raw, &[], bytes - 1, &CancellationToken::new(), &mut work)
            .unwrap()
            .index
            .is_none()
    );
    assert_eq!(
        work.rows, 0,
        "budget fallback must not first build an index"
    );
}
#[test]
fn budget_fallback_executes_exact_worker_scan_without_dropping_rows() {
    let base = Arc::new((0..4000).map(|i| row(i, 47.0, -122.0, 30.0)).collect());
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![row(
        9000, 47.0, -122.0, 300.0,
    )]));
    let mut cache = HoverCache {
        budget: 0,
        ..Default::default()
    };
    for pointer in [(0.0, 0.0), (47.0, -122.0), (0.0, 0.0)] {
        assert!(matches!(
            cache.frame(1, &base, &overlays, pointer, Wake::noop),
            Hover::Pending
        ));
        assert_row(
            ready(&mut cache, 1, &base, &overlays, pointer),
            oracle(&base, &overlays, pointer).0,
        );
    }
    assert_eq!(cache.conversions, 0);
    assert_eq!(cache.worker_rows, 8003);
    assert_eq!(cache.worker_conversions, 16006);
    assert_ne!(cache.worker_thread, Some(std::thread::current().id()));
    assert!(cache.ready.as_ref().unwrap().index.is_none());
    assert_eq!(Arc::strong_count(&base), 1);
    let before = cache.worker_rows;
    for _ in 0..100 {
        assert!(
            cache
                .frame(1, &base, &overlays, (0.0, 0.0), || panic!(
                    "unchanged fallback should reuse answer"
                ))
                .is_ready()
        );
    }
    assert_eq!(cache.worker_rows, before);
    eprintln!(
        "PA06 budget fallback: {} exact worker row visits, {} worker conversions, 0 UI conversions",
        cache.worker_rows, cache.worker_conversions
    );
}
#[test]
fn many_exact_resolutions_query_on_worker_without_raw_scan() {
    let base = Arc::new(
        (0..129)
            .map(|i| row(i, 47.0, -122.0, i as f64 + 0.125))
            .collect(),
    );
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    assert_row(
        ready(&mut cache, 1, &base, &overlays, (47.0, -122.0)),
        oracle(&base, &overlays, (47.0, -122.0)).0,
    );
    assert_eq!(cache.worker_rows, 129);
    assert_eq!(cache.worker_conversions, 258);
    assert_eq!(cache.conversions, 0);
    assert!(matches!(
        cache.frame(1, &base, &overlays, (0.0, 0.0), Wake::noop),
        Hover::Pending
    ));
    assert!(ready(&mut cache, 1, &base, &overlays, (0.0, 0.0)).is_none());
    assert_eq!(
        cache.worker_rows, 129,
        "indexed queries do not scan source rows"
    );
    assert_eq!(cache.worker_conversions, 387);
    assert_eq!(Arc::strong_count(&base), 1);
}

struct Held {
    job: Job,
    cancel: CancellationToken,
    sender: mpsc::Sender<Option<Reply>>,
    base: Arc<crate::site_results::SiteResults>,
    overlays: Arc<crate::site_results::SiteResults>,
}
impl Held {
    fn finish(self) {
        let reply = self
            .job
            .run(&self.base, &self.overlays, &CancellationToken::new());
        self.sender.send(reply).unwrap();
    }
}
fn held(
    cache: &mut HoverCache,
    revision: u64,
    base: &Arc<crate::site_results::SiteResults>,
    overlays: &Arc<crate::site_results::SiteResults>,
    pointer: (f64, f64),
    jobs: &mut Vec<Held>,
) -> Hover {
    cache.frame_with(revision, base, overlays, pointer, |job, cancel| {
        let (sender, receiver) = mpsc::channel();
        jobs.push(Held {
            job,
            cancel,
            sender,
            base: base.clone(),
            overlays: overlays.clone(),
        });
        receiver
    })
}
#[test]
fn superseding_content_keeps_one_active_worker_and_only_latest_weak_request() {
    let mut base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        0, 47.0, -122.0, 30.0,
    )]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, 0, &base, &overlays, (47.0, -122.0), &mut jobs);
    let mut retired = Vec::new();
    for revision in 1..=100 {
        retired.push(Arc::downgrade(&base));
        base = Arc::new(crate::site_results::SiteResults::from(vec![row(
            revision, 47.0, -122.0, 30.0,
        )]));
        assert!(matches!(
            held(
                &mut cache,
                revision as u64,
                &base,
                &overlays,
                (47.0, -122.0),
                &mut jobs
            ),
            Hover::Pending
        ));
        assert_eq!(jobs.len(), 1);
        assert!(jobs[0].cancel.is_canceled());
        assert_eq!(Arc::strong_count(&base), 1);
    }
    assert!(retired.iter().skip(1).all(|key| key.upgrade().is_none()));
    jobs.pop().unwrap().finish();
    assert!(matches!(
        held(&mut cache, 100, &base, &overlays, (47.0, -122.0), &mut jobs),
        Hover::Pending
    ));
    jobs.pop().unwrap().finish();
    assert_row(
        held(&mut cache, 100, &base, &overlays, (47.0, -122.0), &mut jobs).row(),
        Some(base[0].clone()),
    );
    assert!(jobs.is_empty());
    assert_eq!(cache.worker_rows, 1);
    eprintln!(
        "PA06 supersession: 101 requests, 2 executed builds, maximum 1 active, no strong pending captures"
    );
}
#[test]
fn pointer_changes_reject_even_completed_old_fallback_answers() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        1, 47.0, -122.0, 30.0,
    )]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache {
        budget: 0,
        ..Default::default()
    };
    let mut jobs = Vec::new();
    held(&mut cache, 0, &base, &overlays, (47.0, -122.0), &mut jobs);
    jobs.pop().unwrap().finish();
    held(&mut cache, 0, &base, &overlays, (47.0, -122.0), &mut jobs);
    for i in 0..100 {
        assert!(matches!(
            held(&mut cache, 0, &base, &overlays, (0.0, i as f64), &mut jobs),
            Hover::Pending
        ));
        assert_eq!(jobs.len(), 1);
    }
    assert!(jobs[0].cancel.is_canceled());
    jobs.pop().unwrap().finish();
    assert!(matches!(
        held(&mut cache, 0, &base, &overlays, (0.0, 99.0), &mut jobs),
        Hover::Pending
    ));
    jobs.pop().unwrap().finish();
    assert!(matches!(
        held(&mut cache, 0, &base, &overlays, (0.0, 99.0), &mut jobs),
        Hover::Ready(None)
    ));
}
#[test]
fn generation_rejects_same_key_after_return_and_disconnection_retries() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        1, 47.0, -122.0, 30.0,
    )]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, 1, &base, &overlays, (47.0, -122.0), &mut jobs);
    let generation = cache.generation;
    held(&mut cache, 2, &base, &overlays, (47.0, -122.0), &mut jobs);
    held(&mut cache, 1, &base, &overlays, (47.0, -122.0), &mut jobs);
    assert_ne!(cache.generation, generation);
    jobs.pop().unwrap().finish();
    assert!(matches!(
        held(&mut cache, 1, &base, &overlays, (47.0, -122.0), &mut jobs),
        Hover::Pending
    ));
    drop(jobs.pop().unwrap());
    assert!(matches!(
        held(&mut cache, 1, &base, &overlays, (47.0, -122.0), &mut jobs),
        Hover::Pending
    ));
    let cancel = jobs[0].cancel.clone();
    drop(cache);
    assert!(cancel.is_canceled());
}
#[test]
fn equal_count_replacement_and_same_allocation_publication_refresh_payload() {
    let mut base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        1, 47.0, -122.0, 30.0,
    )]));
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    ready(&mut cache, 1, &base, &overlays, (47.0, -122.0));
    base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        2, 47.0, -122.0, 300.0,
    )]));
    assert!(matches!(
        cache.frame(1, &base, &overlays, (47.0, -122.0), Wake::noop),
        Hover::Pending
    ));
    assert_row(
        ready(&mut cache, 1, &base, &overlays, (47.0, -122.0)),
        Some(base[0].clone()),
    );
    cache.invalidate();
    let allocation = Arc::as_ptr(&base);
    *Arc::get_mut(&mut base).unwrap() = vec![row(3, 47.0, -122.0, -30.0)].into();
    assert_eq!(allocation, Arc::as_ptr(&base));
    assert_row(
        ready(&mut cache, 2, &base, &overlays, (47.0, -122.0)),
        Some(base[0].clone()),
    );
    assert_eq!(Arc::strong_count(&base), 1);
}
#[test]
fn streaming_final_refinement_suppression_and_reset_use_new_generation() {
    let base = Arc::new(crate::site_results::SiteResults::from(vec![row(
        1, 47.0, -122.0, 30.0,
    )]));
    let mut overlays = Arc::new(crate::site_results::SiteResults::from(vec![row(
        2, 47.0, -122.0, 5.0,
    )]));
    let mut cache = HoverCache::default();
    ready(&mut cache, 0, &base, &overlays, (47.0, -122.0));
    for revision in 1..=3 {
        cache.invalidate();
        match revision {
            1 => Arc::make_mut(&mut overlays).extend([row(3, 47.0, -122.0, 100.0)]),
            2 => {
                Arc::make_mut(&mut overlays).truncate(1);
                Arc::make_mut(&mut overlays)
                    .extend([row(4, 47.0, -122.0, 1.0), row(5, 47.0, -122.0, 500.0)]);
            }
            _ => {
                let mut rows = (*overlays).clone();
                rows[2].score = -0.0;
                rows[2].base_score = f32::NEG_INFINITY;
                rows[2].count_unavailable = 999;
                overlays = Arc::new(rows);
            }
        }
        assert_row(
            ready(&mut cache, revision, &base, &overlays, (47.0, -122.0)),
            oracle(&base, &overlays, (47.0, -122.0)).0,
        );
    }
    cache.invalidate();
    let empty = Arc::new(crate::site_results::SiteResults::from(vec![]));
    assert!(ready(&mut cache, 4, &empty, &empty, (47.0, -122.0)).is_none());
}
#[test]
fn cooperative_cancellation_stops_build_scan_and_many_resolution_query() {
    let raw: Vec<_> = (0..1000)
        .map(|id| row(id, 47.0, -122.0, id as f64 + 1.0))
        .collect();
    let cancel = CancellationToken::new();
    let mut work = Work {
        cancel_after: Some((17, cancel.clone())),
        ..Default::default()
    };
    assert!(prepare(&raw, &[], INDEX_BYTES, &cancel, &mut work).is_none());
    assert_eq!(work.rows, 17);
    let cancel = CancellationToken::new();
    let mut work = Work {
        cancel_after: Some((18, cancel.clone())),
        ..Default::default()
    };
    assert!(scan(&raw, &[], Pointer::new((0.0, 0.0)), &cancel, &mut work).is_none());
    assert_eq!(work.rows, 9);
    let index = indexed(&raw, &[]);
    let cancel = CancellationToken::new();
    let mut work = Work {
        cancel_after: Some((17, cancel.clone())),
        ..Default::default()
    };
    index.lookup(Pointer::new((0.0, 0.0)), Some(&cancel), &mut work);
    assert_eq!(work.conversions, 17);
    assert!(
        Job::Query {
            pointer: Pointer::new((47.0, -122.0)),
            index: None
        }
        .run(&raw, &[], &cancel)
        .is_none()
    );
}
#[test]
fn native_worker_repaints_and_warm_frames_retain_no_raw_arc() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let context = egui::Context::default();
    let notifications = Arc::new(AtomicUsize::new(0));
    let notified = notifications.clone();
    context.set_request_repaint_callback(move |_| {
        notified.fetch_add(1, Ordering::SeqCst);
    });
    let base = Arc::new(
        (0..20_000)
            .map(|i| row(i, 47.0 + i as f64 * 0.001, -122.0, 30.0))
            .collect(),
    );
    let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
    let mut cache = HoverCache::default();
    assert!(matches!(
        cache.frame(1, &base, &overlays, (0.0, 0.0), || {
            super::super::repaint_wake(&context)
        }),
        Hover::Pending
    ));
    let deadline = Instant::now() + Duration::from_secs(10);
    while notifications.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(ready(&mut cache, 1, &base, &overlays, (0.0, 0.0)).is_none());
    assert_ne!(cache.worker_thread, Some(std::thread::current().id()));
    assert_eq!(cache.worker_rows, 20_000);
    assert_eq!(cache.worker_conversions, 20_000);
    assert_eq!(Arc::strong_count(&base), 1);
    assert_eq!(Arc::strong_count(&overlays), 1);
    for _ in 0..1000 {
        assert!(
            cache
                .frame(1, &base, &overlays, (0.0, 0.0), || panic!(
                    "warm/opacity frame cannot launch"
                ))
                .is_ready()
        );
    }
    assert_eq!(cache.worker_rows, 20_000);
    assert_eq!(notifications.load(Ordering::SeqCst), 1);
    eprintln!(
        "PA06 native: 20000 build center conversions, 0 further worker rows for 1000 warm frames, 1 egui repaint, raw strong counts1"
    );
}
#[test]
fn pending_click_and_menu_preserve_selection_and_never_become_empty_space() {
    let original = row(1, 47.0, -122.0, 30.0);
    let mut highlighted = Some(original.clone());
    let mut ruler = vec![(1.0, 2.0)];
    let mut amateur_selected = true;
    let mut nodes_selected = true;
    let pending = Hover::Pending;
    if pending.apply_map_click(false, &mut highlighted) {
        nodes_selected = false;
        if pending.is_empty_map(false) {
            ruler.push((3.0, 4.0));
            amateur_selected = false;
        }
    }
    assert_row(highlighted.clone(), Some(original.clone()));
    assert!(nodes_selected);
    assert!(amateur_selected);
    assert_eq!(ruler, [(1.0, 2.0)]);
    assert!(
        pending.apply_map_click(true, &mut highlighted),
        "link widgets remain usable"
    );
    assert_row(highlighted.clone(), Some(original.clone()));
    assert!(!pending.is_empty_map(true));
    let mut target = Some(original.clone());
    let mut pending_menu = false;
    pending.capture_menu(&mut target, &mut pending_menu);
    assert!(target.is_none());
    assert!(pending_menu, "no stale cell or false empty menu");
    let new = row(2, 47.0, -122.0, 300.0);
    Hover::Ready(Some(new.clone())).capture_menu(&mut target, &mut pending_menu);
    assert_row(target.clone(), Some(new.clone()));
    assert!(!pending_menu);
    Hover::Ready(None).capture_menu(&mut target, &mut pending_menu);
    assert!(target.is_none());
    assert!(!pending_menu);
    let miss = Hover::Ready(None);
    assert!(miss.apply_map_click(false, &mut highlighted));
    assert!(highlighted.is_none());
    assert!(miss.is_empty_map(false));
    assert!(!miss.is_empty_map(true));
}

#[test]
fn exact_resolution_bits_are_kept_even_for_signed_zero_and_nan_payloads() {
    let resolutions = [
        0.0,
        -0.0,
        f64::from_bits(0x7ff8000000000001),
        f64::from_bits(0x7ff8000000000002),
        f64::from_bits(0xfff8000000000001),
    ];
    let rows: Vec<_> = resolutions
        .into_iter()
        .enumerate()
        .map(|(i, res)| row(i as u32, 0.0, 0.0, res))
        .collect();
    let index = indexed(&rows, &[]);
    assert_eq!(index.resolutions.len(), 5);
    for pointer in [
        (0.0, 0.0),
        (-0.0, -0.0),
        (47.0, -122.0),
        (f64::NAN, f64::INFINITY),
    ] {
        let mut work = Work::default();
        let ordinal = index.lookup(Pointer::new(pointer), None, &mut work);
        assert_eq!(work.conversions, 5);
        assert_row(
            ordinal.map(|i| rows[i].clone()),
            oracle(&rows, &[], pointer).0,
        );
    }
}

#[test]
fn indexed_query_releases_old_generation_before_held_repaint() {
    // Three threads make the interleaving independent of the machine's CPU
    // count: one drives frames, one holds the wake, one builds the replacement.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap();
    pool.install(|| {
        struct ReleaseWake(mpsc::Sender<()>);
        impl Drop for ReleaseWake {
            fn drop(&mut self) { let _ = self.0.send(()); }
        }
        let base = Arc::new((0..129).map(|id| row(id,47.0,-122.0,id as f64+0.125)).collect());
        let overlays = Arc::new(crate::site_results::SiteResults::from(vec![]));
        let mut cache = HoverCache::default();
        assert_row(ready(&mut cache,1,&base,&overlays,(47.0,-122.0)),oracle(&base,&overlays,(47.0,-122.0)).0);
        let old_index = Arc::downgrade(cache.ready.as_ref().unwrap().index.as_ref().unwrap());
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (finished, finished_rx) = mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let release_guard = ReleaseWake(release);
        let wake = Wake::new(move || {
            let _ = entered.send(());
            // The guard releases this even if an assertion fails. The timeout
            // is only a last-resort test cleanup, never the ordering mechanism.
            let _ = release_rx.lock().unwrap().recv_timeout(Duration::from_secs(10));
            let _ = finished.send(());
        });
        assert!(matches!(cache.frame(1,&base,&overlays,(0.0,0.0),||wake),Hover::Pending));
        entered_rx.recv_timeout(Duration::from_secs(10)).expect("native query did not enter held wake");
        assert!(matches!(cache.frame(1,&base,&overlays,(0.0,0.0),||panic!("reply must already be published")),Hover::Ready(None)));
        assert!(cache.active.is_none(),"the old admission slot was acknowledged");
        assert_eq!(Arc::strong_count(&base),1);
        cache.invalidate();
        let replacement = Arc::new(crate::site_results::SiteResults::from(vec![row(9000,47.0,-122.0,30.0)]));
        assert_row(ready(&mut cache,2,&replacement,&overlays,(47.0,-122.0)),Some(replacement[0].clone()));
        assert!(cache.ready.as_ref().unwrap().index.is_some(),"a new index was actually built");
        assert!(matches!(finished_rx.try_recv(),Err(mpsc::TryRecvError::Empty)),"old wake must still be held");
        eprintln!("PA06 held-wake lifetime: replacement built; old index strong owners while old wake is held={}",old_index.strong_count());
        assert!(old_index.upgrade().is_none(),"acknowledged query must release its old index before publishing and repainting");
        drop(release_guard);
        finished_rx.recv_timeout(Duration::from_secs(10)).expect("held wake did not exit");
    });
}
