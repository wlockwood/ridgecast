use super::*;
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
fn id(x: u32) -> TileId {
    TileId { x, y: 44, zoom: 10 }
}
fn content() -> ColorImage {
    ColorImage::filled([256, 256], Color32::from_rgb(71, 129, 241))
}
fn wait(mut done: impl FnMut() -> bool) {
    let until = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < until, "worker timed out");
        std::thread::sleep(Duration::from_millis(1));
    }
}
#[test]
fn pa08_two_admitted_jobs_opacity_keeps_content_and_drops_source_before_wake() {
    let ctx = Context::default();
    let mut tiles = OpacityTiles::with_worker_count(ctx, 9, 2);
    let ids = HashSet::from([id(1), id(2), id(3)]);
    tiles.set_visible(ids.clone());
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let source = Arc::new(vec![3u8; 100]);
    let weak = Arc::downgrade(&source);
    tiles.at(id(1), 128, move |_, _| {
        let _source = source;
        entered_tx.send(()).unwrap();
        release_rx.recv().unwrap();
        Some(content())
    });
    entered_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let (second_tx, second_rx) = mpsc::channel();
    let (finish_tx, finish_rx) = mpsc::channel();
    tiles.at(id(2), 128, move |_, _| {
        second_tx.send(()).unwrap();
        finish_rx.recv().unwrap();
        Some(content())
    });
    second_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    assert!(
        tiles
            .at(id(3), 128, |_, _| panic!("third job exceeded admission"))
            .is_none()
    );
    assert_eq!(tiles.active.len(), 2);
    for _ in 0..50 {
        tiles.invalidate_paint();
        assert_eq!(tiles.active.len(), 2);
    }
    release_tx.send(()).unwrap();
    finish_tx.send(()).unwrap();
    wait(|| {
        tiles.poll();
        tiles.active.is_empty()
    });
    assert!(weak.upgrade().is_none());
    assert_eq!(tiles.content.len(), 2);
    assert!(tiles.cache.is_empty());
    wait(|| {
        tiles
            .at(id(1), 3, |_, _| {
                panic!("opacity resampled retained content")
            })
            .is_some()
    });
    assert_eq!(
        tiles.multiply[&id(1)].1,
        super::super::blend::unmultiplied_rgba(&ColorImage::filled(
            [256, 256],
            Color32::from_rgba_unmultiplied(71, 129, 241, 3)
        ))
    );
}
#[test]
fn pa08_content_and_viewport_cancel_stale_jobs_without_poisoning_admission() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    tiles.set_visible(HashSet::from([id(7)]));
    let (tx, rx) = mpsc::channel();
    let (go, ready) = mpsc::channel();
    tiles.at(id(7), 255, move |version, _| {
        tx.send(version.clone()).unwrap();
        ready.recv().unwrap();
        Some(content())
    });
    let token = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    tiles.invalidate_content();
    assert_ne!(token.load(Ordering::Relaxed), 0);
    go.send(()).unwrap();
    wait(|| {
        tiles.poll();
        tiles.active.is_empty()
    });
    assert!(tiles.content.is_empty());
    assert!(tiles.cache.is_empty());
    wait(|| tiles.at(id(7), 255, |_, _| Some(content())).is_some());
    tiles.invalidate_paint();
    tiles.set_visible(HashSet::new());
    assert!(tiles.content.is_empty());
    assert!(
        tiles
            .at(id(7), 255, |_, _| panic!("hidden tile scheduled"))
            .is_none()
    );
    tiles.set_visible(HashSet::from([id(7)]));
    wait(|| tiles.at(id(7), 255, |_, _| Some(content())).is_some());
}
#[test]
fn pa08_intermediate_budget_eviction_and_upload_frame_budget() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    tiles.set_visible((0..65).map(id).collect());
    for i in 0..65 {
        tiles.retain_content(id(i), Arc::new(content()));
    }
    assert_eq!(tiles.content_bytes, CONTENT_BYTES);
    assert_eq!(tiles.content.len(), 64);
    assert!(!tiles.content.contains_key(&id(0)));
    let sampled = Arc::new(AtomicUsize::new(0));
    let counter = sampled.clone();
    tiles.at(id(0), 1, move |_, _| {
        counter.fetch_add(65_536, Ordering::Relaxed);
        Some(content())
    });
    wait(|| {
        tiles.poll();
        tiles.cache.contains_key(&id(0))
    });
    assert_eq!(sampled.load(Ordering::Relaxed), 65_536);
    assert!(tiles.content_bytes <= CONTENT_BYTES);
    tiles.queue_test_image(id(10), content());
    tiles.queue_test_image(id(11), content());
    tiles.set_visible(HashSet::from([id(0), id(10), id(11)]));
    tiles.poll();
    assert_eq!(tiles.uploads, 2);
    tiles.queue_test_image(id(12), content());
    tiles.uploads = UPLOADS_PER_FRAME;
    tiles.poll();
    assert!(!tiles.cache.contains_key(&id(12)));
    tiles.set_visible(HashSet::from([id(12)]));
    tiles.poll();
    assert!(tiles.cache.contains_key(&id(12)));
}
#[test]
fn pa08_recolor_checks_cancellation_and_preserves_every_channel_alpha() {
    let colors: Vec<_> = (0..=255)
        .flat_map(|v| [Color32::from_rgb(v, 255 - v, v / 2), Color32::TRANSPARENT])
        .collect();
    let content = ColorImage::new([256, 2], colors);
    let zero = AtomicUsize::new(0);
    for alpha in 0..=255 {
        let (image, bytes) = recolor(&content, alpha, &zero, &zero, 0).unwrap();
        for ((source, actual), rgba) in content
            .pixels
            .iter()
            .zip(&image.pixels)
            .zip(bytes.as_chunks::<4>().0)
        {
            let expected = if source.a() == 0 {
                Color32::TRANSPARENT
            } else {
                Color32::from_rgba_unmultiplied(source.r(), source.g(), source.b(), alpha)
            };
            assert_eq!(*actual, expected);
            assert_eq!(*rgba, expected.to_srgba_unmultiplied());
        }
    }
    assert!(recolor(&content, 12, &AtomicUsize::new(1), &zero, 0).is_none());
    assert!(recolor(&content, 12, &zero, &AtomicUsize::new(1), 0).is_none());
}

