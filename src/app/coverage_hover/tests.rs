use super::*;
use std::time::{Duration, Instant};
include!("oracle.rs");
/// A unit hexagon at `(x, y)`. `id` is stored in the red channel to identify the cell, and every
/// third id is marked `unavailable_offline`.
fn cell(id: u8, x: f64, y: f64, snr: f64) -> HexCell {
    HexCell {
        polygon: vec![
            (x, y),
            (x + 0.5, y),
            (x + 1.0, y + 0.5),
            (x + 1.0, y + 1.0),
            (x + 0.5, y + 1.0),
            (x, y + 0.5),
        ],
        color_rgba: (id, 2, 3, 4),
        snr_db: snr,
        unavailable_offline: id.is_multiple_of(3),
        best_unit: None,
    }
}
/// Polls the real worker until the lookup resolves (10 s timeout), yielding between frames.
fn ready(
    cache: &mut HoverCache,
    kind: Source,
    cells: &Arc<Vec<HexCell>>,
    point: (f64, f64),
) -> Option<usize> {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Lookup::Ready(row) = cache.frame(kind, cells, point, Wake::noop) {
            return row;
        }
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
}
#[test]
fn cold_coverage_hover_does_not_scan_polygons_on_ui() {
    let cells = Arc::new(
        (0..1000)
            .map(|i| cell((i % 255) as u8, i as f64 * 3.0, 1.0, 1.0))
            .collect(),
    );
    let mut cache = HoverCache::default();
    assert_eq!(
        cache.frame(Source::Raw, &cells, (-10.0, -10.0), Wake::noop),
        Lookup::Pending
    );
    assert_eq!(cache.ui_edges, 0);
}
#[test]
fn warm_misses_do_not_repeat_all_edge_tests() {
    let cells = Arc::new(
        (0..1000)
            .map(|i| cell((i % 255) as u8, i as f64 * 3.0, 1.0, 1.0))
            .collect(),
    );
    let mut cache = HoverCache::default();
    assert!(ready(&mut cache, Source::Raw, &cells, (-10.0, -10.0)).is_none());
    let before = cache.ui_edges;
    let mut legacy = 0;
    for _ in 0..100 {
        assert_eq!(
            cache.frame(Source::Raw, &cells, (-10.0, -10.0), Wake::noop),
            Lookup::Ready(None)
        );
        legacy += oracle(&cells, (-10.0, -10.0)).1;
    }
    eprintln!(
        "PA07 100 warm misses: legacy edge loops={legacy}, UI edge loops={}",
        cache.ui_edges - before
    );
    assert_eq!(legacy, 600_000);
    assert_eq!(cache.ui_edges - before, 0);
}
#[test]
fn exact_source_order_ties_and_first_nan_are_preserved() {
    for scores in [
        [1.0, 1.0, -1.0],
        [f64::NAN, 100.0, f64::INFINITY],
        [1.0, f64::NAN, 2.0],
        [-0.0, 0.0, -1.0],
    ] {
        let cells = Arc::new(
            scores
                .into_iter()
                .enumerate()
                .map(|(i, snr)| cell(i as u8, 1.0, 2.0, snr))
                .collect(),
        );
        assert_eq!(
            ready(&mut HoverCache::default(), Source::Raw, &cells, (1.5, 2.5)),
            oracle(&cells, (1.5, 2.5)).0
        );
    }
}
#[test]
fn menu_pending_never_serves_an_old_cell_or_wrong_snapshot_kind() {
    let cells = Arc::new(vec![cell(1, 1.0, 2.0, 3.0)]);
    let mut menu = MenuTarget::default();
    menu.capture(Source::Raw, &cells, Lookup::Ready(Some(0)));
    assert_eq!(menu.lookup(Source::Raw, &cells), Lookup::Ready(Some(0)));
    assert_eq!(menu.lookup(Source::Impact, &cells), Lookup::Pending);
    let replacement = Arc::new(vec![cell(2, 1.0, 2.0, 9.0)]);
    assert_eq!(menu.lookup(Source::Raw, &replacement), Lookup::Pending);
    menu.capture(Source::Raw, &replacement, Lookup::Pending);
    assert_eq!(menu.lookup(Source::Raw, &replacement), Lookup::Pending);
    menu.capture(Source::Processed, &replacement, Lookup::Ready(None));
    assert_eq!(
        menu.lookup(Source::Processed, &replacement),
        Lookup::Ready(None)
    );
}

