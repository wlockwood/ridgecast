use super::test_utils::{EMPTY_WATER, rectangle_water, test_runtime, test_service};
use std::io::{Read, Write};

#[derive(Default)]
struct ProxyState {
    requests: Vec<String>,
    active: usize,
    maximum_active: usize,
    released: bool,
}

// HTTPS clients send CONNECT to this local HTTP fixture. It deliberately
// rejects the tunnel, so production provider validation remains unchanged.
struct RejectingProxy {
    address: std::net::SocketAddr,
    state: Arc<(Mutex<ProxyState>, Condvar)>,
    stopped: Arc<AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RejectingProxy {
    fn new(released: bool) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let state = Arc::new((
            Mutex::new(ProxyState {
                released,
                ..ProxyState::default()
            }),
            Condvar::new(),
        ));
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_state = state.clone();
        let worker_stopped = stopped.clone();
        let thread = std::thread::spawn(move || {
            let mut requests = Vec::new();
            while !worker_stopped.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let state = worker_state.clone();
                        requests.push(std::thread::spawn(move || {
                            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                            let mut bytes = [0u8; 4096];
                            let mut length = 0;
                            while !bytes[..length].windows(4).any(|end| end == b"\r\n\r\n") {
                                let count = stream.read(&mut bytes[length..]).unwrap();
                                assert!(count > 0, "truncated proxy CONNECT request");
                                length += count;
                                assert!(length < bytes.len(), "proxy CONNECT headers exceed fixture limit");
                            }
                            let request = String::from_utf8_lossy(&bytes[..length])
                                .lines().next().unwrap().to_owned();
                            let (lock, changed) = &*state;
                            let mut gate = lock.lock().unwrap();
                            gate.requests.push(request);
                            gate.active += 1;
                            gate.maximum_active = gate.maximum_active.max(gate.active);
                            changed.notify_all();
                            while !gate.released {
                                gate = changed.wait(gate).unwrap();
                            }
                            stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                            gate.active -= 1;
                            changed.notify_all();
                        }));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(error) => panic!("proxy fixture accept failed: {error}"),
                }
            }
            for request in requests {
                request.join().unwrap();
            }
        });
        Self {
            address,
            state,
            stopped,
            thread: Some(thread),
        }
    }

    fn client(&self) -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .proxy(reqwest::Proxy::https(format!("http://{}", self.address)).unwrap())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    fn wait_for_requests(&self, count: usize) {
        let (lock, changed) = &*self.state;
        let state = lock.lock().unwrap();
        let (state, _) = changed
            .wait_timeout_while(state, Duration::from_secs(3), |state| {
                state.requests.len() < count
            })
            .unwrap();
        assert!(
            state.requests.len() >= count,
            "timed out awaiting proxy requests: {:?}",
            state.requests
        );
    }

    fn release(&self) {
        self.state.0.lock().unwrap().released = true;
        self.state.1.notify_all();
    }
}

impl Drop for RejectingProxy {
    fn drop(&mut self) {
        self.release();
        self.stopped.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            thread.join().unwrap();
        }
    }
}
use super::*;

fn tile(x: u32, y: u32, zoom: u8) -> TileId {
    TileId { x, y, zoom }
}

#[test]
fn source_queue_is_bounded_deduplicated_and_reprioritizes_the_viewport() {
    let service = test_service(14, &[]);
    let visible_children: HashSet<_> = (0..4)
        .flat_map(|x| (0..4).map(move |y| tile(100 * 4 + x, 400 * 4 + y, 16)))
        .collect();
    let first = tile_bounds(tile(0, 400, 14));
    let last = tile_bounds(tile(129, 400, 14));
    service.request_bounds(RasterBounds {
        west: first.west,
        east: last.east,
        north: first.north,
        south: first.south,
    });
    service.set_visible_tiles(&visible_children);
    let mut state = service.owner.0.state.lock().unwrap();
    state.fill_queue();
    assert_eq!(state.queue.len(), 64);
    assert_eq!(state.queue.front(), Some(&tile(100, 400, 14)));
    assert_eq!(
        state.queue.iter().copied().collect::<HashSet<_>>().len(),
        64
    );
    let active = state.queue.pop_front().unwrap();
    state.active.insert(active);
    state.fill_queue();
    assert!(!state.queue.contains(&active));
    assert_eq!(state.queue.len(), 64);
    drop(state);

    service.set_visible_tiles(&HashSet::from([tile(125, 400, 14)]));
    let mut state = service.owner.0.state.lock().unwrap();
    state.fill_queue();
    assert_eq!(state.queue.front(), Some(&tile(125, 400, 14)));
}