#[test]
fn pa08_held_wake_releases_old_payload_before_new_generation_admission() {
    let ctx = Context::default();
    let (waking_tx, waking_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    struct Release(Option<mpsc::Sender<()>>);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(tx) = self.0.take() {
                let _ = tx.send(());
            }
        }
    }
    let release = Release(Some(release_tx));
    let released = Arc::new(std::sync::Mutex::new(release_rx));
    let once = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut tiles = OpacityTiles::with_worker_count(ctx, 9, 2);
    tiles.wake = Arc::new(move || {
        if !once.swap(true, Ordering::Relaxed) {
            waking_tx.send(()).unwrap();
            let _ = released.lock().unwrap().recv();
        }
    });
    tiles.set_visible(HashSet::from([id(80)]));
    let source = Arc::new(vec![0u8; 4096]);
    let source_weak = Arc::downgrade(&source);
    tiles.at(id(80), 255, move |_, _| {
        let _source = source;
        Some(content())
    });
    waking_rx.recv_timeout(Duration::from_secs(10)).unwrap();
    tiles.poll();
    let old = Arc::downgrade(&tiles.content[&id(80)].image);
    tiles.invalidate_content();
    let old_released = old.upgrade().is_none();
    let source_released = source_weak.upgrade().is_none();
    wait(|| tiles.at(id(80), 31, |_, _| Some(content())).is_some());
    let new_ready = tiles.cache.contains_key(&id(80));
    drop(release);
    assert!(
        old_released,
        "acknowledged old content retained across wake"
    );
    assert!(source_released, "sampling source retained across wake");
    assert!(new_ready);
}

