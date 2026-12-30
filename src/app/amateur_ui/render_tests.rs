use super::site_scores::MAX_SITE_SCORE_WORKERS;
use super::*;
use std::time::Duration;

fn marker() -> HamMarker {
    HamMarker {
        lat: 47.5,
        lon: -122.0,
        west: -122.1,
        south: 47.4,
        east: -121.9,
        north: 47.6,
        license_count: 1,
        address_count: 1,
        location_count: 1,
        representative_callsign: "K1UNICODE-λ".into(),
        representative_operator_class: "G".into(),
        single: Some(HamLicense {
            uls_id: 27,
            callsign: "K1UNICODE-λ".into(),
            status: "A".into(),
            operator_class: "G".into(),
            grant_date: Some("2020-01-01".into()),
            first_seen_date: Some("2020-01-02".into()),
            expired_date: Some("2030-01-01".into()),
            entity_name: "Synthetic license".into(),
            street: "Fixture road".into(),
            city: "Fixture city".into(),
            state: "WA".into(),
            zip: "00000".into(),
            lat: 47.5,
            lon: -122.0,
            location_quality: "address".into(),
        }),
    }
}
fn link() -> HamCandidateLink {
    HamCandidateLink {
        source_callsign: "K1UNICODE-λ".into(),
        target_callsign: "K2TARGET".into(),
        source_lat: 47.5,
        source_lon: -122.0,
        target_lat: 48.0,
        target_lon: -121.0,
        distance_m: 123.456,
        snr_forward: -0.0,
        snr_reverse: f64::INFINITY,
    }
}
fn state() -> AmateurUiState {
    // Consume the constructor's one metadata-probe event so it cannot arrive mid-test;
    // this fixture has no FCC catalog and never polls an auto-refresh request.
    let mut state = AmateurUiState::new(Some(
        &std::env::temp_dir().join("ridgecast-pa10-nonexistent-fixture"),
    ));
    // A ceiling, not a delay: the event arrives in milliseconds, but a CI runner that stalls
    // for several seconds (all four of one run's failures landed in the same second) must not
    // turn that into a test failure.
    let _ = state
        .event_rx
        .recv_timeout(Duration::from_secs(60))
        .unwrap();
    state.metadata_loaded = true;
    state.markers.publish(Arc::new(vec![marker(), marker()]));
    state.candidate_links.publish(Arc::new(vec![link()]));
    state
}
#[test]
fn render_snapshots_preserve_every_payload_and_order() {
    let state = state();
    assert_eq!(
        format!("{:?}", state.render_markers()),
        format!("{:?}", state.markers)
    );
    assert_eq!(
        format!("{:?}", state.render_links()),
        format!("{:?}", state.candidate_links)
    );
}
#[test]
fn repeated_paint_reuses_marker_and_link_payload_allocations() {
    let state = state();
    let mut copied_markers = 0;
    let mut copied_links = 0;
    for _ in 0..100 {
        let markers = state.render_markers();
        let links = state.render_links();
        copied_markers += markers
            .iter()
            .zip(state.markers.iter())
            .filter(|(a, b)| !std::ptr::eq(*a, *b))
            .count();
        copied_links += links
            .iter()
            .zip(state.candidate_links.iter())
            .filter(|(a, b)| !std::ptr::eq(*a, *b))
            .count();
    }
    eprintln!("PA10 actual paint payload copies: markers={copied_markers}, links={copied_links}");
    assert_eq!((copied_markers, copied_links), (0, 0));
}
// Counts how many locations `next_site_score_batch` examines; it is thread-local so parallel
// tests do not see each other's visits.
thread_local! { static SCORE_VISITS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
pub(super) fn record_score_visit() {
    SCORE_VISITS.set(SCORE_VISITS.get() + 1);
}
fn context() -> crate::app::amateur_render::ScoreContext {
    crate::app::amateur_render::ScoreContext {
        bits: [1, 2, 3, 4, 5, 6, 7, 0],
        coverage: None,
        terrain: std::sync::Weak::new(),
        terrain_revision: 0,
        land_cover_revision: None,
        land_cover: None,
        data: Default::default(),
        sample: crate::engine::site_finder::SiteSampleMode::HexCenter,
    }
}
/// Polls the render cache until its background build yields a view (up to 5 s) and returns it.
fn view_for(
    state: &mut AmateurUiState,
    ctx: &egui::Context,
) -> (
    crate::app::amateur_render::ViewKey,
    Arc<crate::app::amateur_render::View>,
) {
    let markers = state.render_markers();
    let links = state.render_links();
    let empty = Arc::new(crate::site_results::SiteResults::new());
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(view) = state.render_view.update(
            crate::app::amateur_render::ViewInputs {
                active: true,
                mode: HamColorMode::SiteFinderScore,
                markers: &markers,
                links: &links,
                base: &empty,
                overlays: &empty,
                loaded_revision: 0,
                complete: false,
                query_revision: state.query_revision,
            },
            ctx,
        ) {
            return view;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
}
#[test]
fn batch_completions_failures_and_partial_scores_keep_exact_next_batch_order() {
    let mut state = state();
    let ctx = egui::Context::default();
    state.markers = Default::default();
    state.markers.publish(Arc::new(
        (0..50)
            .map(|i| {
                let mut value = marker();
                value.lat = i as f64;
                value
            })
            .collect(),
    ));
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(context(), Some(view));
    let (revision, first) = state.begin_site_score_batch().unwrap();
    let (_, second) = state.begin_site_score_batch().unwrap();
    assert_eq!(first.len(), 16);
    assert_eq!(second.len(), 16);
    assert_eq!(first[0].0, 0.0);
    assert_eq!(second[0].0, 16.0);
    assert!(state.begin_site_score_batch().is_none());
    let score = crate::engine::site_finder::SiteScoreBreakdown {
        score: 12.5,
        count_good: 1,
        count_fair: 2,
        count_marg: 3,
        count_none: 4,
        ..Default::default()
    };
    state
        .event_tx
        .send(HamEvent::SiteScore {
            revision,
            location: (first[0].0.to_bits(), first[0].1.to_bits()),
            score,
        })
        .unwrap();
    state
        .event_tx
        .send(HamEvent::SiteScoreBatchFinished {
            revision,
            locations: first
                .iter()
                .map(|(a, b)| (a.to_bits(), b.to_bits()))
                .collect(),
            failed: true,
        })
        .unwrap();
    state.poll(&ctx);
    let (_, third) = state.begin_site_score_batch().unwrap();
    assert_eq!(
        third.iter().map(|p| p.0).collect::<Vec<_>>(),
        (32..48).map(|i| i as f64).collect::<Vec<_>>()
    );
    assert_eq!(state.site_score_failed.len(), 16);
    assert_eq!(
        state.site_score_cache[&(0.0f64.to_bits(), (-122.0f64).to_bits())].count_none,
        4
    );
    // A nominally finished batch without results remains eligible, as before.
    state
        .event_tx
        .send(HamEvent::SiteScoreBatchFinished {
            revision,
            locations: second
                .iter()
                .map(|(a, b)| (a.to_bits(), b.to_bits()))
                .collect(),
            failed: false,
        })
        .unwrap();
    state.poll(&ctx);
    let (_, retry) = state.begin_site_score_batch().unwrap();
    assert_eq!(retry, second);
    assert!(state.site_score_workers_in_flight <= MAX_SITE_SCORE_WORKERS);
}
#[test]
fn exhausted_warm_scheduler_does_zero_location_scans_and_cancellation_is_idempotent() {
    let mut state = state();
    let ctx = egui::Context::default();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(context(), Some(view));
    let (revision, batch) = state.begin_site_score_batch().unwrap();
    for &(lat, lon) in &batch {
        state
            .event_tx
            .send(HamEvent::SiteScore {
                revision,
                location: (lat.to_bits(), lon.to_bits()),
                score: Default::default(),
            })
            .unwrap();
    }
    state
        .event_tx
        .send(HamEvent::SiteScoreBatchFinished {
            revision,
            locations: batch
                .iter()
                .map(|(a, b)| (a.to_bits(), b.to_bits()))
                .collect(),
            failed: false,
        })
        .unwrap();
    state.poll(&ctx);
    assert!(state.begin_site_score_batch().is_none());
    SCORE_VISITS.set(0);
    for _ in 0..1000 {
        assert!(state.begin_site_score_batch().is_none());
    }
    assert_eq!(SCORE_VISITS.get(), 0);
    eprintln!("PA10 exhausted scheduler 1000 frames: zero desired-location visits");
    state.cancel_site_score_request();
    let canceled = state.site_score_revision;
    assert_ne!(canceled, revision);
    for _ in 0..1000 {
        state.cancel_site_score_request();
    }
    assert_eq!(state.site_score_revision, canceled);
    state
        .event_tx
        .send(HamEvent::SiteScore {
            revision,
            location: (99, 99),
            score: Default::default(),
        })
        .unwrap();
    state
        .event_tx
        .send(HamEvent::SiteScoreBatchFinished {
            revision,
            locations: vec![(99, 99)],
            failed: true,
        })
        .unwrap();
    state.poll(&ctx);
    assert!(!state.site_score_cache.contains_key(&(99, 99)));
    assert!(state.site_score_failed.is_empty());
}
#[test]
fn context_changes_clear_stale_scores_while_view_changes_keep_reusable_cache() {
    let mut state = state();
    let ctx = egui::Context::default();
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(context(), Some(view.clone()));
    state.site_score_cache.insert((1, 2), Default::default());
    let revision = state.site_score_revision;
    for _ in 0..1000 {
        state.prepare_site_score_request(context(), Some(view.clone()));
    }
    assert_eq!(state.site_score_revision, revision);
    assert!(state.site_score_cache.contains_key(&(1, 2)));
    state.prepare_site_score_request(context(), None);
    assert!(state.site_score_cache.contains_key(&(1, 2)));
    assert!(state.site_score_view.is_none());
    for field in 0..11 {
        let mut changed = context();
        match field {
            0..=6 => changed.bits[field] += 1,
            7 => changed.coverage = Some((1, 2, 3, 4)),
            8 => changed.terrain_revision = 2,
            9 => changed.land_cover_revision = Some(1),
            _ => changed.sample = crate::engine::site_finder::SiteSampleMode::HexHighest,
        };
        state.site_score_cache.insert((1, 2), Default::default());
        state.prepare_site_score_request(changed, Some(view.clone()));
        assert!(state.site_score_cache.is_empty());
    }
}
#[test]
fn actual_event_publication_defers_old_payload_retirement_and_rejects_stale_generations() {
    let mut state = state();
    let ctx = egui::Context::default();
    let held = state.render_markers();
    let mut fresh = marker();
    fresh.representative_callsign = "NEW".into();
    state
        .event_tx
        .send(HamEvent::Markers {
            revision: state.query_revision,
            markers: Arc::new(vec![fresh.clone()]),
        })
        .unwrap();
    state.poll(&ctx);
    assert_eq!(state.markers[0].representative_callsign, "NEW");
    fresh.representative_callsign = "LATEST".into();
    state
        .event_tx
        .send(HamEvent::Markers {
            revision: state.query_revision,
            markers: Arc::new(vec![fresh]),
        })
        .unwrap();
    for _ in 0..100 {
        state.poll(&ctx);
        assert!(state.deferred_event.is_some());
        assert_eq!(state.markers[0].representative_callsign, "NEW");
    }
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(5);
    while state.markers[0].representative_callsign != "LATEST" {
        state.poll(&ctx);
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(1));
    }
    let snapshot = state.render_markers();
    state.query_revision += 1;
    state
        .event_tx
        .send(HamEvent::Markers {
            revision: state.query_revision - 1,
            markers: Arc::new(vec![marker()]),
        })
        .unwrap();
    // Poll until the stale event has been consumed after its predecessor retires.
    for _ in 0..100 {
        state.poll(&ctx);
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(Arc::ptr_eq(&snapshot, &state.render_markers()));
    state
        .event_tx
        .send(HamEvent::CandidateLinks {
            revision: state.analysis_revision + 1,
            links: Arc::new(vec![]),
            elapsed_seconds: 5.0,
            pair_count: 3,
        })
        .unwrap();
    state.poll(&ctx);
    assert_eq!(state.candidate_links.len(), 1);
}
#[test]
fn old_batch_completions_release_slots_for_the_new_request_without_stale_scores() {
    let mut state = state();
    let ctx = egui::Context::default();
    state.markers = Default::default();
    state.markers.publish(Arc::new(
        (0..50)
            .map(|i| {
                let mut m = marker();
                m.lat = i as f64;
                m
            })
            .collect(),
    ));
    let view = view_for(&mut state, &ctx);
    state.prepare_site_score_request(context(), Some(view.clone()));
    let (old, first) = state.begin_site_score_batch().unwrap();
    let (_, second) = state.begin_site_score_batch().unwrap();
    state.cancel_site_score_request();
    let mut changed = context();
    changed.bits[0] += 1;
    state.prepare_site_score_request(changed, Some(view));
    assert!(state.begin_site_score_batch().is_none());
    for (expected_start, batch) in [(0.0, first), (16.0, second)] {
        state
            .event_tx
            .send(HamEvent::SiteScore {
                revision: old,
                location: (123, 456),
                score: Default::default(),
            })
            .unwrap();
        state
            .event_tx
            .send(HamEvent::SiteScoreBatchFinished {
                revision: old,
                locations: batch
                    .iter()
                    .map(|(a, b)| (a.to_bits(), b.to_bits()))
                    .collect(),
                failed: true,
            })
            .unwrap();
        state.poll(&ctx);
        assert!(!state.site_score_cache.contains_key(&(123, 456)));
        assert!(state.site_score_failed.is_empty());
        let (new, batch) = state.begin_site_score_batch().unwrap();
        assert_ne!(new, old);
        assert_eq!(batch[0].0, expected_start);
    }
}

#[path = "source_tests.rs"]
mod source_tests;

#[test]
fn scheduler_holds_view_retirement_until_replacement_or_cancel_then_destroys_on_worker() {
    let ui_thread = std::thread::current().id();
    for replace in [false, true] {
        let ctx = egui::Context::default();
        let mut state = state();
        let (tx, rx) = std::sync::mpsc::channel();
        state.render_view.on_view_drop = Some(tx);
        let view = view_for(&mut state, &ctx);
        state.prepare_site_score_request(context(), Some(view));
        // The real cache starts its native retirement worker before the
        // scheduler observes the changed view or disabled score mode.
        state.render_view.rebind();
        assert!(
            rx.recv_timeout(Duration::from_millis(100)).is_err(),
            "retirement must retain all desired collections until the scheduler releases them"
        );
        if replace {
            let mut replacement = super::render_tests::state();
            let next = view_for(&mut replacement, &ctx);
            state.prepare_site_score_request(context(), Some(next));
        } else {
            state.cancel_site_score_request();
        }
        assert_ne!(rx.recv_timeout(Duration::from_secs(60)).unwrap(), ui_thread);
    }
}