#[test]
fn moving_the_viewport_drops_obsolete_queued_work() {
    let service = test_service(14, &[]);
    service.set_visible_tiles(&HashSet::from([tile(2, 3, 14), tile(4, 5, 14)]));
    service.owner.0.state.lock().unwrap().fill_queue();
    service.set_visible_tiles(&HashSet::from([tile(7, 8, 14)]));
    let mut state = service.owner.0.state.lock().unwrap();
    state.fill_queue();
    assert_eq!(
        state.queue.iter().copied().collect::<Vec<_>>(),
        [tile(7, 8, 14)]
    );
}

#[test]
fn cancel_all_stops_rescheduling_until_the_viewport_changes() {
    let _scope = download_tracker::TestOfflineScope::new();
    let service = test_service(14, &[]);
    let visible = HashSet::from([tile(2, 3, 14)]);
    service.set_visible_tiles(&visible);
    service.owner.0.state.lock().unwrap().fill_queue();
    download_tracker::cancel_all();
    service.set_visible_tiles(&visible);
    let mut state = service.owner.0.state.lock().unwrap();
    state.fill_queue();
    assert!(state.queue.is_empty());
    assert!(state.blocked);
    drop(state);

    service.set_visible_tiles(&HashSet::from([tile(4, 5, 14)]));
    let mut state = service.owner.0.state.lock().unwrap();
    state.fill_queue();
    assert_eq!(state.queue.front(), Some(&tile(4, 5, 14)));
}

#[test]
fn tile_failures_back_off_and_are_not_requeued_before_the_deadline() {
    let _scope = download_tracker::TestOfflineScope::new();
    let service = test_service(14, &[]);
    let runtime = &service.owner.0;
    let requested = tile(2, 3, 14);
    service.set_visible_tiles(&HashSet::from([requested]));
    let source = runtime.state.lock().unwrap().source.clone().unwrap();
    let key = Key {
        namespace: source.namespace.clone(),
        tile: requested,
    };
    let client = source::client().unwrap();
    for (index, seconds) in [30, 60, 120, 240, 300, 300].into_iter().enumerate() {
        let generation = runtime.state.lock().unwrap().generation;
        acquire_tile(
            runtime,
            &client,
            source.clone(),
            None,
            requested,
            generation,
            runtime.cache_generation.load(Ordering::Acquire),
        );
        let mut state = runtime.state.lock().unwrap();
        let failure = state.failures.get(&key).unwrap();
        assert_eq!(failure.attempts, index as u32 + 1);
        let remaining = failure.retry.saturating_duration_since(Instant::now());
        assert!(remaining <= Duration::from_secs(seconds));
        assert!(remaining > Duration::from_secs(seconds - 2));
        state.fill_queue();
        assert!(state.queue.is_empty());
    }
    let mut state = runtime.state.lock().unwrap();
    state.failures.get_mut(&key).unwrap().retry = Instant::now() - Duration::from_secs(1);
    state.fill_queue();
    assert_eq!(state.queue.front(), Some(&requested));
    assert_eq!(
        service.revision(),
        0,
        "failures must not publish repaint revisions"
    );
}