#[test]
fn pa08_native_completion_requests_real_egui_repaint() {
    let ctx = Context::default();
    let wakes = Arc::new(AtomicUsize::new(0));
    let observed = wakes.clone();
    ctx.set_request_repaint_callback(move |_| {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    let mut tiles = OpacityTiles::with_worker_count(ctx, 9, 2);
    tiles.set_visible(HashSet::from([id(91)]));
    tiles.at(id(91), 255, |_, _| Some(content()));
    wait(|| wakes.load(Ordering::Relaxed) > 0);
    wait(|| tiles.at(id(91), 255, |_, _| panic!("duplicate")).is_some());
    assert!(wakes.load(Ordering::Relaxed) > 0);
}

#[test]
fn zoom_change_retains_previous_tiles_until_new_zoom_is_covered() {
    let ctx = Context::default();
    let mut tiles = OpacityTiles::new(ctx, 9);
    let tile_z10 = id(100);
    tiles.set_visible(HashSet::from([tile_z10]));

    // Render tile at zoom 10 so it's in cache.
    wait(|| tiles.at(tile_z10, 255, |_, _| Some(content())).is_some());
    assert!(tiles.get_tile(&tile_z10).is_some());

    // Zoom in to zoom 11.
    let tile_z11 = TileId {
        x: 200,
        y: 88,
        zoom: 11,
    };
    tiles.set_visible(HashSet::from([tile_z11]));

    // Previous zoom is recorded and zoom 10 tile is still retained in cache.
    assert_eq!(tiles.previous_zoom(), Some(10));
    assert!(tiles.get_tile(&tile_z10).is_some());

    // Zoom 11 tile is not yet in cache, so retained tile remains.
    assert!(!tiles.cache.contains_key(&tile_z11));

    // Now render the zoom 11 tile so it becomes cached.
    wait(|| tiles.at(tile_z11, 255, |_, _| Some(content())).is_some());
    assert!(tiles.get_tile(&tile_z11).is_some());

    // The new tile is still fading in, so the fallback stays beneath it...
    assert_eq!(tiles.previous_zoom(), Some(10));
    assert!(tiles.get_tile(&tile_z10).is_some());

    // ...and is released once the fade has finished and everything visible is covered.
    std::thread::sleep(FADE_IN + Duration::from_millis(30));
    tiles.set_visible(HashSet::from([tile_z11]));
    assert_eq!(tiles.previous_zoom(), None);
}

#[test]
fn freshly_built_tiles_fade_in_but_recolours_do_not() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let tile = id(310);
    tiles.set_visible(HashSet::from([tile]));
    wait(|| tiles.at(tile, 255, |_, _| Some(content())).is_some());
    assert!(tiles.fade(&tile) < 1.0, "a freshly sampled tile fades in");

    std::thread::sleep(FADE_IN + Duration::from_millis(30));
    assert_eq!(tiles.fade(&tile), 1.0);

    // An opacity change recolours retained content; flashing every tile from transparent
    // while a slider drags would be worse than the instant swap.
    tiles.invalidate_paint();
    wait(|| {
        tiles
            .at(tile, 128, |_, _| panic!("opacity resampled content"))
            .is_some()
    });
    assert_eq!(tiles.fade(&tile), 1.0);
}

#[test]
fn prefetched_ring_tiles_show_without_resampling_or_fading() {
    let mut tiles = OpacityTiles::with_worker_count(Context::default(), 9, 4);
    let (visible, ring) = (id(320), id(321));
    tiles.set_visible(HashSet::from([visible]));
    tiles.set_prefetch(HashSet::from([ring, visible]));
    assert!(tiles.wants_prefetch(&ring));
    assert!(
        !tiles.wants_prefetch(&visible),
        "visible tiles are not prefetch"
    );

    let builds = Arc::new(AtomicUsize::new(0));
    let counter = builds.clone();
    tiles.prefetch(ring, 255, move |_, _| {
        counter.fetch_add(1, Ordering::Relaxed);
        Some(content())
    });
    wait(|| {
        tiles.poll();
        tiles.cache.contains_key(&ring)
    });
    assert!(!tiles.wants_prefetch(&ring), "built tiles are not rebuilt");

    // Pan so the ring tile is on screen: it appears at once, whole and unfaded.
    tiles.set_visible(HashSet::from([ring]));
    assert!(
        tiles
            .at(ring, 255, |_, _| panic!("prefetched tile resampled"))
            .is_some()
    );
    assert_eq!(tiles.fade(&ring), 1.0);
    assert_eq!(builds.load(Ordering::Relaxed), 1);
}

#[test]
fn prefetch_leaves_a_worker_free_for_visible_tiles() {
    let mut tiles = OpacityTiles::with_worker_count(Context::default(), 9, 2);
    let visible = id(330);
    let ring: Vec<_> = (331..334).map(id).collect();
    tiles.set_visible(HashSet::from([visible]));
    tiles.set_prefetch(ring.iter().copied().collect());

    let (started, running) = mpsc::channel();
    let (release, released) = mpsc::channel();
    tiles.prefetch(ring[0], 255, move |_, _| {
        started.send(()).unwrap();
        released.recv_timeout(Duration::from_secs(10)).unwrap();
        Some(content())
    });
    running.recv_timeout(Duration::from_secs(10)).unwrap();

    // One of two workers is busy with prefetch; the other is reserved for the view.
    assert!(!tiles.wants_prefetch(&ring[1]));
    tiles.prefetch(ring[1], 255, |_, _| {
        panic!("prefetch took the reserved worker")
    });
    assert_eq!(tiles.active.len(), 1);
    let _ = tiles.at(visible, 255, |_, _| Some(content()));
    assert_eq!(
        tiles.active.len(),
        2,
        "visible tile got the reserved worker"
    );
    release.send(()).unwrap();
}

#[test]
fn prefetch_is_dropped_when_the_zoom_changes() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    tiles.set_visible(HashSet::from([id(340)]));
    tiles.set_prefetch(HashSet::from([id(341)]));
    wait(|| tiles.at(id(340), 255, |_, _| Some(content())).is_some());
    let zoomed = TileId {
        x: 700,
        y: 90,
        zoom: 11,
    };
    tiles.set_visible(HashSet::from([zoomed]));
    assert!(tiles.prefetch.is_empty());
    assert!(!tiles.wants_prefetch(&id(341)));
}

