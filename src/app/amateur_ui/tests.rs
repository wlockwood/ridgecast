use super::candidate_links::{
    group_hams_by_location, ham_link_requires_free_space, land_cover_analysis_key,
};
use super::catalog::{geo_point_in_polygon, lasso_bounds};
use super::site_scores::next_site_score_batch;
use super::viewport::ham_viewport_query_supported;
use super::{AmateurUiState, HamColorMode, HamEvent, HamLicense};
use crate::app::test_frame::RunTestFrame;
use eframe::egui;
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

#[test]
fn find_point_stays_on_hover_and_clears_on_click() {
    let root = tempfile::tempdir().unwrap();
    let ctx = egui::Context::default();
    let mut state = AmateurUiState::new(Some(root.path()));
    state.deferred_event = Some(state.event_rx.recv_timeout(Duration::from_secs(5)).unwrap());
    state.highlight_find_point(47.0, -122.0, "Found point".into(), None);

    let pos = egui::pos2(100.0, 100.0);
    let mut frame = |time, events| {
        ctx.run_test_frame(
            egui::RawInput {
                time: Some(time),
                events,
                ..Default::default()
            },
            |ui| state.poll(ui.ctx()),
        );
        state.highlighted_find_point.is_some()
    };
    assert!(frame(0.0, vec![]));
    assert!(frame(30.0, vec![egui::Event::PointerMoved(pos)]));
    let click = |pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    assert!(frame(31.0, vec![click(true)]));
    assert!(!frame(31.1, vec![click(false)]));
}

#[test]
fn lasso_bounds_read_points_as_lat_lon() {
    // Portland-ish: latitudes near 45, longitudes near -122.
    let bounds = lasso_bounds(&[(45.0, -123.0), (46.0, -122.5), (45.5, -122.0)]);
    assert_eq!(
        (bounds.south, bounds.north, bounds.west, bounds.east),
        (45.0, 46.0, -123.0, -122.0)
    );
}

/// A uniquely named cache root under the system temp directory that deletes
/// itself when the test ends.
///
/// Cleanup runs from `Drop` rather than from the end of the test body so a
/// failing assertion cannot strand the directory, and the removal is
/// asserted rather than ignored — silently swallowing the error is how
/// these fixtures previously accumulated gigabytes of stale catalogs.
struct TempCacheRoot {
    path: std::path::PathBuf,
}

impl TempCacheRoot {
    fn new(label: &str) -> Self {
        let path = std::env::temp_dir().join(format!(
            "ridgecast_{label}_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system time must follow Unix epoch")
                .as_nanos()
        ));
        Self { path }
    }

    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempCacheRoot {
    fn drop(&mut self) {
        // A background thread (database, workers) may still be writing into the
        // directory as the test ends, which makes the first removal fail with
        // "Directory not empty" (or a sharing violation on Windows). Give it time before
        // treating that as an error: a stalled CI runner can hold a handle for seconds.
        let mut result = std::fs::remove_dir_all(&self.path);
        for _ in 0..300 {
            if result.is_ok() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            result = std::fs::remove_dir_all(&self.path);
        }
        match result {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                // Panicking while already unwinding aborts the process and
                // would hide the assertion that actually failed.
                if std::thread::panicking() {
                    eprintln!(
                        "failed to remove test cache root {}: {error}",
                        self.path.display()
                    );
                } else {
                    panic!(
                        "failed to remove test cache root {}: {error}",
                        self.path.display()
                    );
                }
            }
        }
    }
}

fn ham(uls_id: i64, callsign: &str, lat: f64, lon: f64) -> HamLicense {
    HamLicense {
        uls_id,
        callsign: callsign.to_string(),
        status: "A".to_string(),
        operator_class: "G".to_string(),
        grant_date: None,
        first_seen_date: None,
        expired_date: None,
        entity_name: String::new(),
        street: String::new(),
        city: String::new(),
        state: String::new(),
        zip: String::new(),
        lat,
        lon,
        location_quality: "test".to_string(),
    }
}