#[test]
fn empty_tiles_are_authoritative_and_high_zoom_children_crop_the_parent() {
    let source = tile(2, 3, 6);
    let empty = test_service(6, &[(source, EMPTY_WATER.to_vec())]);
    let cancel = AtomicUsize::new(0);
    assert_eq!(
        empty.rasterize(source, 2, 2, &cancel, 0),
        Some(vec![0.0; 4])
    );
    assert!(empty.render_identity(source).unwrap().is_some());
    assert_eq!(empty.rasterize(tile(3, 3, 6), 2, 2, &cancel, 0), None);
    assert_eq!(empty.rasterize(tile(1, 1, 5), 2, 2, &cancel, 0), None);

    // Left half of the parent is water. Each z7 child must rasterize its
    // quarter directly, rather than magnify a pre-rendered parent mask.
    let service = test_service(6, &[(source, rectangle_water(0, 0, 2048, 4096))]);
    assert_eq!(
        service.rasterize(tile(4, 6, 7), 3, 2, &cancel, 0),
        Some(vec![1.0; 6])
    );
    assert_eq!(
        service.rasterize(tile(5, 6, 7), 3, 2, &cancel, 0),
        Some(vec![0.0; 6])
    );
    let snapshot = service.snapshot();
    assert_eq!(
        snapshot.rasterize(tile(4, 7, 7), 3, 2, &cancel, 0),
        Some(vec![1.0; 6])
    );
    assert_eq!(
        snapshot.rasterize(tile(5, 7, 7), 3, 2, &cancel, 0),
        Some(vec![0.0; 6])
    );
    assert_eq!(snapshot.rasterize(tile(128, 0, 7), 3, 2, &cancel, 0), None);
}

#[test]
fn dateline_bounds_require_both_detail_tiles_and_snapshots_remain_frozen() {
    let east = tile(63, 31, 6);
    let west = tile(0, 31, 6);
    let full = rectangle_water(-128, -128, 4224, 4224);
    let service = test_service(6, &[(east, full.clone())]);
    let bounds = RasterBounds {
        west: 179.0,
        east: -179.0,
        north: 2.0,
        south: 1.0,
    };
    let snapshot = service.snapshot();
    let identity = snapshot.identity();
    assert_eq!(
        snapshot.classify_bounds_with_cancel(bounds, &|| false),
        None
    );
    test_utils::test_set_tile(&service, west, &full);
    assert_eq!(
        service
            .snapshot()
            .classify_bounds_with_cancel(bounds, &|| false),
        Some(true)
    );
    assert_eq!(
        snapshot.classify_bounds_with_cancel(bounds, &|| false),
        None
    );
    assert_eq!(snapshot.identity(), identity);
    assert_ne!(service.snapshot().identity(), identity);
    test_utils::test_set_tile(&service, west, EMPTY_WATER);
    assert_eq!(
        service
            .snapshot()
            .classify_bounds_with_cancel(bounds, &|| false),
        Some(false)
    );
    assert_eq!(
        service
            .snapshot()
            .classify_bounds_with_cancel(bounds, &|| true),
        None
    );
}

#[test]
fn restart_materializes_integrity_checked_cached_tiles_while_offline() {
    let _scope = download_tracker::TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let requested = tile(2, 3, 6);
    let source = runtime.state.lock().unwrap().source.clone().unwrap();
    source::write_tile(
        &tile_path(&runtime, &source, requested),
        EMPTY_WATER,
        &|| false,
    )
    .unwrap();
    drop(runtime);
    let service =
        WaterVectorService::new(directory.path().to_path_buf(), crate::jobs::Wake::default());
    let snapshot = service.snapshot_for_bounds_cancellable(tile_bounds(requested), || false);
    assert!(snapshot.has_data());
    assert_eq!(
        snapshot.rasterize(requested, 2, 2, &AtomicUsize::new(0), 0),
        Some(vec![0.0; 4])
    );
    assert_eq!(
        snapshot.classify_bounds_with_cancel(tile_bounds(requested), &|| false),
        Some(false)
    );
    assert!(!snapshot.identity().contains("unknown"));
}