#[test]
fn offscreen_textures_are_bounded_and_the_newest_survive() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let total = OFFSCREEN_TEXTURES as u32 + 10;
    for x in 0..total {
        tiles.queue_test_image(id(500 + x), content());
        tiles.uploads = 0;
        tiles.poll();
    }
    assert_eq!(tiles.cache.len(), total as usize);

    // Pan to a single other tile: everything else is now offscreen.
    tiles.set_visible(HashSet::from([id(499)]));
    assert_eq!(tiles.cache.len(), OFFSCREEN_TEXTURES);
    assert!(
        tiles.cache.contains_key(&id(500 + total - 1)),
        "newest dropped"
    );
    assert!(!tiles.cache.contains_key(&id(500)), "oldest kept");
    assert_eq!(tiles.multiply.len(), tiles.cache.len());
    assert_eq!(tiles.used.len(), tiles.cache.len());
}

#[test]
fn panning_back_reuses_the_offscreen_texture_without_any_work() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let (first, second) = (id(350), id(351));
    tiles.set_visible(HashSet::from([first]));
    wait(|| tiles.at(first, 255, |_, _| Some(content())).is_some());
    tiles.set_visible(HashSet::from([second]));
    wait(|| tiles.at(second, 255, |_, _| Some(content())).is_some());

    tiles.set_visible(HashSet::from([first]));
    assert!(
        tiles
            .at(first, 255, |_, _| panic!("offscreen texture rebuilt"))
            .is_some()
    );
    assert!(tiles.active.is_empty());
}