#[test]
fn co_located_hams_never_enter_itm() {
    assert!(ham_link_requires_free_space(0.0, 900.0));
    assert!(ham_link_requires_free_space(0.5, 900.0));
    assert!(!ham_link_requires_free_space(1_000.0, 900.0));
}

#[test]
fn stopping_candidate_links_rejects_queued_updates_and_allows_new_inputs() {
    let root = TempCacheRoot::new("stop_candidate_links");
    let mut state = AmateurUiState::new(Some(root.path()));
    state.selected.insert(1, ham(1, "A", 47.0, -122.0));
    state.selected.insert(2, ham(2, "B", 48.0, -122.0));
    state.observe_analysis_key("first".into());
    let (_, stopped_revision) = state.begin_analysis();
    let downloads = state.analysis_download_cancel.clone();
    let ctx = egui::Context::default();

    state.stop_candidate_link_analysis();
    assert_ne!(
        state.analysis_generation.load(Ordering::Acquire),
        stopped_revision
    );
    assert_eq!(downloads.load(Ordering::Acquire), 0);
    state.analysis_changed_at -= Duration::from_secs(1);
    assert!(
        !state.analysis_ready(),
        "stopping must suppress automatic retry"
    );

    state.observe_analysis_key("second".into());
    state.analysis_changed_at -= Duration::from_secs(1);
    assert!(state.analysis_ready());
    let (_, current_revision) = state.begin_analysis();
    for event in [
        HamEvent::CandidateLinkProgress {
            revision: current_revision,
            completed: 1,
            total: 4,
        },
        HamEvent::CandidateLinkProgress {
            revision: stopped_revision,
            completed: 3,
            total: 4,
        },
        HamEvent::CandidateLinks {
            revision: stopped_revision,
            links: Arc::default(),
            elapsed_seconds: 1.0,
            pair_count: 4,
        },
    ] {
        state.event_tx.send(event).unwrap();
    }
    state.poll(&ctx);
    assert!(state.is_calculating_candidate_links());
    assert_eq!(state.operation_progress, 0.25);
}

#[test]
fn rebinding_cache_moves_the_database_and_preserves_display_preferences() {
    let first_root = TempCacheRoot::new("ham_cache_first");
    let second_root = TempCacheRoot::new("ham_cache_second");
    let mut state = AmateurUiState::new(Some(first_root.path()));
    state.show_overlay = false;
    state.show_callsigns = true;
    state.color_mode = HamColorMode::LinkCount;
    state.auto_geocode = true;

    state.rebind_cache(second_root.path());

    assert_eq!(
        state.database_path,
        second_root.path().join("amateur").join("amateur.sqlite")
    );
    assert!(!state.show_overlay);
    assert!(state.show_callsigns);
    assert_eq!(state.color_mode, HamColorMode::LinkCount);
    assert!(state.auto_geocode);
}

#[test]
fn ham_lasso_uses_the_drawn_polygon() {
    let polygon = vec![
        (47.0, -123.0),
        (47.0, -122.0),
        (48.0, -122.0),
        (48.0, -123.0),
    ];
    // Inside point
    assert!(geo_point_in_polygon((47.5, -122.5), &polygon));
    // Outside point
    assert!(!geo_point_in_polygon((33.5, -86.8), &polygon));
}

#[test]
fn global_ham_viewports_are_not_queried() {
    assert!(ham_viewport_query_supported(crate::amateur::HamBounds {
        west: -130.0,
        south: 25.0,
        east: -60.0,
        north: 55.0,
    }));
    assert!(!ham_viewport_query_supported(crate::amateur::HamBounds {
        west: -180.0,
        south: -85.0,
        east: 180.0,
        north: 85.0,
    }));
}

