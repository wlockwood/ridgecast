use super::*;
use crate::app::test_frame::RunTestFrame;
use std::time::{Duration, Instant};
include!("oracle.rs");
fn marker(lat: f64, lon: f64, locations: usize) -> HamMarker {
    HamMarker {
        lat,
        lon,
        west: lon,
        east: lon,
        south: lat,
        north: lat,
        license_count: locations,
        address_count: locations,
        location_count: locations,
        representative_callsign: "Synthetic".into(),
        representative_operator_class: "G".into(),
        single: None,
    }
}
fn link(a: (f64, f64), b: (f64, f64)) -> HamCandidateLink {
    HamCandidateLink {
        source_callsign: "A".into(),
        target_callsign: "B".into(),
        source_lat: a.0,
        source_lon: a.1,
        target_lat: b.0,
        target_lon: b.1,
        distance_m: 123.0,
        snr_forward: 5.0,
        snr_reverse: 10.0,
    }
}
fn site(lat: f64, lon: f64, resolution_m: f64, score: f32) -> SiteFinderResult {
    SiteFinderResult {
        explanation: std::sync::Arc::new(crate::jobs::SiteExplanation {
            calculation: None,
            target_points: None,
            diversity: None,
            evaluated_origin: None,
        }),
        lat,
        lon,
        resolution_m,
        score,
        base_score: score,
        count_good: 1,
        count_fair: 2,
        count_marg: 3,
        count_none: 4,
        count_unavailable: 5,
    }
}
fn bits(points: &[(f64, f64)]) -> Vec<Location> {
    points
        .iter()
        .map(|(a, b)| (a.to_bits(), b.to_bits()))
        .collect()
}
fn wait_until(mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !condition() {
        assert!(Instant::now() < deadline, "worker did not complete");
        std::thread::sleep(Duration::from_millis(1));
    }
}
#[test]
fn exact_original_desired_loaded_and_link_inputs_for_every_mode() {
    let markers = vec![
        marker(47.0, -122.0, 1),
        marker(47.0, -122.0, 1),
        marker(47.1, -122.0, 2),
        marker(-0.0, 0.0, 1),
        marker(0.0, 0.0, 1),
        marker(f64::NAN, 1.0, 1),
        marker(f64::INFINITY, 1.0, 0),
        marker(71.0, -156.0, 1),
    ];
    let links = vec![
        link((47.0, -122.0), (47.0, -122.0)),
        link((-0.0, 0.0), (0.0, 0.0)),
        link((47.0, -122.0), (71.0, -156.0)),
        link((47.0, -122.0), (71.0, -156.0)),
    ];
    for base in [
        vec![],
        vec![
            site(47.0, -122.0, 500.0, 2.0),
            site(71.0, -156.0, 500.0, 9.0),
        ],
    ] {
        let overlays = vec![
            site(47.0, -122.0, 100.0, 8.0),
            site(0.0, 0.0, 0.0, 2.0),
            site(f64::NAN, 0.0, 500.0, 2.0),
        ];
        let lookup = super::super::ui::map::HamSiteScoreLookup::new(&base, &overlays);
        for mode in HamColorMode::ALL {
            let actual = prepare(
                &markers,
                &links,
                mode,
                lookup.as_ref(),
                &CancellationToken::new(),
            )
            .unwrap();
            match mode {
                HamColorMode::SiteFinderScore => {
                    let original = OriginalSiteScoreLookup::new(&base, &overlays);
                    let (loaded, desired) = original_scores(&markers, original.as_ref());
                    assert_eq!(actual.loaded, loaded);
                    assert_eq!(bits(&actual.desired), bits(&desired));
                    assert_eq!(actual.desired_set, bits(&desired).into_iter().collect());
                    assert_eq!(actual.marker_visits, markers.len());
                    assert_eq!(actual.link_visits, 0);
                }
                HamColorMode::LinkCount => {
                    assert_eq!(actual.links, Some(original_links(&markers, &links)));
                    assert_eq!(actual.link_visits, links.len());
                }
                HamColorMode::LicenseClass => {
                    assert!(actual.loaded.is_empty());
                    assert!(actual.desired.is_empty());
                    assert!(actual.links.is_none());
                    assert_eq!((actual.marker_visits, actual.link_visits), (0, 0));
                }
            }
        }
    }
}
struct Fixture {
    markers: Arc<Vec<HamMarker>>,
    links: Arc<Vec<HamCandidateLink>>,
    base: Arc<crate::site_results::SiteResults>,
    overlays: Arc<crate::site_results::SiteResults>,
    active: bool,
    mode: HamColorMode,
    revision: u64,
    query: u64,
    complete: bool,
}
impl Fixture {
    fn new() -> Self {
        Self {
            markers: Arc::new(
                (0..1000)
                    .map(|i| marker(47.0 + i as f64 * 0.001, -122.0, 1))
                    .collect(),
            ),
            links: Arc::new(vec![link((47.0, -122.0), (47.0, -122.0))]),
            base: Arc::new(crate::site_results::SiteResults::from(vec![site(
                47.0, -122.0, 100.0, 5.0,
            )])),
            overlays: Arc::new(crate::site_results::SiteResults::new()),
            active: true,
            mode: HamColorMode::SiteFinderScore,
            revision: 0,
            query: 0,
            complete: true,
        }
    }
    fn inputs(&self) -> ViewInputs<'_> {
        ViewInputs {
            active: self.active,
            mode: self.mode,
            markers: &self.markers,
            links: &self.links,
            base: &self.base,
            overlays: &self.overlays,
            loaded_revision: self.revision,
            complete: self.complete,
            query_revision: self.query,
        }
    }
    fn ready(&self, cache: &mut ViewCache, ctx: &egui::Context) -> (ViewKey, Arc<View>) {
        let mut value = None;
        wait_until(|| {
            value = cache.update(self.inputs(), ctx);
            value.is_some()
        });
        value.unwrap()
    }
}
#[test]
fn real_worker_warm_frames_reuse_results_and_mode_changes_do_no_unneeded_work() {
    let ctx = egui::Context::default();
    for _ in 0..3 {
        let _ = ctx.run_test_frame(Default::default(), |_| {});
    }
    let wakes = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = wakes.clone();
    ctx.set_request_repaint_callback(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
    });
    let mut fixture = Fixture::new();
    let mut cache = ViewCache::default();
    assert!(cache.update(fixture.inputs(), &ctx).is_none());
    let (_, ready) = fixture.ready(&mut cache, &ctx);
    assert_eq!(ready.marker_visits, 1000);
    for _ in 0..1000 {
        let (_, same) = cache.update(fixture.inputs(), &ctx).unwrap();
        assert!(Arc::ptr_eq(&ready, &same));
    }
    assert!(wakes.load(Ordering::SeqCst) > 0);
    assert_eq!(Arc::strong_count(&fixture.base), 1);
    assert_eq!(Arc::strong_count(&fixture.markers), 1);
    eprintln!(
        "PA10 1000 warm frames: one 1000-marker construction; zero further marker/link visits, zero new view allocations"
    );
    drop(ready);
    fixture.mode = HamColorMode::LicenseClass;
    for _ in 0..1000 {
        assert!(cache.update(fixture.inputs(), &ctx).is_none());
    }
    fixture.mode = HamColorMode::LinkCount;
    let (_, ready) = fixture.ready(&mut cache, &ctx);
    assert_eq!((ready.marker_visits, ready.link_visits), (1000, 1));
    assert!(ready.desired.is_empty());
    drop(ready);
    fixture.active = false;
    assert!(cache.update(fixture.inputs(), &ctx).is_none());
}
#[test]
fn every_view_dependency_invalidates_equal_count_replacements_and_stale_palettes() {
    let ctx = egui::Context::default();
    let mut f = Fixture::new();
    let mut c = ViewCache::default();
    let (mut old, ready) = f.ready(&mut c, &ctx);
    drop(ready);
    for change in 0..6 {
        match change {
            0 => f.markers = Arc::new(f.markers.as_ref().clone()),
            1 => {
                f.base = Arc::new(crate::site_results::SiteResults::from(vec![site(
                    47.0, -122.0, 100.0, 8.0,
                )]))
            }
            2 => {
                f.overlays = Arc::new(crate::site_results::SiteResults::from(vec![site(
                    47.0, -122.0, 50.0, 9.0,
                )]))
            }
            3 => f.query += 1,
            4 => f.revision += 1,
            _ => f.complete = false,
        }
        assert!(c.update(f.inputs(), &ctx).is_none());
        let (key, result) = f.ready(&mut c, &ctx);
        assert!(key != old);
        old = key;
        if change == 1 {
            assert_eq!(
                result.loaded[&(47.0f64.to_bits(), (-122.0f64).to_bits())],
                8.0
            );
        }
        if change == 2 {
            assert_eq!(
                result.loaded[&(47.0f64.to_bits(), (-122.0f64).to_bits())],
                9.0
            );
        }
        if change == 5 {
            assert!(result.loaded.is_empty());
            assert_eq!(result.desired.len(), 1000);
        }
        drop(result);
    }
    f.mode = HamColorMode::LinkCount;
    let (old, ready) = f.ready(&mut c, &ctx);
    drop(ready);
    f.links = Arc::new(vec![link((47.0, -122.0), (99.0, 99.0))]);
    assert!(c.update(f.inputs(), &ctx).is_none());
    let (key, ready) = f.ready(&mut c, &ctx);
    assert!(key != old);
    assert_eq!(
        ready.links.as_ref().unwrap().0[&(47.0f64.to_bits(), (-122.0f64).to_bits())],
        1
    );
}
#[test]
fn held_source_read_defers_real_append_without_cow_and_supersession_is_bounded() {
    let ctx = egui::Context::default();
    let mut f = Fixture::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = std::sync::Mutex::new(release_rx);
    let captures = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = captures.clone();
    let mut c = ViewCache {
        before_read: Some(Arc::new(move || {
            count.fetch_add(1, Ordering::SeqCst);
            entered_tx.send(()).unwrap();
            release.lock().unwrap().recv().unwrap();
        })),
        ..Default::default()
    };
    let original = (*f.base).clone();
    assert!(c.update(f.inputs(), &ctx).is_none());
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(c.reading_site_results());
    for revision in 1..=1000 {
        f.revision = revision;
        assert!(c.update(f.inputs(), &ctx).is_none());
    }
    assert_eq!(captures.load(Ordering::SeqCst), 1);
    assert_eq!(Arc::strong_count(&f.base), 2);
    // Chunk publication can advance while the worker retains its old snapshot.
    let (tx, rx) = crate::site_results::latest_channel();
    tx.send(site(47.5, -122.0, 100.0, 7.0));
    Arc::make_mut(&mut f.base).extend([c.take_site_update(&rx).unwrap()]);
    assert!(original.is_prefix_of(&f.base));
    c.before_read = None;
    release_tx.send(()).unwrap();
    wait_until(|| !c.reading_site_results());
    assert_eq!(Arc::strong_count(&f.base), 1);
    let (_, ready) = f.ready(&mut c, &ctx);
    assert_eq!(
        ready.loaded[&(47.5f64.to_bits(), (-122.0f64).to_bits())],
        7.0
    );
    assert_eq!(captures.load(Ordering::SeqCst), 1);
}
struct DropProbe {
    tx: mpsc::Sender<std::thread::ThreadId>,
}
impl Drop for DropProbe {
    fn drop(&mut self) {
        let _ = self.tx.send(std::thread::current().id());
    }
}
#[test]
fn publication_retirement_and_clear_are_bounded_and_never_destroy_payloads_on_ui() {
    let ctx = egui::Context::default();
    let ui = std::thread::current().id();
    let (tx, rx) = mpsc::channel();
    let mut value = Published::default();
    value.tick(&ctx);
    value.publish(Arc::new(vec![DropProbe { tx: tx.clone() }]));
    let frame = value.snapshot();
    value.publish(Arc::new(vec![DropProbe { tx: tx.clone() }]));
    assert!(!value.can_publish());
    value.clear();
    assert!(value.is_empty());
    assert!(value.cleared.is_some());
    for _ in 0..1000 {
        value.clear();
        value.tick(&ctx);
        assert!(!value.can_publish());
    }
    assert!(rx.try_recv().is_err());
    drop(frame);
    wait_until(|| {
        value.tick(&ctx);
        value.can_publish()
    });
    for _ in 0..2 {
        assert_ne!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ui);
    }
    value.publish(Arc::new(vec![DropProbe { tx }]));
    let frame = value.snapshot();
    drop(value);
    assert!(rx.try_recv().is_err());
    drop(frame);
    assert_ne!(rx.recv_timeout(Duration::from_secs(5)).unwrap(), ui);
}
#[test]
fn canceled_preparation_returns_no_partial_palette() {
    let cancel = CancellationToken::new();
    cancel.cancel();
    let f = Fixture::new();
    for mode in HamColorMode::ALL {
        assert!(prepare(&f.markers, &f.links, mode, None, &cancel).is_none());
    }
    assert!(
        super::super::ui::map::HamSiteScoreLookup::new_cancellable(&f.base, &f.overlays, &cancel)
            .is_none()
    );
}
#[test]
fn every_completed_palette_color_matches_original_including_nonfinite_scores() {
    let mut f = Fixture::new();
    Arc::get_mut(&mut f.markers).unwrap().truncate(12);
    for (i, m) in Arc::get_mut(&mut f.markers).unwrap().iter_mut().enumerate() {
        m.representative_operator_class = [" T ", "G", "E", "A", "N", "P", "?", ""][i % 8].into();
        m.location_count = i % 3;
        m.license_count = 1 + i % 2;
    }
    let mut cache = HashMap::new();
    for (i, m) in f.markers.iter().enumerate() {
        cache.insert(
            (m.lat.to_bits(), m.lon.to_bits()),
            crate::engine::site_finder::SiteScoreBreakdown {
                score: [
                    f32::NAN,
                    f32::INFINITY,
                    f32::NEG_INFINITY,
                    -0.0,
                    0.0,
                    10000.0,
                ][i % 6],
                ..Default::default()
            },
        );
    }
    let mut colors = 0;
    for mode in HamColorMode::ALL {
        let lookup = super::super::ui::map::HamSiteScoreLookup::new(&f.base, &f.overlays);
        let view = prepare(
            &f.markers,
            &f.links,
            mode,
            lookup.as_ref(),
            &CancellationToken::new(),
        )
        .unwrap();
        let original = OriginalPalette {
            mode,
            loaded: &view.loaded,
            cached: &cache,
            links: &view.links,
        };
        for m in f.markers.iter() {
            assert_eq!(
                super::super::ui::map::ham_marker_color(mode, m, Some(&view), &cache),
                original.color(m)
            );
            colors += 1;
        }
    }
    assert_eq!(colors, 36);
    assert_eq!(
        super::super::ui::map::ham_marker_color(
            HamColorMode::LinkCount,
            &f.markers[0],
            None,
            &cache
        ),
        egui::Color32::from_rgb(105, 115, 125)
    );
}
#[test]
fn deterministic_randomized_lookup_and_desired_order_match_original() {
    let mut seed = 0x12345678u64;
    let mut next = || {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        seed >> 32
    };
    let mut compared = 0;
    for _ in 0..20 {
        let mut base = Vec::new();
        let mut markers = Vec::new();
        let mut links = Vec::new();
        for i in 0..100 {
            let lat = 47.0 + (next() % 20) as f64 * 0.0001;
            let lon = -122.0 + (next() % 20) as f64 * 0.0001;
            base.push(site(
                lat,
                lon,
                [50.0, 100.0, 500.0][i % 3],
                (next() % 100) as f32,
            ));
            markers.push(marker(lat, lon, (next() % 3) as usize));
            links.push(link((lat, lon), (47.0, -122.0)));
        }
        let overlays = base[20..40].iter().rev().cloned().collect::<Vec<_>>();
        let actual = super::super::ui::map::HamSiteScoreLookup::new(&base, &overlays).unwrap();
        let original = OriginalSiteScoreLookup::new(&base, &overlays).unwrap();
        for marker in &markers {
            assert_eq!(
                actual.score(marker.lat, marker.lon).map(f32::to_bits),
                original.score(marker.lat, marker.lon).map(f32::to_bits)
            );
            compared += 1;
        }
        let prepared = prepare(
            &markers,
            &links,
            HamColorMode::SiteFinderScore,
            Some(&actual),
            &CancellationToken::new(),
        )
        .unwrap();
        let (loaded, desired) = original_scores(&markers, Some(&original));
        assert_eq!(prepared.loaded, loaded);
        assert_eq!(bits(&prepared.desired), bits(&desired));
        let prepared = prepare(
            &markers,
            &links,
            HamColorMode::LinkCount,
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        assert_eq!(prepared.links, Some(original_links(&markers, &links)));
    }
    eprintln!(
        "PA10 independent legacy lookup comparisons={compared}, randomized desired/link palettes=40"
    );
}
#[test]
fn terrain_identity_and_configuration_revisions_invalidate_without_config_cloning() {
    let _offline = crate::engine::download_tracker::TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let config = crate::engine::terrain::TerrainManagerConfig {
        downloads_offline: true,
        enable_3dep: false,
        enable_3dep_s3_mirror: false,
        enable_glo30: false,
        enable_legacy_skadi_fallback: false,
        ..Default::default()
    };
    let manager = Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(directory.path().into()),
            config.clone(),
        ),
    );
    let other = Arc::new(
        crate::engine::terrain::TerrainManager::with_config_prepared(
            Some(directory.path().into()),
            config.clone(),
        ),
    );
    let key = ScoreContext {
        bits: [0; 8],
        coverage: None,
        terrain: Arc::downgrade(&manager),
        terrain_revision: manager.configuration_revision(),
        land_cover_revision: None,
        land_cover: None,
        data: Default::default(),
        sample: crate::engine::site_finder::SiteSampleMode::HexCenter,
    };
    let mut changed = key.clone();
    changed.terrain = Arc::downgrade(&other);
    assert!(changed != key);
    manager.update_config(crate::engine::terrain::TerrainManagerConfig {
        fallback_elevation_m: 123.0,
        ..config
    });
    changed = key.clone();
    changed.terrain_revision = manager.configuration_revision();
    assert!(changed != key);
    assert!(changed.terrain_revision.is_multiple_of(2));
}
#[test]
fn empty_and_equal_degree_palettes_keep_original_ranges_and_colors() {
    for markers in [
        vec![],
        vec![marker(47.0, -122.0, 1), marker(48.0, -122.0, 1)],
    ] {
        let cached = HashMap::new();
        let view = prepare(
            &markers,
            &[],
            HamColorMode::LinkCount,
            None,
            &CancellationToken::new(),
        )
        .unwrap();
        let links = Some(original_links(&markers, &[]));
        assert_eq!(view.links, links);
        let expected = OriginalPalette {
            mode: HamColorMode::LinkCount,
            loaded: &view.loaded,
            cached: &cached,
            links: &links,
        };
        for marker in &markers {
            assert_eq!(
                super::super::ui::map::ham_marker_color(
                    HamColorMode::LinkCount,
                    marker,
                    Some(&view),
                    &cached
                ),
                expected.color(marker)
            );
        }
    }
}
#[test]
fn cache_root_rebind_keeps_the_active_source_read_guard_until_release() {
    let root = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let f = Fixture::new();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release = std::sync::Mutex::new(release_rx);
    let mut state = crate::app::amateur_ui::AmateurUiState::new(Some(root.path()));
    state.render_view.before_read = Some(Arc::new(move || {
        entered_tx.send(()).unwrap();
        release.lock().unwrap().recv().unwrap();
    }));
    assert!(state.render_view.update(f.inputs(), &ctx).is_none());
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(state.render_view.reading_site_results());
    state.rebind_cache(&root.path().join("replacement"));
    let still_tracked = state.render_view.reading_site_results();
    let owners = Arc::strong_count(&f.base);
    release_tx.send(()).unwrap();
    wait_until(|| Arc::strong_count(&f.base) == 1);
    assert_eq!(owners, 2);
    assert!(
        still_tracked,
        "rebind must preserve the live read guard and worker slot"
    );
}
#[test]
fn root_epoch_rejects_a_ready_old_view_even_with_identical_source_pointers() {
    let ctx = egui::Context::default();
    let f = Fixture::new();
    let mut cache = ViewCache::default();
    let (old, ready) = f.ready(&mut cache, &ctx);
    drop(ready);
    cache.rebind();
    assert!(cache.update(f.inputs(), &ctx).is_none());
    let (new, ready) = f.ready(&mut cache, &ctx);
    assert!(old != new);
    assert_eq!(new.root_epoch, old.root_epoch + 1);
    assert_eq!(ready.marker_visits, 1000);
}