#[test]
fn stale_offscreen_textures_are_dropped_not_reused() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let (first, second, third) = (id(360), id(361), id(362));
    tiles.set_visible(HashSet::from([first]));
    wait(|| tiles.at(first, 255, |_, _| Some(content())).is_some());
    tiles.set_visible(HashSet::from([second]));
    wait(|| tiles.at(second, 255, |_, _| Some(content())).is_some());
    assert!(tiles.cache.contains_key(&first));

    // New source data arrives while `first` is offscreen: its texture is now out of date.
    tiles.refresh_content();
    tiles.set_visible(HashSet::from([third]));
    assert!(!tiles.cache.contains_key(&first));
    assert!(!tiles.dirty.contains(&first));
}

#[test]
fn clearing_visible_tiles_clears_retained() {
    let ctx = Context::default();
    let mut tiles = OpacityTiles::new(ctx, 9);
    let tile_z10 = id(101);
    tiles.set_visible(HashSet::from([tile_z10]));
    wait(|| tiles.at(tile_z10, 255, |_, _| Some(content())).is_some());

    // Switch zoom.
    let tile_z11 = TileId {
        x: 202,
        y: 88,
        zoom: 11,
    };
    tiles.set_visible(HashSet::from([tile_z11]));
    assert_eq!(tiles.previous_zoom(), Some(10));

    // Clear visible tiles (e.g. layer turned off).
    tiles.set_visible(HashSet::new());
    assert_eq!(tiles.previous_zoom(), None);
    assert!(tiles.get_tile(&tile_z10).is_none());
}

#[test]
fn returning_to_a_recent_view_reuses_sampled_content() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let first = id(150);
    let second = id(151);
    tiles.set_visible(HashSet::from([first]));
    wait(|| tiles.at(first, 255, |_, _| Some(content())).is_some());
    tiles.set_visible(HashSet::from([second]));
    wait(|| tiles.at(second, 255, |_, _| Some(content())).is_some());
    // An opacity change while away drops the painted textures but keeps sampled content.
    tiles.invalidate_paint();
    tiles.set_visible(HashSet::from([first]));
    let sampled = Arc::new(AtomicUsize::new(0));
    wait(|| {
        let sampled = sampled.clone();
        tiles
            .at(first, 128, move |_, _| {
                sampled.fetch_add(1, Ordering::Relaxed);
                Some(content())
            })
            .is_some()
    });
    assert_eq!(
        sampled.load(Ordering::Relaxed),
        0,
        "pan back resampled terrain"
    );
    assert_eq!(tiles.multiply[&first].1[3], 128);
    assert!(tiles.content_bytes <= CONTENT_BYTES);
}

#[test]
fn revisiting_after_source_invalidation_rebuilds_recent_content() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let first = id(160);
    tiles.set_visible(HashSet::from([first]));
    wait(|| tiles.at(first, 255, |_, _| Some(content())).is_some());
    tiles.set_visible(HashSet::from([id(161)]));
    tiles.invalidate_content();
    tiles.set_visible(HashSet::from([first]));
    let sampled = Arc::new(AtomicUsize::new(0));
    wait(|| {
        let sampled = sampled.clone();
        tiles
            .at(first, 255, move |_, _| {
                sampled.fetch_add(1, Ordering::Relaxed);
                Some(ColorImage::filled([256, 256], Color32::RED))
            })
            .is_some()
    });
    assert_eq!(sampled.load(Ordering::Relaxed), 1);
    assert_eq!(&tiles.multiply[&first].1[..4], &[255, 0, 0, 255]);
}