#[test]
fn decoded_memory_budget_evicts_prefetch_before_visible_geometry() {
    let service = test_service(14, &[]);
    let visible = tile(2, 3, 14);
    service.set_visible_tiles(&HashSet::from([visible]));
    let mut state = service.owner.0.state.lock().unwrap();
    let namespace = state.source.as_ref().unwrap().namespace.clone();
    let key = |tile| Key {
        namespace: namespace.clone(),
        tile,
    };
    let geometry = || {
        Arc::new(VectorTile {
            bytes: 40 * 1024 * 1024,
            ..VectorTile::default()
        })
    };
    state.insert(key(visible), geometry());
    state.insert(key(tile(4, 5, 14)), geometry());
    assert_eq!(state.bytes, 40 * 1024 * 1024);
    assert!(state.memory.contains_key(&key(visible)));
    assert!(!state.memory.contains_key(&key(tile(4, 5, 14))));
    state.insert(
        key(visible),
        Arc::new(VectorTile {
            bytes: 16,
            ..VectorTile::default()
        }),
    );
    assert_eq!(
        state.bytes, 16,
        "replacement must release the previous geometry's bytes"
    );
}

#[test]
fn acquisition_uses_two_workers_with_a_bounded_pending_queue() {
    let _scope = download_tracker::TestOfflineScope::new();
    download_tracker::set_offline(false);
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 14);
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime.clone())),
    };
    service.set_visible_tiles(&(0..100).map(|x| tile(x, 400, 14)).collect());
    let proxy = RejectingProxy::new(false);
    let client = proxy.client();
    let workers = spawn_workers(&runtime, move |runtime, index| {
        worker_with_client(runtime, index, client.clone());
    });
    proxy.wait_for_requests(2);
    {
        let state = runtime.state.lock().unwrap();
        assert_eq!(
            state.active.len(),
            2,
            "only two distinct tile acquisitions may be active"
        );
        assert!((1..=64).contains(&state.queue.len()));
        assert!(state.active.iter().all(|tile| !state.queue.contains(tile)));
    }
    {
        let state = proxy.state.0.lock().unwrap();
        assert_eq!(state.maximum_active, 2);
        assert_eq!(
            state.requests,
            [
                "CONNECT tiles.openfreemap.org:443 HTTP/1.1",
                "CONNECT tiles.openfreemap.org:443 HTTP/1.1",
            ]
        );
    }
    runtime.stopped.store(true, Ordering::Release);
    runtime.changed.notify_all();
    proxy.release();
    for worker in workers {
        worker.join().unwrap();
    }
    assert_eq!(proxy.state.0.lock().unwrap().requests.len(), 2);
    assert_eq!(runtime.state.lock().unwrap().memory.len(), 0);
}

#[test]
fn workers_attribute_shared_tiles_to_the_map_and_scan_only_tiles_to_site_finder() {
    let _scope = download_tracker::TestOfflineScope::new();
    download_tracker::set_offline(false);
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 14);
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime.clone())),
    };
    let shared = tile_bounds(tile(40, 400, 14));
    let scan_only = tile_bounds(tile(41, 400, 14));
    service.request_bounds(RasterBounds {
        west: (shared.west + shared.east) * 0.5,
        east: (scan_only.west + scan_only.east) * 0.5,
        south: shared.south + (shared.north - shared.south) * 0.25,
        north: shared.north - (shared.north - shared.south) * 0.25,
    });
    // The viewport uses a zoomed-in child of the shared source tile.
    service.set_visible_tiles(&HashSet::from([tile(80, 800, 15)]));
    let proxy = RejectingProxy::new(false);
    let client = proxy.client();
    let workers = spawn_workers(&runtime, move |runtime, index| {
        worker_with_client(runtime, index, client.clone());
    });
    proxy.wait_for_requests(2);
    let rows = download_tracker::get_active_downloads();
    runtime.stopped.store(true, Ordering::Release);
    runtime.changed.notify_all();
    proxy.release();
    for worker in workers {
        worker.join().unwrap();
    }

    for (bounds, expected) in [
        (shared, DownloadTrigger::MapWater),
        (scan_only, DownloadTrigger::SiteFinderWater),
    ] {
        let row = rows
            .iter()
            .find(|row| row.download_type == "Regional vector water" && row.bounds == bounds)
            .expect("the worker registered a water transfer");
        assert_eq!(row.trigger, expected);
    }
}