/// Asserts the same source row was chosen and that the cell payload is bit-identical.
fn assert_result(cells: &[HexCell], actual: Option<usize>, expected: Option<usize>) {
    assert_eq!(
        actual, expected,
        "source ordinal and first tie/NaN winner must match"
    );
    if let (Some(a), Some(b)) = (actual, expected) {
        let (a, b) = (&cells[a], &cells[b]);
        assert_eq!(a.snr_db.to_bits(), b.snr_db.to_bits());
        assert_eq!(a.color_rgba, b.color_rgba);
        assert_eq!(a.unavailable_offline, b.unavailable_offline);
        assert_eq!(
            a.polygon
                .iter()
                .map(|p| (p.0.to_bits(), p.1.to_bits()))
                .collect::<Vec<_>>(),
            b.polygon
                .iter()
                .map(|p| (p.0.to_bits(), p.1.to_bits()))
                .collect::<Vec<_>>()
        );
        assert_eq!(
            serde_json::to_value(&a.best_unit).unwrap(),
            serde_json::to_value(&b.best_unit).unwrap()
        );
        if let (Some(a), Some(b)) = (&a.best_unit, &b.best_unit) {
            assert_eq!(a.winner_index, b.winner_index);
            assert!(Arc::ptr_eq(&a.nodes, &b.nodes));
            for (a, b) in a.margins.iter().zip(&b.margins) {
                assert_eq!(a.node_index, b.node_index);
                assert_eq!(a.fade_margin_db.to_bits(), b.fade_margin_db.to_bits());
            }
            for (a, b) in a.directional_margins.iter().zip(&b.directional_margins) {
                assert_eq!(a.node_index, b.node_index);
                assert_eq!(
                    a.tx_margin_db.map(f32::to_bits),
                    b.tx_margin_db.map(f32::to_bits)
                );
                assert_eq!(
                    a.rx_margin_db.map(f32::to_bits),
                    b.rx_margin_db.map(f32::to_bits)
                );
            }
        }
    }
}
fn build_index(cells: &[HexCell]) -> Arc<Index> {
    Index::build(
        cells,
        INDEX_BYTES,
        &CancellationToken::new(),
        &mut Work::default(),
    )
    .unwrap()
    .unwrap()
}
#[test]
fn indexed_arbitrary_polygons_match_exact_oracle_on_edges_vertices_and_nonfinite_points() {
    let polygons = vec![
        vec![],
        vec![(1.0, 1.0)],
        vec![(0.0, 0.0), (2.0, 2.0)],
        vec![
            (0.0, 0.0),
            (3.0, 0.0),
            (3.0, 1.0),
            (1.0, 1.0),
            (1.0, 3.0),
            (0.0, 3.0),
        ],
        vec![(0.0, 0.0), (3.0, 3.0), (0.0, 3.0), (3.0, 0.0)],
        vec![(1.0, 1.0), (1.0, 1.0), (2.0, 1.0), (2.0, 2.0), (1.0, 2.0)],
        vec![(-0.0, 0.0), (2.0, -0.0), (2.0, 2.0), (0.0, 2.0)],
        vec![(f64::NAN, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 2.0)],
        vec![
            (0.0, f64::INFINITY),
            (2.0, 0.0),
            (f64::NEG_INFINITY, 2.0),
            (0.0, f64::NAN),
        ],
        vec![(0.0, 0.0), (0.0, 1e308), (1e308, 1e308)],
        vec![(-f64::MAX, -f64::MAX), (f64::MAX, 0.0), (0.0, f64::MAX)],
        vec![(0.0, 0.0), (1e-300, 0.0), (1e-300, 1e-300), (0.0, 1e-300)],
    ];
    let scores = [
        -0.0,
        0.0,
        1.0,
        1.0,
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
    ];
    let mut comparisons = 0;
    for (case, poly) in polygons.into_iter().enumerate() {
        let mut cells = vec![
            cell(0, 0.0, 0.0, 1.0),
            cell(1, 0.0, 0.0, 1.0),
            cell(2, 2.0, 1.0, 2.0),
        ];
        cells[0].polygon = poly.clone();
        cells[1].polygon = poly.clone();
        let mut points = vec![
            (-1.0, -1.0),
            (0.0, 0.0),
            (0.5, 0.5),
            (1.0, 1.0),
            (2.0, 2.0),
            (1.5e308, 5e307),
            (f64::NAN, 0.0),
            (0.0, f64::NAN),
            (f64::INFINITY, 1.0),
            (f64::NEG_INFINITY, 1.0),
        ];
        for &(x, y) in &poly {
            points.extend([
                (x, y),
                (x.next_up(), y.next_down()),
                (x.next_down(), y.next_up()),
            ]);
        }
        for rotation in 0..scores.len() {
            for (i, c) in cells.iter_mut().enumerate() {
                c.snr_db = scores[(i + rotation + case) % scores.len()];
            }
            let index = build_index(&cells);
            for &point in &points {
                let actual = index.query(
                    &cells,
                    Point::new(point),
                    &CancellationToken::new(),
                    &mut Work::default(),
                );
                assert_result(&cells, actual, oracle(&cells, point).0);
                comparisons += 1;
            }
        }
    }
    eprintln!(
        "PA07 arbitrary polygon/boundary/nonfinite complete-source comparisons: {comparisons}"
    );
    assert_eq!(comparisons, 1680);
}
#[test]
fn finite_overflow_geometry_remains_candidate_outside_vertex_extrema() {
    let mut c = cell(7, 0.0, 0.0, 3.0);
    c.polygon = vec![(0.0, 0.0), (0.0, 1e308), (1e308, 1e308)];
    let cells = vec![c];
    let point = (1.5e308, 5e307);
    assert_eq!(
        oracle(&cells, point).0,
        Some(0),
        "baseline expression accepts beyond vertex max x"
    );
    let index = build_index(&cells);
    assert_eq!(index.fallback, [0]);
    assert!(index.entries.is_empty());
    assert_result(
        &cells,
        index.query(
            &cells,
            Point::new(point),
            &CancellationToken::new(),
            &mut Work::default(),
        ),
        Some(0),
    );
}
#[test]
fn source_order_is_restored_after_spatial_partition_including_first_nan() {
    let mut cells: Vec<_> = (0..100)
        .map(|i| cell(i, 100.0 - i as f64, 0.0, 1000.0))
        .collect();
    cells[3] = cell(3, 0.0, 0.0, f64::NAN);
    cells[99] = cell(99, 0.0, 0.0, f64::INFINITY);
    let index = build_index(&cells);
    assert!(index.nodes.len() > 1);
    assert_eq!(
        index.query(
            &cells,
            Point::new((0.5, 0.5)),
            &CancellationToken::new(),
            &mut Work::default()
        ),
        Some(3)
    );
    for c in &mut cells {
        c.snr_db = 1.0;
    }
    assert_eq!(
        index.query(
            &cells,
            Point::new((0.5, 0.5)),
            &CancellationToken::new(),
            &mut Work::default()
        ),
        Some(3)
    );
}
#[test]
fn executed_broad_phase_work_prunes_distant_polygons_and_retains_all_overlaps() {
    let cells: Vec<_> = (0..10_000)
        .map(|i| cell((i % 255) as u8, i as f64 * 3.0, 1.0, i as f64))
        .collect();
    let index = build_index(&cells);
    let mut work = Work::default();
    let point = (15000.5, 1.5);
    let actual = index.query(
        &cells,
        Point::new(point),
        &CancellationToken::new(),
        &mut work,
    );
    assert_result(&cells, actual, oracle(&cells, point).0);
    assert_eq!(work.polygons, 1);
    assert_eq!(work.edges, 6);
    let mut miss = Work::default();
    assert!(
        index
            .query(
                &cells,
                Point::new((-10.0, -10.0)),
                &CancellationToken::new(),
                &mut miss
            )
            .is_none()
    );
    assert_eq!(miss.edges, 0);
    assert_eq!(miss.nodes, 1);
    eprintln!(
        "PA07 10000 polygons: baseline60000 edges/query, indexed hit={} edges/{} tree nodes, miss={} edges/{} tree nodes; retained={}B, query budgeted={}B",
        work.edges,
        work.nodes,
        miss.edges,
        miss.nodes,
        index.retained_bytes(),
        index.with_query_bytes()
    );
    assert!(index.with_query_bytes() <= INDEX_BYTES);
    let overlaps: Vec<_> = (0..1000)
        .map(|i| cell((i % 255) as u8, 0.0, 0.0, i as f64))
        .collect();
    let index = build_index(&overlaps);
    let mut work = Work::default();
    assert_eq!(
        index.query(
            &overlaps,
            Point::new((0.5, 0.5)),
            &CancellationToken::new(),
            &mut work
        ),
        Some(999)
    );
    assert_eq!(work.edges, 6000);
}
#[test]
fn bounded_index_refusal_keeps_exact_worker_fallback() {
    let cells: Arc<Vec<HexCell>> = Arc::new(
        (0..1000)
            .map(|i| cell((i % 255) as u8, i as f64 * 3.0, 1.0, i as f64))
            .collect(),
    );
    let mut cache = HoverCache {
        budget: 0,
        ..Default::default()
    };
    for point in [(-10.0, -10.0), (30.5, 1.5)] {
        assert_result(
            &cells,
            ready(&mut cache, Source::Raw, &cells, point),
            oracle(&cells, point).0,
        );
    }
    assert_eq!(cache.worker_edges, 12000);
    assert_eq!(cache.worker_bounds_edges, 0);
    assert_eq!(cache.ui_edges, 0);
    assert!(cache.ready.as_ref().unwrap().is_none());
}
#[test]
fn raw_processed_impact_equal_count_and_streamed_changes_match_current_snapshot() {
    let mut cells = Arc::new(vec![cell(1, 0.0, 0.0, 3.0)]);
    let mut cache = HoverCache::default();
    for kind in [Source::Raw, Source::Processed, Source::Impact, Source::Raw] {
        assert!(matches!(
            cache.frame(kind, &cells, (0.5, 0.5), Wake::noop),
            Lookup::Pending
        ));
        assert_result(&cells, ready(&mut cache, kind, &cells, (0.5, 0.5)), Some(0));
    }
    let old = Arc::downgrade(&cells);
    let polygon = cells[0].polygon.as_ptr();
    Arc::make_mut(&mut cells)[0].snr_db = -0.0;
    assert!(old.upgrade().is_none());
    assert_eq!(
        cells[0].polygon.as_ptr(),
        polygon,
        "weak-only cache must not clone the polygon"
    );
    assert_result(
        &cells,
        ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)),
        Some(0),
    );
    cells = Arc::new(vec![cell(2, 100.0, 100.0, 9.0)]);
    assert!(ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)).is_none());
    Arc::make_mut(&mut cells).push(cell(3, 0.0, 0.0, 10.0));
    assert_result(
        &cells,
        ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)),
        Some(1),
    );
    let empty = Arc::new(vec![]);
    assert_eq!(
        cache.frame(Source::Raw, &empty, (0.5, 0.5), Wake::noop),
        Lookup::Ready(None)
    );
}
/// A launched hover job parked until the test calls `finish`, so tests control exactly when a
/// worker completes relative to cancellation and supersession.
struct Held {
    job: Job,
    point: Point,
    cancel: CancellationToken,
    tx: mpsc::Sender<Option<Reply>>,
    cells: Arc<Vec<HexCell>>,
}
impl Held {
    fn finish(self) {
        let reply = self
            .job
            .run(&self.cells, self.point, &CancellationToken::new());
        drop(self.cells);
        drop(self.job);
        self.tx.send(reply).unwrap();
    }
}
fn held(
    cache: &mut HoverCache,
    kind: Source,
    cells: &Arc<Vec<HexCell>>,
    point: (f64, f64),
    jobs: &mut Vec<Held>,
) -> Lookup {
    cache.frame_with(kind, cells, point, |job, point, cancel| {
        let (tx, rx) = mpsc::channel();
        jobs.push(Held {
            job,
            point,
            cancel,
            tx,
            cells: cells.clone(),
        });
        rx
    })
}
#[test]
fn superseding_snapshots_and_pointer_queries_keep_one_active_and_no_stale_answer() {
    let mut cells = Arc::new(vec![cell(0, 0.0, 0.0, 1.0)]);
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    for i in 1..=100 {
        cells = Arc::new(vec![cell(i, 0.0, 0.0, i as f64)]);
        assert_eq!(
            held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
            Lookup::Pending
        );
        assert_eq!(jobs.len(), 1);
        assert_eq!(Arc::strong_count(&cells), 1);
    }
    assert!(jobs[0].cancel.is_canceled());
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Pending
    );
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Ready(Some(0))
    );
    held(&mut cache, Source::Raw, &cells, (2.0, 2.0), &mut jobs);
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert!(jobs[0].cancel.is_canceled());
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Pending
    );
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Ready(Some(0))
    );
}
#[test]
fn generation_return_disconnect_and_drop_reject_obsolete_work() {
    let cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    let generation = cache.generation;
    held(&mut cache, Source::Impact, &cells, (0.5, 0.5), &mut jobs);
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert_ne!(cache.generation, generation);
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Pending
    );
    drop(jobs.pop());
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert_eq!(jobs.len(), 1);
    let cancel = jobs[0].cancel.clone();
    drop(cache);
    assert!(cancel.is_canceled());
}
#[test]
fn pending_writer_shows_completed_hover_then_appends_without_polygon_cow() {
    let mut cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let original = cells[0].polygon.as_ptr();
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    cache.begin_frame();
    assert!(!cache.prepare_write(&[&cells]));
    assert_eq!(Arc::strong_count(&cells), 2);
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Pending
    );
    assert_eq!(jobs.len(), 1);
    jobs.pop().unwrap().finish();
    assert!(!cache.prepare_write(&[&cells]));
    assert_eq!(Arc::strong_count(&cells), 1);
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Ready(Some(0)),
        "streamed cells must remain hoverable before next chunk"
    );
    assert!(
        !cache.prepare_write(&[&cells]),
        "second writer in same frame cannot skip the paint"
    );
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (9.0, 9.0), &mut jobs),
        Lookup::Pending
    );
    assert!(jobs.is_empty(), "waiting writer blocks fresh readers");
    cache.begin_frame();
    assert!(cache.prepare_write(&[&cells]));
    let key = Arc::downgrade(&cells);
    let mut chunk = vec![cell(2, 0.0, 0.0, 2.0)];
    let appended = chunk[0].polygon.as_ptr();
    Arc::make_mut(&mut cells).append(&mut chunk);
    cache.finish_write();
    assert_eq!(cells[0].polygon.as_ptr(), original);
    assert_eq!(cells[1].polygon.as_ptr(), appended);
    assert!(
        key.upgrade().is_none(),
        "content identity publishes at mutation"
    );
    assert_result(
        &cells,
        ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)),
        Some(1),
    );
}
#[test]
fn recolor_gate_handles_previous_snapshot_without_polygon_cow() {
    let current = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let mut previous = Arc::new(vec![cell(2, 0.0, 0.0, 2.0)]);
    let original = previous[0].polygon.as_ptr();
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &previous, (0.5, 0.5), &mut jobs);
    assert!(!cache.prepare_write(&[&current, &previous]));
    jobs.pop().unwrap().finish();
    assert!(!cache.prepare_write(&[&current, &previous]));
    cache.begin_frame();
    assert!(cache.prepare_write(&[&current, &previous]));
    Arc::make_mut(&mut previous)[0].color_rgba = (9, 8, 7, 6);
    cache.finish_write();
    assert_eq!(previous[0].polygon.as_ptr(), original);
    assert_eq!(previous[0].color_rgba, (9, 8, 7, 6));
}
#[test]
fn canceled_or_disconnected_reader_cannot_starve_a_pending_writer() {
    let cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert!(!cache.prepare_write(&[&cells]));
    jobs[0].cancel.cancel();
    drop(jobs.pop());
    assert!(!cache.prepare_write(&[&cells]));
    cache.begin_frame();
    assert!(cache.prepare_write(&[&cells]));
    cache.finish_write();
    assert_eq!(Arc::strong_count(&cells), 1);
    assert_result(
        &cells,
        ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)),
        Some(0),
    );
}
#[test]
fn cancellation_stops_both_geometry_preparation_and_exact_edge_loops() {
    let cells: Vec<_> = (0..1000)
        .map(|i| cell((i % 255) as u8, 0.0, 0.0, i as f64))
        .collect();
    for bounds in [true, false] {
        let cancel = CancellationToken::new();
        let mut work = Work {
            cancel_after: Some((17, cancel.clone())),
            ..Default::default()
        };
        if bounds {
            assert!(Index::build(&cells, INDEX_BYTES, &cancel, &mut work).is_none());
            assert_eq!(work.bounds_edges, 17);
        } else {
            assert!(
                exact(
                    &cells,
                    0..cells.len(),
                    Point::new((0.5, 0.5)),
                    &cancel,
                    &mut work
                )
                .is_none()
            );
            assert_eq!(work.edges, 17);
        }
    }
}
#[test]
fn native_worker_repaints_once_and_warm_frames_do_no_geometry_work() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let ctx = egui::Context::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    ctx.set_request_repaint_callback(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    let cells = Arc::new(
        (0..10_000)
            .map(|i| cell((i % 255) as u8, i as f64 * 3.0, 0.0, i as f64))
            .collect(),
    );
    let mut cache = HoverCache::default();
    assert_eq!(
        cache.frame(Source::Raw, &cells, (-10.0, -10.0), || {
            super::super::repaint_wake(&ctx)
        }),
        Lookup::Pending
    );
    let deadline = Instant::now() + Duration::from_secs(10);
    while wakes.load(Ordering::SeqCst) == 0 {
        assert!(Instant::now() < deadline);
        std::thread::yield_now();
    }
    assert!(ready(&mut cache, Source::Raw, &cells, (-10.0, -10.0)).is_none());
    assert_ne!(cache.worker_thread, Some(std::thread::current().id()));
    assert_eq!(cache.worker_bounds_edges, 60_000);
    assert_eq!(cache.worker_edges, 0);
    for _ in 0..1000 {
        assert_eq!(
            cache.frame(Source::Raw, &cells, (-10.0, -10.0), || panic!(
                "warm/opacity changes must not launch"
            )),
            Lookup::Ready(None)
        );
    }
    assert_eq!(cache.worker_bounds_edges, 60_000);
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert_eq!(Arc::strong_count(&cells), 1);
    eprintln!(
        "PA07 native:60000 build edge visits,0 exact miss edges,1000 warm frames add0 geometry work,1 egui repaint,raw strong1"
    );
}
#[test]
fn held_wake_releases_index_and_geometry_before_writer_and_new_generation() {
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(3)
        .build()
        .unwrap();
    pool.install(|| {
        struct Release(mpsc::Sender<()>);
        impl Drop for Release {
            fn drop(&mut self) {
                let _ = self.0.send(());
            }
        }
        let mut cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
        let original = cells[0].polygon.as_ptr();
        let mut cache = HoverCache::default();
        ready(&mut cache, Source::Raw, &cells, (0.5, 0.5));
        let old_index = Arc::downgrade(cache.ready.as_ref().unwrap().as_ref().unwrap());
        let (entered, entered_rx) = mpsc::channel();
        let (release, release_rx) = mpsc::channel();
        let (finished, finished_rx) = mpsc::channel();
        let release_rx = std::sync::Mutex::new(release_rx);
        let guard = Release(release);
        let wake = Wake::new(move || {
            let _ = entered.send(());
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(10));
            let _ = finished.send(());
        });
        cache.frame(Source::Raw, &cells, (5.0, 5.0), || wake);
        entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(!cache.prepare_write(&[&cells]));
        assert_eq!(Arc::strong_count(&cells), 1);
        cache.begin_frame();
        assert!(cache.prepare_write(&[&cells]));
        Arc::make_mut(&mut cells)[0].color_rgba = (9, 9, 9, 9);
        cache.finish_write();
        assert_eq!(cells[0].polygon.as_ptr(), original);
        assert_result(
            &cells,
            ready(&mut cache, Source::Raw, &cells, (0.5, 0.5)),
            Some(0),
        );
        assert!(matches!(
            finished_rx.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(old_index.upgrade().is_none());
        drop(guard);
        finished_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    });
}

/// A coverage update with distinguishable progress fields derived from `id`.
fn update(
    version: u64,
    id: usize,
    hexes: Vec<HexCell>,
    finished: bool,
) -> crate::jobs::CoverageUpdate {
    crate::jobs::CoverageUpdate {
        hexes,
        grid_resolution_m: Some(id as f64 + 0.25),
        is_finished: finished,
        solved_new_coverage: false,
        is_preview: false,
        version,
        processed_units: id,
        total_units: 99,
        node_progress: None,
        finished_node: None,
        phases: vec![],
        duration_ms: Some(id as u64),
        outcome: None,
        timing: None,
        best_unit_node_colors: None,
        best_unit_adjacency: None,
        free_space_centers: finished.then_some(vec![(1.0, 2.0)]),
    }
}
#[test]
fn real_pending_update_handoff_preserves_chunks_control_terminal_and_version_order() {
    let mut cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let original = cells[0].polygon.as_ptr();
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    let mut pending = None;
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    let (tx, rx) = mpsc::sync_channel(3);
    let chunk = vec![cell(2, 0.0, 0.0, 2.0)];
    let incoming = chunk[0].polygon.as_ptr();
    tx.send(update(5, 1, chunk, false)).unwrap();
    tx.send(update(5, 2, vec![], false)).unwrap();
    tx.send(update(5, 3, vec![], true)).unwrap();
    for _ in 0..3 {
        assert!(
            take_update(
                &mut cache,
                &mut pending,
                &rx,
                &cells,
                Publication {
                    version: 5,
                    started: true
                }
            )
            .is_none()
        );
        assert_eq!(pending.as_ref().unwrap().processed_units, 1);
    }
    jobs.pop().unwrap().finish();
    assert!(
        take_update(
            &mut cache,
            &mut pending,
            &rx,
            &cells,
            Publication {
                version: 5,
                started: true
            }
        )
        .is_none()
    );
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Ready(Some(0))
    );
    cache.begin_frame();
    let mut chunk = take_update(
        &mut cache,
        &mut pending,
        &rx,
        &cells,
        Publication {
            version: 5,
            started: true,
        },
    )
    .unwrap();
    assert_eq!(chunk.processed_units, 1);
    Arc::make_mut(&mut cells).append(&mut chunk.hexes);
    assert_eq!(cells[0].polygon.as_ptr(), original);
    assert_eq!(cells[1].polygon.as_ptr(), incoming);
    let control = take_update(
        &mut cache,
        &mut pending,
        &rx,
        &cells,
        Publication {
            version: 5,
            started: true,
        },
    )
    .unwrap();
    assert_eq!(control.processed_units, 2);
    assert!(!control.is_finished);
    assert_eq!(control.grid_resolution_m, Some(2.25));
    let terminal = take_update(
        &mut cache,
        &mut pending,
        &rx,
        &cells,
        Publication {
            version: 5,
            started: true,
        },
    )
    .unwrap();
    assert_eq!(terminal.processed_units, 3);
    assert!(terminal.is_finished);
    assert_eq!(terminal.duration_ms, Some(3));
    assert_eq!(terminal.free_space_centers, Some(vec![(1.0, 2.0)]));
    assert!(pending.is_none());
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    tx.send(update(4, 4, vec![cell(4, 0.0, 0.0, 4.0)], false))
        .unwrap();
    assert_eq!(
        take_update(
            &mut cache,
            &mut pending,
            &rx,
            &cells,
            Publication {
                version: 6,
                started: true
            }
        )
        .unwrap()
        .version,
        4,
        "superseded messages reach unchanged version filter without blocking on reader"
    );
    tx.send(update(6, 5, vec![cell(5, 0.0, 0.0, 5.0)], false))
        .unwrap();
    let mut first = take_update(
        &mut cache,
        &mut pending,
        &rx,
        &cells,
        Publication {
            version: 6,
            started: false,
        },
    )
    .unwrap();
    let previous = std::mem::take(&mut cells);
    Arc::make_mut(&mut cells).append(&mut first.hexes);
    assert_eq!(previous[0].polygon.as_ptr(), original);
    assert_eq!(cells.len(), 1);
    assert_eq!(cells[0].color_rgba.0, 5);
}