#[test]
fn source_refresh_coalesces_arrivals_and_replaces_stale_jobs_once() {
    let mut tiles = OpacityTiles::with_worker_count(Context::default(), 9, 1);
    let tile = id(162);
    let offscreen = id(163);
    tiles.set_visible(HashSet::from([offscreen]));
    wait(|| tiles.at(offscreen, 255, |_, _| Some(content())).is_some());
    tiles.set_visible(HashSet::from([tile]));
    wait(|| tiles.at(tile, 255, |_, _| Some(content())).is_some());
    let old = tiles.multiply[&tile].1.clone();

    tiles.refresh_content();
    assert!(!tiles.has_content(&offscreen));
    let (started, token) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    assert!(
        tiles
            .at(tile, 255, move |cancel, _| {
                started.send(cancel).unwrap();
                resume.recv_timeout(Duration::from_secs(10)).unwrap();
                Some(content())
            })
            .is_some()
    );
    let cancel = token.recv_timeout(Duration::from_secs(10)).unwrap();
    for _ in 0..50 {
        tiles.refresh_content();
        assert!(tiles.get_tile(&tile).is_some());
        assert!(Arc::ptr_eq(&old, &tiles.multiply[&tile].1));
    }
    release.send(()).unwrap();
    assert_eq!(cancel.load(Ordering::Relaxed), 0);
    wait(|| {
        tiles.set_visible(HashSet::from([tile]));
        tiles.poll();
        tiles.active.is_empty()
    });
    assert!(
        !tiles.has_content(&tile),
        "old job must not supply reusable content"
    );
    assert!(
        tiles.dirty.contains(&tile),
        "newer arrivals still need a refresh"
    );

    let builds = Arc::new(AtomicUsize::new(0));
    wait(|| {
        tiles.set_visible(HashSet::from([tile]));
        let builds = builds.clone();
        assert!(
            tiles
                .at(tile, 255, move |_, _| {
                    builds.fetch_add(1, Ordering::Relaxed);
                    Some(ColorImage::filled([256, 256], Color32::RED))
                })
                .is_some()
        );
        tiles.multiply[&tile].1[..4] == [255, 0, 0, 255]
    });
    for _ in 0..10 {
        tiles.set_visible(HashSet::from([tile]));
        assert!(
            tiles
                .at(tile, 255, |_, _| panic!("idle view resampled"))
                .is_some()
        );
    }
    assert_eq!(builds.load(Ordering::Relaxed), 1);
    assert!(tiles.content_bytes <= CONTENT_BYTES);
}

#[test]
fn source_refresh_survives_zoom_away_and_back_before_replacement_is_ready() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let first = id(164);
    let zoomed = TileId {
        x: first.x * 2,
        y: first.y * 2,
        zoom: first.zoom + 1,
    };
    tiles.set_visible(HashSet::from([first]));
    wait(|| tiles.at(first, 255, |_, _| Some(content())).is_some());
    tiles.refresh_content();
    tiles.set_visible(HashSet::from([zoomed]));
    assert!(
        tiles.get_tile(&first).is_some(),
        "keep the previous zoom fallback"
    );
    tiles.set_visible(HashSet::from([first]));
    assert!(
        tiles
            .at(first, 255, |_, _| Some(ColorImage::filled(
                [256, 256],
                Color32::RED
            )))
            .is_some()
    );
    assert!(
        tiles.active.contains_key(&first),
        "returning to stale fallback must schedule fresh content"
    );
    wait(|| {
        tiles.set_visible(HashSet::from([first]));
        tiles.poll();
        tiles.multiply[&first].1[..4] == [255, 0, 0, 255]
    });
}