#[test]
fn zooming_to_global_scope_cancels_the_pending_viewport_query() {
    let test_root = TempCacheRoot::new("ham_global_view");
    let mut state = AmateurUiState::new(Some(test_root.path()));
    state.metadata.license_count = 1;
    state.set_view(
        crate::amateur::HamBounds {
            west: -125.0,
            south: 45.0,
            east: -120.0,
            north: 50.0,
        },
        8.0,
    );
    assert!(state.pending_query.is_some());
    assert!(state.is_loading_viewport());
    let local_generation = state
        .query_generation
        .load(std::sync::atomic::Ordering::Acquire);

    state.set_view(
        crate::amateur::HamBounds {
            west: -180.0,
            south: -85.0,
            east: 180.0,
            north: 85.0,
        },
        1.0,
    );

    assert!(state.pending_query.is_none());
    assert!(state.is_viewport_too_broad());
    assert!(!state.is_loading_viewport());
    assert!(
        state
            .query_generation
            .load(std::sync::atomic::Ordering::Acquire)
            > local_generation,
        "broadening the view must interrupt an in-flight local query"
    );
}

#[test]
fn enabling_overlay_with_empty_catalog_requests_one_download_after_metadata_load() {
    let test_root = TempCacheRoot::new("ham_auto_catalog");
    let mut state = AmateurUiState::new(Some(test_root.path()));
    state.show_overlay = false;
    state.show_overlay = true;
    state.overlay_visibility_changed();

    assert!(!state.take_auto_refresh_request());
    state.metadata_loaded = true;
    assert!(state.take_auto_refresh_request());
    assert!(!state.take_auto_refresh_request());
}

#[test]
fn empty_catalog_has_guidance_instead_of_loading_indicator() {
    use crate::engine::download_tracker;

    let _download_scope = download_tracker::TestOfflineScope::new();
    let test_root = TempCacheRoot::new("ham_empty_catalog_status");
    let mut state = AmateurUiState::new(Some(test_root.path()));

    assert!(state.is_loading_overlay());
    assert_eq!(state.catalog_guidance(), None);

    state.metadata_loaded = true;

    assert!(!state.is_loading_overlay());
    assert_eq!(
        state.catalog_guidance(),
        Some("No FCC catalog loaded. Import a folder or return online to download it.")
    );
    download_tracker::set_offline(false);
    assert_eq!(
        state.catalog_guidance(),
        Some("No FCC catalog loaded. Open Config to download it.")
    );
}

#[test]
fn land_cover_changes_invalidate_ham_links() {
    let mut config = crate::engine::landcover::LandCoverConfig::default();
    let original = land_cover_analysis_key(&config);
    assert_eq!(original, land_cover_analysis_key(&config));
    config.clutter_heights.insert(41, 42.0);
    assert_ne!(original, land_cover_analysis_key(&config));
}

#[test]
fn co_located_licenses_form_one_link_endpoint() {
    let groups = group_hams_by_location([
        ham(1, "K1AAA", 47.6101, -122.3301),
        ham(2, "K1BBB", 47.6101, -122.3301),
        ham(3, "K1CCC", 47.7000, -122.4000),
    ]);
    assert_eq!(groups.len(), 2);
    assert_eq!(groups.iter().map(Vec::len).sum::<usize>(), 3);
    assert!(groups.iter().any(|group| group.len() == 2));
}

#[test]
fn visible_site_score_work_is_bounded_and_skips_cached_locations() {
    let desired: Vec<(f64, f64)> = (0..20)
        .map(|index| (47.0 + index as f64 * 0.01, -122.0))
        .collect();
    let cached_location = (desired[0].0.to_bits(), desired[0].1.to_bits());
    let cache = std::collections::HashMap::from([(
        cached_location,
        crate::engine::site_finder::SiteScoreBreakdown::default(),
    )]);

    let pending =
        std::collections::HashSet::from([(desired[1].0.to_bits(), desired[1].1.to_bits())]);
    let failed =
        std::collections::HashSet::from([(desired[2].0.to_bits(), desired[2].1.to_bits())]);
    let batch = next_site_score_batch(&desired, &cache, &pending, &failed);

    assert_eq!(batch.len(), 16);
    assert!(!batch.contains(&desired[0]));
    assert!(!batch.contains(&desired[1]));
    assert!(!batch.contains(&desired[2]));
    assert_eq!(batch[0], desired[3]);
}