#[test]
fn handoff_completed_hover_requests_the_following_publication_frame() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert!(!cache.prepare_write(&[&cells]));
    jobs.pop().unwrap().finish();
    assert!(!cache.prepare_write(&[&cells]));
    let ctx = egui::Context::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let count = wakes.clone();
    ctx.set_request_repaint_callback(move |_| {
        count.fetch_add(1, Ordering::SeqCst);
    });
    assert_eq!(
        cache.frame(Source::Raw, &cells, (0.5, 0.5), || {
            super::super::repaint_wake(&ctx)
        }),
        Lookup::Ready(Some(0))
    );
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        1,
        "ready hover must schedule publication's following frame without an incidental redraw"
    );
}
#[test]
fn handoff_progress_message_does_not_release_a_waiting_palette_writer() {
    let cells = Arc::new(vec![cell(1, 0.0, 0.0, 1.0)]);
    let mut cache = HoverCache::default();
    let mut jobs = Vec::new();
    held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs);
    assert!(!cache.prepare_write(&[&cells]));
    jobs.pop().unwrap().finish();
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (0.5, 0.5), &mut jobs),
        Lookup::Ready(Some(0))
    );
    let (tx, rx) = mpsc::sync_channel(1);
    tx.send(update(5, 7, vec![], false)).unwrap();
    let control = take_update(
        &mut cache,
        &mut None,
        &rx,
        &cells,
        Publication {
            version: 5,
            started: true,
        },
    )
    .unwrap();
    assert_eq!(control.processed_units, 7);
    assert_eq!(
        held(&mut cache, Source::Raw, &cells, (9.0, 9.0), &mut jobs),
        Lookup::Pending
    );
    assert!(
        jobs.is_empty(),
        "unrelated progress cannot admit a new reader ahead of pending recolor"
    );
}