#[test]
fn failed_metadata_refresh_preserves_usable_geometry_and_persistent_metadata() {
    let _scope = download_tracker::TestOfflineScope::new();
    download_tracker::set_offline(false);
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime.clone())),
    };
    let requested = tile(2, 3, 6);
    test_utils::test_set_tile(&service, requested, &rectangle_water(0, 0, 4096, 4096));
    let old_source = runtime.state.lock().unwrap().source.clone().unwrap();
    let metadata_before = std::fs::read(runtime.root.join("metadata.json")).unwrap();
    let revision = service.revision();
    let identity = service.render_identity(requested).unwrap();
    runtime.state.lock().unwrap().metadata_active = true;
    let proxy = RejectingProxy::new(true);
    refresh_metadata(
        &runtime,
        &proxy.client(),
        download_tracker::cancel_all_generation(),
        runtime.cache_generation.load(Ordering::Acquire),
    );
    download_tracker::unregister_download("water-vector-metadata");
    proxy.wait_for_requests(1);
    assert_eq!(proxy.state.0.lock().unwrap().requests.len(), 1);
    assert_eq!(
        std::fs::read(runtime.root.join("metadata.json")).unwrap(),
        metadata_before
    );
    assert_eq!(service.render_identity(requested).unwrap(), identity);
    assert_eq!(
        service.revision(),
        revision,
        "failed refresh must not invalidate usable content"
    );
    assert_eq!(
        service.rasterize(requested, 2, 2, &AtomicUsize::new(0), 0),
        Some(vec![1.0; 4])
    );
    let state = runtime.state.lock().unwrap();
    assert_eq!(
        state.source.as_ref().unwrap().namespace,
        old_source.namespace
    );
    assert_eq!(state.metadata_attempts, 1);
    assert!(!state.metadata_active);
    assert!(state.metadata_retry > Instant::now() + Duration::from_secs(28));
}

#[test]
fn obsolete_acquisition_does_not_publish_geometry_or_contact_the_provider() {
    let _scope = download_tracker::TestOfflineScope::new();
    download_tracker::set_offline(false);
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let requested = tile(2, 3, 6);
    let source = runtime.state.lock().unwrap().source.clone().unwrap();
    source::write_tile(
        &tile_path(&runtime, &source, requested),
        EMPTY_WATER,
        &|| false,
    )
    .unwrap();
    runtime.state.lock().unwrap().active.insert(requested);
    // The tile no longer belongs to desired: cancellation must apply to
    // disk admission as well as a follow-on network attempt.
    let proxy = RejectingProxy::new(true);
    acquire_tile(
        &runtime,
        &proxy.client(),
        source,
        None,
        requested,
        download_tracker::cancel_all_generation(),
        runtime.cache_generation.load(Ordering::Acquire),
    );
    assert!(proxy.state.0.lock().unwrap().requests.is_empty());
    let state = runtime.state.lock().unwrap();
    assert!(state.memory.is_empty());
    assert!(state.active.is_empty());
    assert!(
        state.failures.is_empty(),
        "obsolete work must not delay a later viewport request"
    );
    assert_eq!(runtime.revision.load(Ordering::Acquire), 0);
}