#[test]
fn recent_views_stay_bounded_and_keep_visible_content_before_offscreen_content() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    for x in 180..250 {
        tiles.set_visible(HashSet::from([id(180), id(x)]));
        tiles.queue_test_image(id(x), content());
        tiles.poll();
        assert!(tiles.content_bytes <= CONTENT_BYTES);
    }
    assert!(
        tiles.has_content(&id(180)),
        "visible content evicted before offscreen content"
    );
    assert!(
        !tiles.has_content(&id(181)),
        "oldest offscreen content was not evicted"
    );
    tiles.set_visible(HashSet::new());
    assert_eq!(tiles.content_bytes, 0);
}

#[test]
fn render_budget_allows_parallel_jobs_and_bounds_unacknowledged_replies() {
    let mut tiles = OpacityTiles::with_worker_count(Context::default(), 9, 4);
    let completed = Arc::new(AtomicUsize::new(0));
    let observed = completed.clone();
    tiles.wake = Arc::new(move || {
        observed.fetch_add(1, Ordering::Relaxed);
    });
    tiles.set_visible((170..176).map(id).collect());
    let (started, starts) = mpsc::channel();
    let mut releases = Vec::new();
    for x in 170..174 {
        let started = started.clone();
        let (release, released) = mpsc::channel();
        releases.push(release);
        tiles.at(id(x), 255, move |_, _| {
            started.send(()).unwrap();
            released.recv_timeout(Duration::from_secs(10)).unwrap();
            Some(content())
        });
    }
    for _ in 0..4 {
        starts.recv_timeout(Duration::from_secs(10)).unwrap();
    }
    assert!(
        tiles
            .at(id(174), 255, |_, _| panic!("exceeded render budget"))
            .is_none()
    );
    // Hold uploads at their frame limit, so completions still occupy admission slots.
    tiles.uploads = UPLOADS_PER_FRAME;
    for release in releases {
        release.send(()).unwrap();
    }
    wait(|| completed.load(Ordering::Relaxed) == 4);
    assert!(
        tiles
            .at(id(175), 255, |_, _| panic!(
                "completed jobs exceeded budget"
            ))
            .is_none()
    );
    assert_eq!(tiles.active.len(), 4);
}

#[test]
fn completed_tiles_upload_in_bounded_four_tile_batches() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let ids: HashSet<_> = (260..265).map(id).collect();
    tiles.set_visible(ids.clone());
    for x in 260..265 {
        tiles.queue_test_image(id(x), content());
    }
    tiles.poll();
    assert_eq!(tiles.cache.len(), 4);
    tiles.poll();
    assert_eq!(tiles.cache.len(), 4, "upload budget reset inside a frame");
    tiles.set_visible(ids);
    tiles.poll();
    assert_eq!(tiles.cache.len(), 5);
}

#[test]
fn rapid_multi_step_zoom_retains_full_coverage_fallback() {
    let mut tiles = OpacityTiles::new(Context::default(), 9);
    let tile_z10 = id(101);
    tiles.set_visible(HashSet::from([tile_z10]));
    wait(|| tiles.at(tile_z10, 255, |_, _| Some(content())).is_some());

    let z11_a = TileId {
        x: 202,
        y: 88,
        zoom: 11,
    };
    let z11_b = TileId {
        x: 203,
        y: 88,
        zoom: 11,
    };
    tiles.set_visible(HashSet::from([z11_a, z11_b]));
    assert_eq!(tiles.previous_zoom(), Some(10));
    // Only one of the two intermediate z11 tiles finishes before zooming again.
    wait(|| tiles.at(z11_a, 255, |_, _| Some(content())).is_some());

    let z12_a = TileId {
        x: 404,
        y: 176,
        zoom: 12,
    };
    let z12_b = TileId {
        x: 406,
        y: 176,
        zoom: 12,
    };
    tiles.set_visible(HashSet::from([z12_a, z12_b]));
    assert_eq!(tiles.previous_zoom(), Some(10));
    assert!(tiles.get_tile(&tile_z10).is_some());
}