#[test]
fn returned_cell_and_menu_preserve_original_complete_best_unit_details() {
    let mut selected = cell(9, 0.0, 0.0, -0.0);
    selected.color_rgba = (0, 205, 100, 190);
    selected.best_unit = Some(crate::jobs::BestUnitCoverage {
        nodes: vec![crate::jobs::CoverageNodeSummary {
            id: 42,
            name: "Frozen owner".into(),
        }]
        .into(),
        winner_index: 0,
        margins: vec![crate::jobs::CoverageNodeMargin {
            node_index: 0,
            fade_margin_db: f32::from_bits(0x7fc00007),
        }],
        directional_margins: vec![crate::jobs::CoverageNodeDirectionalMargins {
            node_index: 0,
            tx_margin_db: Some(-0.0),
            rx_margin_db: None,
        }],
    });
    let cells = Arc::new(vec![selected]);
    let mut cache = HoverCache::default();
    let mut menu = MenuTarget::default();
    let ordinal = ready(&mut cache, Source::Impact, &cells, (0.5, 0.5));
    menu.capture(Source::Impact, &cells, Lookup::Ready(ordinal));
    let shown = &cells[menu.lookup(Source::Impact, &cells).ordinal().unwrap()];
    assert!(std::ptr::eq(shown, &cells[0]));
    assert_eq!(shown.snr_db.to_bits(), (-0.0f64).to_bits());
    assert_eq!(shown.color_rgba, (0, 205, 100, 190));
    assert!(shown.unavailable_offline);
    let details = shown.best_unit.as_ref().unwrap();
    assert_eq!(details.nodes[0].id, 42);
    assert_eq!(details.nodes[0].name, "Frozen owner");
    assert_eq!(details.winner_index, 0);
    assert_eq!(details.margins[0].fade_margin_db.to_bits(), 0x7fc00007);
    assert_eq!(
        details.directional_margins[0]
            .tx_margin_db
            .map(f32::to_bits),
        Some((-0.0f32).to_bits())
    );
    assert!(details.directional_margins[0].rx_margin_db.is_none());
    assert_eq!(
        menu.lookup(Source::Raw, &cells),
        Lookup::Pending,
        "impact color cannot become a normal coverage band"
    );
}