#[test]
fn offline_workers_reuse_stale_metadata_and_cached_tiles_without_any_request() {
    let _scope = download_tracker::TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let source = runtime.state.lock().unwrap().source.clone().unwrap();
    let mut stale = (*source).clone();
    stale.fetched = 1;
    source::save_metadata(&runtime.root.join("metadata.json"), &stale).unwrap();
    let requested = tile(2, 3, 6);
    source::write_tile(
        &tile_path(&runtime, &source, requested),
        EMPTY_WATER,
        &|| false,
    )
    .unwrap();
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime.clone())),
    };
    service.set_visible_tiles(&HashSet::from([requested]));
    let proxy = RejectingProxy::new(true);
    let client = proxy.client();
    let workers = spawn_workers(&runtime, move |runtime, index| {
        worker_with_client(runtime, index, client.clone());
    });
    let state = runtime.state.lock().unwrap();
    let (state, _) = runtime
        .changed
        .wait_timeout_while(state, Duration::from_secs(3), |state| {
            state.memory.is_empty()
                || state
                    .source
                    .as_ref()
                    .is_none_or(|source| source.fetched != 1)
        })
        .unwrap();
    assert_eq!(state.memory.len(), 1);
    assert_eq!(state.source.as_ref().unwrap().fetched, 1);
    drop(state);
    assert_eq!(
        service.rasterize(requested, 2, 2, &AtomicUsize::new(0), 0),
        Some(vec![0.0; 4])
    );
    assert!(proxy.state.0.lock().unwrap().requests.is_empty());
    runtime.stopped.store(true, Ordering::Release);
    runtime.changed.notify_all();
    for worker in workers {
        worker.join().unwrap();
    }
    assert!(proxy.state.0.lock().unwrap().requests.is_empty());
}

#[test]
fn old_namespace_is_a_display_fallback_while_new_detail_is_missing_offline() {
    let _scope = download_tracker::TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let current = runtime.state.lock().unwrap().source.clone().unwrap();
    let mut raw = current.raw.clone();
    raw["tiles"][0] = "https://tiles.openfreemap.org/planet/previous/{z}/{x}/{y}.pbf".into();
    let stored = serde_json::json!({ "format": source::FORMAT, "fetched": 1, "tilejson": raw });
    std::fs::write(
        runtime.root.join("previous.json"),
        serde_json::to_vec(&stored).unwrap(),
    )
    .unwrap();
    let previous = Arc::new(source::load_metadata(&runtime.root.join("previous.json")).unwrap());
    let requested = tile(2, 3, 6);
    source::write_tile(
        &tile_path(&runtime, &previous, requested),
        &rectangle_water(0, 0, 4096, 4096),
        &|| false,
    )
    .unwrap();
    runtime.state.lock().unwrap().previous = Some(previous.clone());
    let service = WaterVectorService {
        owner: Arc::new(Owner(runtime.clone())),
    };
    service.set_visible_tiles(&HashSet::from([requested]));
    acquire_tile(
        &runtime,
        &source::client().unwrap(),
        current,
        Some(previous.clone()),
        requested,
        download_tracker::cancel_all_generation(),
        runtime.cache_generation.load(Ordering::Acquire),
    );
    assert_eq!(
        service.render_identity(requested).unwrap().unwrap().0,
        previous.namespace
    );
    assert_eq!(
        service.rasterize(requested, 2, 2, &AtomicUsize::new(0), 0),
        Some(vec![1.0; 4])
    );
    // Prior source geometry cannot certify a current-source placement.
    assert_eq!(
        service
            .snapshot()
            .classify_bounds_with_cancel(tile_bounds(requested), &|| false),
        None
    );
}

#[test]
fn canceled_metadata_refresh_does_not_create_a_retry_penalty() {
    let _scope = download_tracker::TestOfflineScope::new();
    let service = test_service(6, &[]);
    let runtime = &service.owner.0;
    let generation = download_tracker::cancel_all_generation();
    let deadline = runtime.state.lock().unwrap().metadata_retry;
    runtime.state.lock().unwrap().metadata_active = true;
    download_tracker::cancel_all();
    let proxy = RejectingProxy::new(true);
    refresh_metadata(
        runtime,
        &proxy.client(),
        generation,
        runtime.cache_generation.load(Ordering::Acquire),
    );
    let state = runtime.state.lock().unwrap();
    assert_eq!(
        state.metadata_attempts, 0,
        "Cancel All is not a source failure"
    );
    assert_eq!(state.metadata_retry, deadline);
    assert!(!state.metadata_active);
    assert!(proxy.state.0.lock().unwrap().requests.is_empty());
}

