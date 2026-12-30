use super::site_scores::MAX_SITE_SCORE_CACHE_ENTRIES;
use super::{AmateurUiState, HamEvent, PendingQuery};
use crate::amateur::{HamBounds, SearchResult};
use crate::engine::download_tracker::{self, DownloadControlState};
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

impl AmateurUiState {
    /// Drains worker events and launches the debounced viewport query. Runs on the UI thread every
    /// frame, so it only applies results; all queries and scoring run on workers.
    ///
    /// A marker or link result is held in `deferred_event` while the previous publication is still
    /// being retired, so at most one is outstanding.
    pub fn poll(&mut self, ctx: &egui::Context) {
        if self.highlighted_find_point.is_some()
            && ctx.input(|input| {
                input.pointer.any_click()
                    || input.pointer.is_decidedly_dragging()
                    || input.zoom_delta() != 1.0
                    || input.events.iter().any(|event| match event {
                        egui::Event::Key { pressed, .. } => *pressed,
                        egui::Event::MouseWheel { delta, .. } => *delta != egui::Vec2::ZERO,
                        egui::Event::Text(text) => !text.is_empty(),
                        _ => false,
                    })
            })
        {
            self.highlighted_find_point = None;
        }
        self.markers.tick(ctx);
        self.candidate_links.tick(ctx);
        while let Some(event) = self
            .deferred_event
            .take()
            .or_else(|| self.event_rx.try_recv().ok())
        {
            if matches!(&event, HamEvent::Markers { .. }) && !self.markers.can_publish()
                || matches!(&event, HamEvent::CandidateLinks { .. })
                    && !self.candidate_links.can_publish()
            {
                self.deferred_event = Some(event);
                ctx.request_repaint_after(Duration::from_millis(10));
                break;
            }
            match event {
                HamEvent::Progress {
                    operation,
                    message,
                    completed,
                    total,
                } => {
                    self.operation = Some(operation);
                    self.operation_message = if let Some(total) = total {
                        format!("{message}: {completed} / {total}")
                    } else {
                        format!("{message}: {completed}")
                    };
                    self.operation_progress = total
                        .filter(|total| *total > 0)
                        .map(|total| completed as f32 / total as f32)
                        .unwrap_or(0.0)
                        .clamp(0.0, 1.0);
                }
                HamEvent::Metadata(metadata) => {
                    self.last_error = metadata
                        .last_error
                        .as_ref()
                        .filter(|message| !message.trim().is_empty())
                        .cloned();
                    self.geocoding_view = None;
                    self.publish_catalog_metadata(metadata);
                }
                HamEvent::GeocodingViewResolved(metadata) => {
                    self.publish_catalog_metadata(metadata);
                }
                HamEvent::GeocodingFinished { metadata, error } => {
                    if let Some(metadata) = metadata {
                        self.publish_catalog_metadata(metadata);
                    }
                    self.finish_geocoding(error);
                }
                HamEvent::Markers { revision, markers } => {
                    self.query_in_flight = false;
                    if revision == self.query_revision {
                        self.markers.publish(markers);
                        self.marker_revision = self.marker_revision.wrapping_add(1);
                    } else {
                        self.markers.discard(markers);
                    }
                }
                HamEvent::QueryCanceled { revision } => {
                    // Only one viewport query is launched at a time. Its
                    // cancellation frees the slot for the newest pending view.
                    let _ = revision;
                    self.query_in_flight = false;
                }
                HamEvent::Group(group) => self.group = Some(group),
                HamEvent::LassoSelection { licenses, append } => {
                    if !append {
                        self.selected.clear();
                    }
                    for license in licenses {
                        self.selected.insert(license.uls_id, license);
                    }
                    self.candidate_links.clear();
                }
                HamEvent::CandidateLinkProgress {
                    revision,
                    completed,
                    total,
                } => {
                    if self.accepts_candidate_link_update(revision) {
                        self.operation_progress = (completed as f32 / total as f32).clamp(0.0, 1.0);
                    }
                }
                HamEvent::CandidateLinks {
                    revision,
                    links,
                    elapsed_seconds,
                    pair_count,
                } => {
                    if self.accepts_candidate_link_update(revision) {
                        self.candidate_links.publish(links);
                        if pair_count > 0 {
                            let measured = elapsed_seconds / pair_count as f64;
                            // Smoothed toward the latest run; drives the long-analysis warning.
                            self.analysis_seconds_per_pair =
                                self.analysis_seconds_per_pair * 0.4 + measured * 0.6;
                        }
                        self.operation = None;
                        self.analysis_started_at = None;
                        self.operation_message = "Candidate-link analysis complete".to_string();
                        self.operation_progress = 1.0;
                    } else {
                        self.candidate_links.discard(links);
                    }
                }
                HamEvent::SiteScoreData { revision, data } => {
                    if revision == self.site_score_revision
                        && let Some(context) = &mut self.site_score_context_key
                    {
                        context.data.acknowledge(data);
                    }
                }
                HamEvent::SiteScore {
                    revision,
                    location,
                    score,
                } => {
                    if revision == self.site_score_revision {
                        self.site_score_pending.remove(&location);
                        if self.site_score_cache.len() >= MAX_SITE_SCORE_CACHE_ENTRIES
                            && !self.site_score_cache.contains_key(&location)
                        {
                            let desired =
                                self.site_score_view.as_ref().map(|view| &view.desired_set);
                            self.site_score_cache.retain(|cached_location, _| {
                                desired.is_some_and(|desired| desired.contains(cached_location))
                            });
                            if self.site_score_cache.len() >= MAX_SITE_SCORE_CACHE_ENTRIES {
                                self.site_score_cache.clear();
                            }
                        }
                        self.site_score_cache.insert(location, score);
                        self.site_score_work_revision =
                            self.site_score_work_revision.wrapping_add(1);
                    }
                }
                HamEvent::SiteScoreBatchFinished {
                    revision,
                    locations,
                    failed,
                } => {
                    self.site_score_workers_in_flight =
                        self.site_score_workers_in_flight.saturating_sub(1);
                    self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
                    if revision == self.site_score_revision {
                        for location in locations {
                            self.site_score_pending.remove(&location);
                            if failed {
                                self.site_score_failed.insert(location);
                            }
                        }
                        if failed {
                            self.last_error = Some(
                                "Amateur Site Finder scoring stopped before returning results."
                                    .to_string(),
                            );
                        }
                        ctx.request_repaint();
                    }
                }
                HamEvent::SearchResults {
                    revision,
                    results,
                    error,
                    reference_points,
                    has_network_nodes,
                    geocode_generation,
                } => {
                    // Results from a superseded search are ignored; only the newest request
                    // clears `search_in_flight`.
                    if revision == self.search_revision {
                        self.search_in_flight = false;
                        let current = self.current_find_submission();
                        if let Some(key) = self.search_submission.take().filter(|k| k == &current) {
                            self.search_just_completed = true;
                            self.search_result_key = Some(key);
                            self.search_result_ref_points = reference_points;
                            self.search_result_has_nodes = has_network_nodes;
                            self.search_matches = results;
                            if let Some(generation) = geocode_generation {
                                self.geocode_find_results(ctx, generation);
                            }
                            self.search_error = error.or_else(|| {
                                self.search_matches
                                    .is_empty()
                                    .then(|| "No results matched this search.".to_string())
                            });
                        } else if results.len() > 256 {
                            rayon::spawn(move || drop(results));
                        }
                    }
                }
                HamEvent::SearchGeocoded {
                    revision,
                    matches,
                    failed,
                } => {
                    if matches
                        .iter()
                        .any(|hit| hit.lat.is_some() && hit.lon.is_some())
                    {
                        self.filters_changed();
                    }
                    if revision == self.search_revision && self.search_geocoding {
                        self.search_geocoding = false;
                        self.search_geocode_cancel = None;
                        self.search_geocode_failed = failed;
                        // Update rows in place so a background lookup cannot move a result
                        // while the user is pointing at it.
                        for hit in matches {
                            if let Some(SearchResult::Ham(result)) = self.search_matches.iter_mut()
                                .find(|result| matches!(result, SearchResult::Ham(ham) if ham.uls_id == hit.uls_id))
                            {
                                *result = hit;
                            }
                        }
                        self.search_just_completed = matches!(self.search_matches.as_slice(), [result] if result.coords().is_some());
                    }
                }
                HamEvent::ReferencePoints { stamp, points } => {
                    if self.ref_points_in_flight == Some(stamp) {
                        self.ref_points_in_flight = None;
                    }
                    self.ref_points_stamp = Some(stamp);
                    self.ref_points_cache = points;
                }
                HamEvent::Error { operation, message } => {
                    if operation == "Loading FCC catalog" {
                        self.metadata_loaded = true;
                    }
                    if operation == "viewport" {
                        self.query_in_flight = false;
                    } else {
                        if self.operation == Some(operation) {
                            self.operation = None;
                        }
                        self.last_error = Some(format!("{operation}: {message}"));
                    }
                }
                HamEvent::OperationFinished(operation) => {
                    if self.operation == Some(operation) {
                        self.operation = None;
                        self.operation_progress = 1.0;
                    }
                }
            }
            ctx.request_repaint();
        }

        if download_tracker::control_state() != DownloadControlState::Offline
            && self.take_auto_refresh_request()
        {
            self.start_refresh(ctx.clone());
        }

        if !self.query_in_flight {
            let ready = self
                .pending_query
                .as_ref()
                .is_some_and(|pending| pending.changed_at.elapsed() >= Duration::from_millis(160));
            if ready && let Some(pending) = self.pending_query.take() {
                self.spawn_query(pending);
            }
        }
        if !self.metadata_loaded
            || self.operation.is_some()
            || self.query_in_flight
            || self.pending_query.is_some()
            || self.search_in_flight
            || self.auto_refresh_requested
        {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    /// Records the visible map bounds and, if they changed meaningfully, schedules a debounced
    /// viewport query (160 ms, see `poll`). Over-wide views clear the markers instead of querying.
    pub fn set_view(&mut self, bounds: HamBounds, zoom: f64) {
        self.current_bounds = Some(bounds);
        if !ham_viewport_query_supported(bounds) {
            if !self.viewport_too_broad {
                self.viewport_too_broad = true;
                self.pending_query = None;
                self.last_query_key.clear();
                self.invalidate_viewport_query();
                if !self.markers.is_empty() {
                    self.markers.clear();
                    self.marker_revision = self.marker_revision.wrapping_add(1);
                }
            }
            return;
        }
        if self.viewport_too_broad {
            self.viewport_too_broad = false;
            self.last_query_key.clear();
        }
        if !self.show_overlay || self.metadata.license_count == 0 {
            return;
        }
        // Rounded so sub-pixel pans don't restart the query; includes the filter and label flag
        // because both change what the query returns.
        let key = format!(
            "{:.4}:{:.4}:{:.4}:{:.4}:{:.2}:{:?}:labels={}",
            bounds.west,
            bounds.south,
            bounds.east,
            bounds.north,
            zoom,
            self.filter,
            self.show_callsigns,
        );
        if key == self.last_query_key
            || self
                .pending_query
                .as_ref()
                .is_some_and(|pending| pending.key == key)
        {
            return;
        }
        self.invalidate_viewport_query();
        self.pending_query = Some(PendingQuery {
            bounds,
            zoom,
            key,
            changed_at: Instant::now(),
        });
    }

    pub fn filters_changed(&mut self) {
        self.last_query_key.clear();
        self.pending_query = None;
        self.invalidate_viewport_query();
    }

    pub fn overlay_visibility_changed(&mut self) {
        if !self.show_overlay {
            self.cancel_geocoding();
        }
        self.filters_changed();
        self.auto_refresh_requested = self.show_overlay && self.metadata.license_count == 0;
    }

    fn publish_catalog_metadata(&mut self, metadata: crate::amateur::HamCatalogMetadata) {
        self.metadata_loaded = true;
        self.metadata = metadata;
        self.filters_changed();
    }

    pub(super) fn take_auto_refresh_request(&mut self) -> bool {
        if !self.auto_refresh_requested || !self.metadata_loaded || self.operation.is_some() {
            return false;
        }
        self.auto_refresh_requested = false;
        self.show_overlay && self.metadata.license_count == 0
    }

    pub fn is_loading_overlay(&self) -> bool {
        self.show_overlay
            && (!self.metadata_loaded
                || self.is_loading_viewport()
                || matches!(
                    self.operation,
                    Some("FCC refresh" | "FCC import" | "Geocoding")
                ))
    }

    pub fn overlay_loading_message(&self) -> &str {
        if !self.metadata_loaded {
            "Checking local FCC catalog"
        } else if self.operation.is_some() {
            &self.operation_message
        } else {
            "Loading amateur licenses for the visible map"
        }
    }

    pub fn catalog_guidance(&self) -> Option<&'static str> {
        if !self.show_overlay || !self.metadata_loaded || self.operation.is_some() {
            return None;
        }
        if self.metadata.license_count == 0
            && download_tracker::control_state() == DownloadControlState::Offline
        {
            return Some("No FCC catalog loaded. Import a folder or return online to download it.");
        }
        if self.auto_refresh_requested {
            return None;
        }
        if self.metadata.license_count == 0 {
            return Some(if self.last_error.is_some() {
                "FCC catalog unavailable. Open Config to retry."
            } else {
                "No FCC catalog loaded. Open Config to download it."
            });
        }
        if self.metadata.geocoded_address_count == 0 {
            return Some(
                "No active license locations mapped yet. Open Config to find hams in the current view.",
            );
        }
        None
    }

    pub fn is_loading_viewport(&self) -> bool {
        self.show_overlay
            && self.metadata.license_count > 0
            && self.current_bounds.is_some()
            && !self.viewport_too_broad
            && (self.last_query_key.is_empty()
                || self.pending_query.is_some()
                || self.query_in_flight)
    }

    pub fn is_viewport_too_broad(&self) -> bool {
        self.show_overlay && self.viewport_too_broad
    }

    /// Runs the viewport marker query on a worker. The result is tagged with `query_revision`; a
    /// generation bump while it runs cancels it, and it reports `QueryCanceled` rather than an error.
    fn spawn_query(&mut self, pending: PendingQuery) {
        self.last_query_key = pending.key;
        self.query_in_flight = true;
        let path = self.database_path.clone();
        let filter = self.filter.clone();
        let show_callsigns = self.show_callsigns;
        let tx = self.event_tx.clone();
        let revision = self.query_revision;
        let generation = self.query_generation.clone();
        std::thread::spawn(move || {
            match crate::amateur::query_markers_cancellable(
                &path,
                pending.bounds,
                pending.zoom,
                &filter,
                show_callsigns,
                generation.clone(),
                revision,
            ) {
                Ok(markers) if generation.load(Ordering::Acquire) == revision => {
                    let _ = tx.send(HamEvent::Markers {
                        revision,
                        markers: Arc::new(markers),
                    });
                }
                Ok(_) => {
                    let _ = tx.send(HamEvent::QueryCanceled { revision });
                }
                Err(error) => {
                    if generation.load(Ordering::Acquire) != revision {
                        let _ = tx.send(HamEvent::QueryCanceled { revision });
                    } else {
                        let _ = tx.send(HamEvent::Error {
                            operation: "viewport",
                            message: error.to_string(),
                        });
                    }
                }
            }
        });
    }

    /// Supersedes any running or pending viewport query by bumping the shared generation.
    pub(super) fn invalidate_viewport_query(&mut self) {
        self.query_revision = self.query_revision.wrapping_add(1);
        self.query_generation
            .store(self.query_revision, Ordering::Release);
    }
}

/// Viewports wider or taller than these are not queried (the overlay would be unreadable and
/// the scan large); the marker list is cleared instead.
const MAX_HAM_VIEWPORT_WIDTH_DEGREES: f64 = 100.0;
const MAX_HAM_VIEWPORT_HEIGHT_DEGREES: f64 = 60.0;

pub(super) fn ham_viewport_query_supported(bounds: HamBounds) -> bool {
    (bounds.east - bounds.west).abs() <= MAX_HAM_VIEWPORT_WIDTH_DEGREES
        && (bounds.north - bounds.south).abs() <= MAX_HAM_VIEWPORT_HEIGHT_DEGREES
}