#[test]
fn validated_tiles_remain_cached_under_the_original_source_after_display_cancellation() {
    let _scope = download_tracker::TestOfflineScope::new();
    for replace_source in [false, true] {
        let directory = tempfile::tempdir().unwrap();
        let runtime = test_runtime(directory.path().join("water_vector"), 6);
        let source = runtime.state.lock().unwrap().source.clone().unwrap();
        let requested = tile(2, 3, 6);
        let mut replacement = (*source).clone();
        replacement.namespace = "replacement-source".into();
        if replace_source {
            runtime.state.lock().unwrap().source = Some(Arc::new(replacement.clone()));
        }
        let generation = download_tracker::cancel_all_generation();
        let cache_generation = runtime.cache_generation.load(Ordering::Acquire);
        assert!(
            tile_cancellation_reason(&runtime, &source, requested, generation, cache_generation)
                .is_some()
        );
        // This is the writer used immediately after a successful MVT decode.
        decode::decode(EMPTY_WATER, &|| false).unwrap();
        cache_validated_tile(
            &runtime,
            &source,
            requested,
            generation,
            cache_generation,
            EMPTY_WATER,
        )
        .unwrap();
        assert_eq!(
            source::read_tile(&tile_path(&runtime, &source, requested), &|| false).unwrap(),
            EMPTY_WATER
        );
        assert!(!tile_path(&runtime, &replacement, requested).exists());
        assert!(runtime.state.lock().unwrap().memory.is_empty());
    }
}

#[test]
fn validated_tile_caching_still_honors_stop_cancel_all_and_cache_clear() {
    let _scope = download_tracker::TestOfflineScope::new();
    let directory = tempfile::tempdir().unwrap();
    let runtime = test_runtime(directory.path().join("water_vector"), 6);
    let source = runtime.state.lock().unwrap().source.clone().unwrap();
    let requested = tile(2, 3, 6);
    let generation = download_tracker::cancel_all_generation();
    let cache_generation = runtime.cache_generation.load(Ordering::Acquire);
    let write = |generation, cache_generation| {
        cache_validated_tile(
            &runtime,
            &source,
            requested,
            generation,
            cache_generation,
            EMPTY_WATER,
        )
    };
    runtime.stopped.store(true, Ordering::Relaxed);
    assert!(matches!(
        write(generation, cache_generation),
        Err(source::CacheWriteError::Canceled)
    ));
    runtime.stopped.store(false, Ordering::Relaxed);
    assert!(matches!(
        write(generation.wrapping_sub(1), cache_generation),
        Err(source::CacheWriteError::Canceled)
    ));
    assert!(matches!(
        write(generation, cache_generation.wrapping_sub(1)),
        Err(source::CacheWriteError::Canceled)
    ));
    assert!(!tile_path(&runtime, &source, requested).exists());
}

#[test]
fn viewport_cancellations_are_silent_and_other_reasons_are_aggregated() {
    let mut diagnostics = CancellationDiagnostics::default();
    let start = Instant::now();
    assert!(
        diagnostics
            .record(CancellationReason::NoLongerDesired, start)
            .is_none()
    );
    for _ in 0..100 {
        assert!(
            diagnostics
                .record(
                    CancellationReason::NoLongerDesired,
                    start + Duration::from_secs(1)
                )
                .is_none()
        );
    }
    let report = diagnostics
        .record(
            CancellationReason::SourceChanged,
            start + Duration::from_secs(2),
        )
        .unwrap();
    assert!(report.contains("no_longer_desired=101"), "{report}");
    assert!(report.contains("source_changed=1"), "{report}");
    assert!(
        diagnostics
            .record(
                CancellationReason::CancelAll,
                start + Duration::from_secs(3)
            )
            .is_none()
    );
    let report = diagnostics
        .record(
            CancellationReason::CancelAll,
            start + Duration::from_secs(32),
        )
        .unwrap();
    assert!(report.contains("no_longer_desired=0"), "{report}");
    assert!(report.contains("source_changed=0"), "{report}");
    assert!(report.contains("cancel_all=2"), "{report}");
    assert_eq!(diagnostics.counts, [0; 6]);
}
