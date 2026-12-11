//! UI-facing state and background orchestration for FCC amateur licenses.
//!
//! Database import and queries live in `crate::amateur`; this module keeps
//! viewport queries, selections, Site Finder scoring, and link analysis away
//! from the main rendering path.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicU64, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui;

use crate::amateur::{HamBounds, HamCatalogMetadata, HamFilter, HamLicense, HamMarker};
use crate::app::ui::window_layout;
use crate::app::{NetworkCommand, RidgeCastApp};
use crate::engine::download_tracker::{self, DownloadControlState};
use crate::graph::models::{NodeProfile, ResolvedNodeProfile};

mod node_search;

/// Cap on cached Site Finder scores; past it the cache keeps only on-screen locations.
const MAX_SITE_SCORE_CACHE_ENTRIES: usize = 20_000;
/// Locations handed to one scoring worker, so a stale view abandons work quickly.
const MAX_SITE_SCORE_BATCH_SIZE: usize = 16;
/// Concurrent scoring batches; also the number of two-thread rayon pools built.
const MAX_SITE_SCORE_WORKERS: usize = 2;
/// Viewports wider or taller than these are not queried (the overlay would be unreadable and
/// the scan large); the marker list is cleared instead.
const MAX_HAM_VIEWPORT_WIDTH_DEGREES: f64 = 100.0;
const MAX_HAM_VIEWPORT_HEIGHT_DEGREES: f64 = 60.0;

fn ham_viewport_query_supported(bounds: HamBounds) -> bool {
    (bounds.east - bounds.west).abs() <= MAX_HAM_VIEWPORT_WIDTH_DEGREES
        && (bounds.north - bounds.south).abs() <= MAX_HAM_VIEWPORT_HEIGHT_DEGREES
}

/// Returns one of the dedicated scoring pools, round-robin, or `None` if none could be built.
///
/// Separate small pools keep scoring from starving the global rayon pool that propagation uses.
fn ham_site_score_pool() -> Option<Arc<rayon::ThreadPool>> {
    static POOLS: std::sync::OnceLock<Vec<Arc<rayon::ThreadPool>>> = std::sync::OnceLock::new();
    static NEXT_POOL: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let pools = POOLS.get_or_init(|| {
        (0..MAX_SITE_SCORE_WORKERS)
            .filter_map(|pool_index| {
                rayon::ThreadPoolBuilder::new()
                    .num_threads(2)
                    .thread_name(move |thread_index| {
                        format!("ham-site-score-{pool_index}-{thread_index}")
                    })
                    .build()
                    .ok()
                    .map(Arc::new)
            })
            .collect()
    });
    if pools.is_empty() {
        None
    } else {
        let index = NEXT_POOL.fetch_add(1, Ordering::Relaxed) % pools.len();
        Some(pools[index].clone())
    }
}

/// Picks up to `MAX_SITE_SCORE_BATCH_SIZE` desired locations that are not cached, in flight, or
/// already failed. Locations are keyed by the bit patterns of their (lat, lon) so floats hash exactly.
fn next_site_score_batch(
    desired: &[(f64, f64)],
    cache: &HashMap<(u64, u64), crate::engine::site_finder::SiteScoreBreakdown>,
    pending: &std::collections::HashSet<(u64, u64)>,
    failed: &std::collections::HashSet<(u64, u64)>,
) -> Vec<(f64, f64)> {
    desired
        .iter()
        .copied()
        .filter(|(lat, lon)| {
            #[cfg(test)]
            render_tests::record_score_visit();
            let location = (lat.to_bits(), lon.to_bits());
            !cache.contains_key(&location)
                && !pending.contains(&location)
                && !failed.contains(&location)
        })
        .take(MAX_SITE_SCORE_BATCH_SIZE)
        .collect()
}

#[derive(Clone, Debug)]
pub struct HamCandidateLink {
    pub source_callsign: String,
    pub target_callsign: String,
    pub source_lat: f64,
    pub source_lon: f64,
    pub target_lat: f64,
    pub target_lon: f64,
    pub distance_m: f64,
    pub snr_forward: f64,
    pub snr_reverse: f64,
}

pub use super::amateur_render::Published;
pub use crate::display::HamColorMode;

#[derive(Clone)]
struct HamAnalysisWarning {
    key: String,
    selected_count: usize,
    location_count: usize,
    pair_count: usize,
    expected_seconds: f64,
}

enum HamEvent {
    Progress {
        operation: &'static str,
        message: String,
        completed: usize,
        total: Option<usize>,
    },
    Metadata(HamCatalogMetadata),
    Markers {
        revision: u64,
        markers: Arc<Vec<HamMarker>>,
    },
    QueryCanceled {
        revision: u64,
    },
    Group(Vec<HamLicense>),
    LassoSelection {
        licenses: Vec<HamLicense>,
        append: bool,
    },
    CandidateLinkProgress {
        revision: u64,
        completed: usize,
        total: usize,
    },
    CandidateLinks {
        revision: u64,
        links: Arc<Vec<HamCandidateLink>>,
        elapsed_seconds: f64,
        pair_count: usize,
    },
    SiteScoreData {
        revision: u64,
        data: super::amateur_render::ScoreDataRevision,
    },
    SiteScore {
        revision: u64,
        location: (u64, u64),
        score: crate::engine::site_finder::SiteScoreBreakdown,
    },
    SiteScoreBatchFinished {
        revision: u64,
        locations: Vec<(u64, u64)>,
        failed: bool,
    },
    SearchResults {
        revision: u64,
        results: Vec<crate::amateur::SearchResult>,
        error: Option<String>,
    },
    Error {
        operation: &'static str,
        message: String,
    },
    OperationFinished(&'static str),
}

struct PendingQuery {
    bounds: HamBounds,
    zoom: f64,
    key: String,
    changed_at: Instant,
}

pub struct AmateurUiState {
    pub show_overlay: bool,
    pub show_window: bool,
    pub color_mode: HamColorMode,
    pub show_callsigns: bool,
    pub show_search_window: bool,
    pub(crate) focus_search: bool,
    pub search_query: crate::amateur::AdvancedSearchQuery,
    pub search_matches: Vec<crate::amateur::SearchResult>,
    pub search_error: Option<String>,
    /// A license query is running on a worker thread. The search button stays
    /// disabled while it is, so one slow scan cannot be stacked up behind
    /// another.
    pub search_in_flight: bool,
    /// Set for the single frame after results land, so the window can jump
    /// straight to a lone match the way an inline search would have.
    pub search_just_completed: bool,
    search_revision: u64,
    search_submission: Option<crate::amateur::AdvancedSearchQuery>,
    search_network_stamp: Option<node_search::Stamp>,
    search_page: usize,
    node_search: node_search::NodeSearch,
    pub filter: HamFilter,
    pub metadata: HamCatalogMetadata,
    metadata_loaded: bool,
    auto_refresh_requested: bool,
    pub markers: Published<HamMarker>,
    pub marker_revision: u64,
    pub selected: HashMap<i64, HamLicense>,
    pub group: Option<Vec<HamLicense>>,
    pub candidate_links: Published<HamCandidateLink>,
    pub selected_system_id: Option<String>,
    pub operation: Option<&'static str>,
    pub operation_message: String,
    pub operation_progress: f32,
    pub last_error: Option<String>,
    pub database_path: PathBuf,
    pub current_bounds: Option<HamBounds>,
    viewport_too_broad: bool,
    pub nearby_margin_km: f64,
    pub analysis_seconds_per_pair: f64,
    pub analysis_started_at: Option<Instant>,
    pub site_score_cache: HashMap<(u64, u64), crate::engine::site_finder::SiteScoreBreakdown>,
    event_tx: Sender<HamEvent>,
    event_rx: Receiver<HamEvent>,
    query_revision: u64,
    query_generation: Arc<AtomicU64>,
    query_in_flight: bool,
    last_query_key: String,
    pending_query: Option<PendingQuery>,
    observed_analysis_key: String,
    started_analysis_key: String,
    analysis_changed_at: Instant,
    analysis_revision: u64,
    analysis_generation: Arc<AtomicU64>,
    analysis_download_cancel: Arc<AtomicU64>,
    candidate_link_workers: Arc<AtomicUsize>,
    analysis_warning: Option<HamAnalysisWarning>,
    approved_analysis_key: String,
    dismissed_analysis_key: String,
    site_score_context_key: Option<super::amateur_render::ScoreContext>,
    site_score_view_key: Option<super::amateur_render::ViewKey>,
    // Keep the complete result alive: its bounded retirement worker must wait
    // for the scheduler before freeing any desired-location collections.
    site_score_view: Option<Arc<super::amateur_render::View>>,
    site_score_work_revision: u64,
    site_score_attempt: Option<u64>,
    pub(crate) render_view: super::amateur_render::ViewCache,
    pub(crate) land_cover_revision: u64,
    deferred_event: Option<HamEvent>,
    site_score_revision: u64,
    site_score_generation: Arc<AtomicU64>,
    site_score_pending: std::collections::HashSet<(u64, u64)>,
    site_score_failed: std::collections::HashSet<(u64, u64)>,
    site_score_workers_in_flight: usize,
}

impl Drop for AmateurUiState {
    fn drop(&mut self) {
        self.query_generation.fetch_add(1, Ordering::Release);
        self.analysis_generation.fetch_add(1, Ordering::Release);
        self.analysis_download_cancel.store(0, Ordering::Release);
        self.site_score_generation.fetch_add(1, Ordering::Release);
        let deferred = self.deferred_event.take();
        let (_, replacement) = std::sync::mpsc::channel();
        let receiver = std::mem::replace(&mut self.event_rx, replacement);
        // Unpolled worker replies can own complete marker/license payloads.
        std::thread::spawn(move || {
            drop(deferred);
            drop(receiver);
        });
    }
}

impl AmateurUiState {
    pub fn new(cache_override: Option<&Path>) -> Self {
        let database_path = crate::amateur::database_path(cache_override);
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let state = Self {
            show_overlay: true,
            show_window: false,
            color_mode: HamColorMode::LicenseClass,
            show_callsigns: false,
            show_search_window: false,
            focus_search: false,
            search_query: crate::amateur::AdvancedSearchQuery::default(),
            search_matches: Vec::new(),
            search_error: None,
            search_in_flight: false,
            search_just_completed: false,
            search_revision: 0,
            search_submission: None,
            search_network_stamp: None,
            search_page: 0,
            node_search: Default::default(),
            filter: HamFilter::default(),
            metadata: HamCatalogMetadata::default(),
            metadata_loaded: false,
            auto_refresh_requested: false,
            markers: Default::default(),
            marker_revision: 0,
            selected: HashMap::new(),
            group: None,
            candidate_links: Default::default(),
            selected_system_id: Some(crate::graph::models::SystemProfile::default().id),
            operation: None,
            operation_message: String::new(),
            operation_progress: 0.0,
            last_error: None,
            database_path,
            current_bounds: None,
            viewport_too_broad: false,
            nearby_margin_km: 40.0,
            analysis_seconds_per_pair: 0.02,
            analysis_started_at: None,
            site_score_cache: HashMap::new(),
            event_tx,
            event_rx,
            query_revision: 0,
            query_generation: Arc::new(AtomicU64::new(0)),
            query_in_flight: false,
            last_query_key: String::new(),
            pending_query: None,
            observed_analysis_key: String::new(),
            started_analysis_key: String::new(),
            analysis_changed_at: Instant::now(),
            analysis_revision: 0,
            analysis_generation: Arc::new(AtomicU64::new(0)),
            analysis_download_cancel: Arc::new(AtomicU64::new(0)),
            candidate_link_workers: Arc::new(AtomicUsize::new(0)),
            analysis_warning: None,
            approved_analysis_key: String::new(),
            dismissed_analysis_key: String::new(),
            site_score_context_key: None,
            site_score_view_key: None,
            site_score_view: None,
            site_score_work_revision: 0,
            site_score_attempt: None,
            render_view: Default::default(),
            land_cover_revision: 0,
            deferred_event: None,
            site_score_revision: 0,
            site_score_generation: Arc::new(AtomicU64::new(0)),
            site_score_pending: std::collections::HashSet::new(),
            site_score_failed: std::collections::HashSet::new(),
            site_score_workers_in_flight: 0,
        };

        let database_path = state.database_path.clone();
        let metadata_tx = state.event_tx.clone();
        std::thread::spawn(
            move || match crate::amateur::load_metadata(&database_path) {
                Ok(metadata) => {
                    let _ = metadata_tx.send(HamEvent::Metadata(metadata));
                }
                Err(error) => {
                    let _ = metadata_tx.send(HamEvent::Error {
                        operation: "Loading FCC catalog",
                        message: error.to_string(),
                    });
                }
            },
        );
        state
    }

    /// Imports the FCC extract sitting in the working directory, if the catalog
    /// is still empty.
    ///
    /// This deliberately does not live in `new`. The probe is relative to the
    /// process working directory, and the import writes hundreds of megabytes
    /// on a background thread, so constructing the state must not trigger it as
    /// a surprise — only the running app opts in.
    pub fn start_bundled_import_if_needed(&mut self, ctx: &egui::Context) {
        if self.metadata.license_count == 0 && Path::new("amateur").join("HD.dat").is_file() {
            self.start_local_import(PathBuf::from("amateur"), ctx.clone());
        }
    }

    /// Rebuilds the state against a different cache root, keeping user-facing settings and the
    /// render cache but dropping selections, results and in-flight work (their generations bump).
    pub fn rebind_cache(&mut self, cache_root: &Path) {
        self.invalidate_viewport_query();
        let mut replacement = Self::new(Some(cache_root));
        replacement.show_overlay = self.show_overlay;
        replacement.show_window = self.show_window;
        replacement.color_mode = self.color_mode;
        replacement.show_callsigns = self.show_callsigns;
        replacement.filter = self.filter.clone();
        replacement.selected_system_id = self.selected_system_id.clone();
        replacement.nearby_margin_km = self.nearby_margin_km;
        replacement.analysis_seconds_per_pair = self.analysis_seconds_per_pair;
        self.render_view.rebind();
        replacement.render_view = std::mem::take(&mut self.render_view);
        *self = replacement;
    }

    pub(crate) fn query_revision(&self) -> u64 {
        self.query_revision
    }

    pub(crate) fn render_markers(&self) -> Arc<Vec<HamMarker>> {
        self.markers.snapshot()
    }

    pub(crate) fn render_links(&self) -> Arc<Vec<HamCandidateLink>> {
        self.candidate_links.snapshot()
    }

    /// Drains worker events and launches the debounced viewport query. Runs on the UI thread every
    /// frame, so it only applies results; all queries and scoring run on workers.
    ///
    /// A marker or link result is held in `deferred_event` while the previous publication is still
    /// being retired, so at most one is outstanding.
    pub fn poll(&mut self, ctx: &egui::Context) {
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
                    self.metadata_loaded = true;
                    self.last_error = metadata
                        .last_error
                        .as_ref()
                        .filter(|message| !message.trim().is_empty())
                        .cloned();
                    self.metadata = metadata;
                    self.last_query_key.clear();
                    self.invalidate_viewport_query();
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
                } => {
                    // Results from a superseded search are ignored; only the newest request
                    // clears `search_in_flight`.
                    if revision == self.search_revision {
                        self.search_in_flight = false;
                        if self.search_submission.take().as_ref() == Some(&self.search_query) {
                            self.search_just_completed = true;
                            self.search_matches = results;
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
        self.filters_changed();
        self.auto_refresh_requested = self.show_overlay && self.metadata.license_count == 0;
    }

    fn take_auto_refresh_request(&mut self) -> bool {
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

    /// Starts a new scoring revision when the scoring context or the on-screen view changed, and
    /// does nothing otherwise. A changed context also drops every cached score; a changed view
    /// only forgets pending and failed locations. Bumping the generation cancels running workers.
    fn prepare_site_score_request(
        &mut self,
        context_key: super::amateur_render::ScoreContext,
        view: Option<(
            super::amateur_render::ViewKey,
            Arc<super::amateur_render::View>,
        )>,
    ) {
        let context_changed = self.site_score_context_key.as_ref().is_none_or(|previous| {
            !previous.same_settings(&context_key)
                || (self.site_score_workers_in_flight == 0 && previous.data != context_key.data)
        });
        // Solves read live managers and can themselves load/evict decoded tiles.
        // Their completion acknowledges those revisions before publishing scores.
        // Idle data changes invalidate; authored settings/identity changes always
        // cancel immediately. Concurrent external loads during a solve are part
        // of that same live-source interval, not an immutable source snapshot.
        let view_key = view.as_ref().map(|(key, _)| key.clone());
        let view_changed = self.site_score_view_key != view_key;
        if !context_changed && !view_changed {
            return;
        }
        if context_changed {
            self.site_score_context_key = Some(context_key);
            self.site_score_cache.clear();
        }
        self.site_score_view_key = view_key;
        self.site_score_view = view.map(|(_, view)| view);
        self.site_score_pending.clear();
        self.site_score_failed.clear();
        self.site_score_revision = self.site_score_revision.wrapping_add(1);
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        self.site_score_generation
            .store(self.site_score_revision, Ordering::Release);
    }

    /// Abandons the current scoring view (e.g. Site Finder scoring turned off) and cancels workers.
    fn cancel_site_score_request(&mut self) {
        if self.site_score_view_key.is_none() && self.site_score_view.is_none() {
            return;
        }
        self.site_score_view = None;
        self.site_score_view_key = None;
        self.site_score_pending.clear();
        self.site_score_failed.clear();
        self.site_score_revision = self.site_score_revision.wrapping_add(1);
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        self.site_score_generation
            .store(self.site_score_revision, Ordering::Release);
    }

    /// Reserves the next batch of unscored locations for a worker, or `None` when workers are
    /// saturated, nothing is left, or nothing changed since the last empty attempt.
    ///
    /// Returns the revision the results must carry so stale replies can be ignored.
    fn begin_site_score_batch(&mut self) -> Option<(u64, Vec<(f64, f64)>)> {
        if self.site_score_workers_in_flight >= MAX_SITE_SCORE_WORKERS
            || self.site_score_attempt == Some(self.site_score_work_revision)
        {
            return None;
        }
        self.site_score_attempt = Some(self.site_score_work_revision);
        let view = self.site_score_view.as_ref()?;
        let batch = next_site_score_batch(
            &view.desired,
            &self.site_score_cache,
            &self.site_score_pending,
            &self.site_score_failed,
        );
        if batch.is_empty() {
            return None;
        }
        self.site_score_pending.extend(
            batch
                .iter()
                .map(|(lat, lon)| (lat.to_bits(), lon.to_bits())),
        );
        self.site_score_workers_in_flight += 1;
        self.site_score_work_revision = self.site_score_work_revision.wrapping_add(1);
        Some((self.site_score_revision, batch))
    }

    pub(crate) fn failed_site_scores(&self) -> &std::collections::HashSet<(u64, u64)> {
        &self.site_score_failed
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

    /// Runs the advanced license search on a worker thread.
    ///
    /// The free-text criteria compile to unanchored `LIKE` scans over the whole
    /// FCC license and address tables, which takes seconds on a full catalog —
    /// far too long to spend inside a frame. `node_matches` are found in memory
    /// and shown immediately; the license rows are appended when they arrive.
    fn spawn_search(
        &mut self,
        query: crate::amateur::AdvancedSearchQuery,
        node_matches: Option<(node_search::Matches, crate::graph::routing::NodeListSource)>,
        ctx: egui::Context,
    ) {
        self.search_revision = self.search_revision.wrapping_add(1);
        self.search_in_flight = true;
        self.search_just_completed = false;
        let revision = self.search_revision;
        let path = self.database_path.clone();
        let tx = self.event_tx.clone();
        let submitted_offline = download_tracker::control_state() == DownloadControlState::Offline;
        let generation = download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let mut results = node_matches.map_or_else(Vec::new, |(matches, source)| {
                matches.into_results(&source.into_mesh())
            });
            let search = || crate::amateur::search_advanced(&path, &query, 50);
            let outcome = download_tracker::with_download_generation(generation, || {
                if submitted_offline {
                    download_tracker::with_cached_downloads_only(search)
                } else {
                    search()
                }
            });
            let error = match outcome {
                Ok(external_results) => {
                    results.extend(external_results);
                    None
                }
                Err(error) => Some(error.to_string()),
            };
            let _ = tx.send(HamEvent::SearchResults {
                revision,
                results,
                error,
            });
            ctx.request_repaint();
        });
    }

    fn clear_search_matches(&mut self) {
        let retired = std::mem::take(&mut self.search_matches);
        if retired.len() > 256 {
            rayon::spawn(move || drop(retired));
        }
        self.search_error = None;
        self.search_just_completed = false;
        self.search_page = 0;
    }

    /// Supersedes any running or pending viewport query by bumping the shared generation.
    fn invalidate_viewport_query(&mut self) {
        self.query_revision = self.query_revision.wrapping_add(1);
        self.query_generation
            .store(self.query_revision, Ordering::Release);
    }

    /// Imports FCC data files from `directory` on a worker; no-op while another operation runs.
    pub fn start_local_import(&mut self, directory: PathBuf, ctx: egui::Context) {
        if self.operation.is_some() {
            return;
        }
        self.operation = Some("FCC import");
        self.operation_message = "Preparing local FCC files".to_string();
        self.operation_progress = 0.0;
        self.last_error = None;
        let path = self.database_path.clone();
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let result = crate::amateur::import_directory(&path, &directory, |message, count| {
                let _ = tx.send(HamEvent::Progress {
                    operation: "FCC import",
                    message: message.to_string(),
                    completed: count,
                    total: None,
                });
                ctx.request_repaint();
            });
            match result {
                Ok(metadata) => {
                    let _ = tx.send(HamEvent::Metadata(metadata));
                    let _ = tx.send(HamEvent::OperationFinished("FCC import"));
                }
                Err(error) => {
                    crate::amateur::store_last_error(&path, &error.to_string());
                    let _ = tx.send(HamEvent::Error {
                        operation: "FCC import",
                        message: error.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Downloads the FCC archive and imports it on a worker; no-op while another operation runs.
    /// A failure is also persisted via `store_last_error` so it survives a restart.
    pub fn start_refresh(&mut self, ctx: egui::Context) {
        if self.operation.is_some() {
            return;
        }
        self.operation = Some("FCC refresh");
        self.operation_message = "Connecting to the FCC".to_string();
        self.operation_progress = 0.0;
        self.last_error = None;
        let database = self.database_path.clone();
        let cache_dir = database.parent().unwrap_or(Path::new(".")).to_path_buf();
        let tx = self.event_tx.clone();
        let generation = download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::FccAmateur,
            );
            let archive = download_tracker::with_download_generation(generation, || {
                crate::amateur::download_fcc_archive(&cache_dir, |completed, total| {
                    let _ = tx.send(HamEvent::Progress {
                        operation: "FCC refresh",
                        message: "Downloading FCC archive".to_string(),
                        completed,
                        total,
                    });
                    ctx.request_repaint();
                })
            });
            let result = archive.and_then(|archive| {
                crate::amateur::import_zip(&database, &archive, |message, completed| {
                    let _ = tx.send(HamEvent::Progress {
                        operation: "FCC refresh",
                        message: message.to_string(),
                        completed,
                        total: None,
                    });
                    ctx.request_repaint();
                })
            });
            match result {
                Ok(metadata) => {
                    let _ = tx.send(HamEvent::Metadata(metadata));
                    let _ = tx.send(HamEvent::OperationFinished("FCC refresh"));
                }
                Err(error) => {
                    crate::amateur::store_last_error(&database, &error.to_string());
                    let _ = tx.send(HamEvent::Error {
                        operation: "FCC refresh",
                        message: error.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Geocodes FCC addresses within the current map bounds plus `nearby_margin_km` on a worker
    /// (network calls to the Census geocoder). No-op while another operation runs.
    pub fn start_geocoding_nearby(&mut self, ctx: egui::Context) {
        if self.operation.is_some() {
            return;
        }
        let Some(bounds) = self.current_bounds else {
            self.last_error = Some("Open the map before finding nearby hams.".to_string());
            return;
        };
        self.operation = Some("Geocoding");
        self.operation_message = "Finding FCC addresses near the current map".to_string();
        self.operation_progress = 0.0;
        self.last_error = None;
        let database = self.database_path.clone();
        let filter = self.filter.clone();
        let margin_km = self.nearby_margin_km;
        let tx = self.event_tx.clone();
        let generation = download_tracker::cancel_all_generation();
        std::thread::spawn(move || {
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::CensusGeocoder,
            );
            let result = download_tracker::with_download_generation(generation, || {
                crate::amateur::geocode_missing_nearby(
                    &database,
                    bounds,
                    margin_km,
                    &filter,
                    |completed, total, message| {
                        let _ = tx.send(HamEvent::Progress {
                            operation: "Geocoding",
                            message: message.to_string(),
                            completed,
                            total: Some(total),
                        });
                        ctx.request_repaint();
                    },
                )
            });
            match result {
                Ok(metadata) => {
                    let _ = tx.send(HamEvent::Metadata(metadata));
                    let _ = tx.send(HamEvent::OperationFinished("Geocoding"));
                }
                Err(error) => {
                    let _ = tx.send(HamEvent::Error {
                        operation: "Geocoding",
                        message: error.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Loads up to 1000 licenses inside a clustered marker's cell on a worker; `group` is empty
    /// (not `None`) until they arrive.
    pub fn open_group(&mut self, marker: HamMarker) {
        self.group = Some(Vec::new());
        let path = self.database_path.clone();
        let filter = self.filter.clone();
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let result = crate::amateur::query_licenses_in_bounds(
                &path,
                HamBounds {
                    west: marker.west,
                    south: marker.south,
                    east: marker.east,
                    north: marker.north,
                },
                &filter,
                1000,
            );
            match result {
                Ok(group) => {
                    let _ = tx.send(HamEvent::Group(group));
                }
                Err(error) => {
                    let _ = tx.send(HamEvent::Error {
                        operation: "license group",
                        message: error.to_string(),
                    });
                }
            }
        });
    }

    /// Selects licenses inside a lasso polygon. The database is queried by the polygon's bounding
    /// box (capped at 5000 rows) and refined with a point-in-polygon test on the worker. Polygons
    /// under three points are ignored. `append` adds to the selection instead of replacing it.
    pub fn select_in_polygon(
        &mut self,
        polygon: Vec<(f64, f64)>,
        append: bool,
        ctx: egui::Context,
    ) {
        if polygon.len() < 3 {
            return;
        }
        let bounds = lasso_bounds(&polygon);
        let path = self.database_path.clone();
        let filter = self.filter.clone();
        let tx = self.event_tx.clone();
        std::thread::spawn(move || {
            let result = crate::amateur::query_licenses_in_bounds(&path, bounds, &filter, 5000);
            match result {
                Ok(mut licenses) => {
                    licenses.retain(|license| {
                        geo_point_in_polygon((license.lat, license.lon), &polygon)
                    });
                    let _ = tx.send(HamEvent::LassoSelection { licenses, append });
                }
                Err(error) => {
                    let _ = tx.send(HamEvent::Error {
                        operation: "ham area selection",
                        message: error.to_string(),
                    });
                }
            }
            ctx.request_repaint();
        });
    }

    /// Notes the current selection/settings fingerprint. A change restarts the 250 ms settle timer
    /// and cancels any running candidate-link analysis.
    pub fn observe_analysis_key(&mut self, key: String) {
        if key != self.observed_analysis_key {
            self.observed_analysis_key = key;
            self.analysis_changed_at = Instant::now();
            self.invalidate_candidate_link_analysis();
            self.started_analysis_key.clear();
            self.candidate_links.clear();
            self.analysis_warning = None;
            self.approved_analysis_key.clear();
            self.dismissed_analysis_key.clear();
        }
    }

    pub(crate) fn is_calculating_candidate_links(&self) -> bool {
        self.operation == Some("Candidate links")
    }

    pub(crate) fn candidate_link_worker_active(&self) -> bool {
        self.candidate_link_workers.load(Ordering::Acquire) > 0
    }

    fn accepts_candidate_link_update(&self, revision: u64) -> bool {
        self.is_calculating_candidate_links() && revision == self.analysis_revision
    }

    fn invalidate_candidate_link_analysis(&mut self) {
        self.analysis_revision = self.analysis_revision.wrapping_add(1);
        self.analysis_generation
            .store(self.analysis_revision, Ordering::Release);
        self.analysis_download_cancel.store(0, Ordering::Release);
        if self.is_calculating_candidate_links() {
            self.operation = None;
            self.analysis_started_at = None;
            self.operation_progress = 0.0;
        }
    }

    pub(crate) fn stop_candidate_link_analysis(&mut self) {
        if self.is_calculating_candidate_links() {
            // Keep the started key so automatic analysis does not restart for the same inputs.
            self.invalidate_candidate_link_analysis();
            self.operation_message = "Candidate-link calculation stopped".into();
        }
    }

    /// True once two or more distinct locations are selected, the inputs have been stable for
    /// 250 ms, and this exact input set has not already been analyzed.
    pub fn analysis_ready(&self) -> bool {
        self.selected_location_count() >= 2
            && self.operation.is_none()
            && self.observed_analysis_key != self.started_analysis_key
            && self.analysis_changed_at.elapsed() >= Duration::from_millis(250)
    }

    /// Estimated analysis time: unordered location pairs times the smoothed per-pair cost.
    pub fn expected_analysis_seconds(&self) -> f64 {
        let count = self.selected_location_count();
        let pairs = count.saturating_mul(count.saturating_sub(1)) / 2;
        pairs as f64 * self.analysis_seconds_per_pair
    }

    /// Number of distinct locations among the selection (co-located licenses count once).
    pub fn selected_location_count(&self) -> usize {
        self.selected
            .values()
            .map(|license| ham_location_key(license.lat, license.lon))
            .collect::<std::collections::HashSet<_>>()
            .len()
    }

    /// Marks the current inputs as started and returns their key and the revision that results
    /// must match to be accepted.
    pub fn begin_analysis(&mut self) -> (String, u64) {
        self.started_analysis_key = self.observed_analysis_key.clone();
        self.operation = Some("Candidate links");
        self.operation_progress = 0.0;
        self.analysis_started_at = Some(Instant::now());
        self.analysis_download_cancel = Arc::new(AtomicU64::new(1));
        (self.started_analysis_key.clone(), self.analysis_revision)
    }

    /// True while a prediction above 2 s still awaits the user's approval, caching the warning
    /// details for the dialog.
    pub fn slow_analysis_needs_confirmation(&mut self) -> bool {
        if self.expected_analysis_seconds() <= 2.0
            || self.approved_analysis_key == self.observed_analysis_key
        {
            return false;
        }
        if self.dismissed_analysis_key == self.observed_analysis_key {
            return true;
        }
        if self
            .analysis_warning
            .as_ref()
            .is_none_or(|warning| warning.key != self.observed_analysis_key)
        {
            let selected_count = self.selected.len();
            let location_count = self.selected_location_count();
            self.analysis_warning = Some(HamAnalysisWarning {
                key: self.observed_analysis_key.clone(),
                selected_count,
                location_count,
                pair_count: location_count.saturating_mul(location_count.saturating_sub(1)) / 2,
                expected_seconds: self.expected_analysis_seconds(),
            });
        }
        true
    }

    pub fn freshness_text(&self) -> String {
        let source = self
            .metadata
            .source_created_at
            .as_deref()
            .unwrap_or("unknown FCC date");
        let pulled = self
            .metadata
            .pulled_at_unix
            .or(self.metadata.imported_at_unix)
            .map(format_relative_time)
            .unwrap_or_else(|| "never".to_string());
        format!("FCC data: {source} · pulled {pulled}")
    }
}

/// Even-odd ray-casting test. `point` and `polygon` must use the same axis order; the geometry is
/// treated as planar, which is fine for the small areas a lasso covers. `polygon` must be non-empty.
/// The bounding box of a lasso polygon given as `(lat, lon)` points.
fn lasso_bounds(polygon: &[(f64, f64)]) -> HamBounds {
    let (mut south, mut west) = (f64::INFINITY, f64::INFINITY);
    let (mut north, mut east) = (f64::NEG_INFINITY, f64::NEG_INFINITY);
    for &(lat, lon) in polygon {
        south = south.min(lat);
        north = north.max(lat);
        west = west.min(lon);
        east = east.max(lon);
    }
    HamBounds {
        west,
        south,
        east,
        north,
    }
}

fn geo_point_in_polygon(point: (f64, f64), polygon: &[(f64, f64)]) -> bool {
    let mut inside = false;
    let mut j = polygon.len() - 1;
    for i in 0..polygon.len() {
        let (xi, yi) = polygon[i];
        let (xj, yj) = polygon[j];
        if (yi > point.1) != (yj > point.1) && point.0 < (xj - xi) * (point.1 - yi) / (yj - yi) + xi
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn format_relative_time(timestamp: i64) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let seconds = now.saturating_sub(timestamp);
    if seconds < 120 {
        "just now".to_string()
    } else if seconds < 7200 {
        format!("{} minutes ago", seconds / 60)
    } else if seconds < 172_800 {
        format!("{} hours ago", seconds / 3600)
    } else {
        format!("{} days ago", seconds / 86_400)
    }
}

fn format_analysis_duration(seconds: f64) -> String {
    if seconds < 60.0 {
        format!("about {:.0} seconds", seconds.max(1.0))
    } else if seconds < 3600.0 {
        format!("about {:.1} minutes", seconds / 60.0)
    } else {
        format!("about {:.1} hours", seconds / 3600.0)
    }
}

impl RidgeCastApp {
    pub fn show_amateur_window(&mut self, ui: &mut egui::Ui) {
        self.show_search_window(ui);
        self.show_ham_analysis_warning(ui);
        if !self.amateur.show_window {
            self.show_amateur_group_window(ui);
            return;
        }
        let mut open = self.amateur.show_window;
        let mut filters_changed = false;
        let mut create_selected = false;
        let mut rf_system_changed = false;

        window_layout::fit_to_contents(
            egui::Window::new("FCC Amateur Licenses")
                .open(&mut open)
                .default_width(440.0)
                .min_width(360.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                    crate::app::ui::tool_guides::button(ui, crate::app::ui::tool_guides::ToolGuide::Amateur);
                let overlay_changed = ui
                    .horizontal(|ui| {
                        let changed = ui
                            .checkbox(
                                &mut self.amateur.show_overlay,
                                "Show FCC amateur overlay",
                            )
                            .on_hover_text(
                                "Show geocoded FCC mailing addresses on the map. While online, RidgeCast downloads the catalog if needed. These are not verified radio sites.",
                            )
                            .changed();
                        if self.amateur.is_loading_overlay() {
                            ui.add(egui::Spinner::new().size(14.0))
                                .on_hover_text(self.amateur.overlay_loading_message());
                        } else if self.amateur.is_viewport_too_broad() {
                            ui.colored_label(egui::Color32::from_rgb(225, 170, 70), "⚠")
                                .on_hover_text(
                                    "Zoom in to display amateur licenses; this view is too broad.",
                                );
                        }
                        changed
                    })
                    .inner;
                if overlay_changed {
                    self.amateur.overlay_visibility_changed();
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }
                ui.label(self.amateur.freshness_text());
                if let Some(source) = &self.amateur.metadata.source {
                    ui.small(format!("Source: {source}"));
                }
                ui.label(format!(
                    "{} licenses · {} active · {}/{} addresses cached",
                    self.amateur.metadata.license_count,
                    self.amateur.metadata.active_count,
                    self.amateur.metadata.geocoded_address_count,
                    self.amateur.metadata.total_address_count,
                ));
                ui.small(
                    "Only areas you request are geocoded. Locations are estimates from public mailing addresses.",
                );

                let view_is_local = self.amateur.current_bounds.is_some_and(|bounds| {
                    (bounds.east - bounds.west).abs() <= 20.0
                        && (bounds.north - bounds.south).abs() <= 15.0
                });
                ui.horizontal(|ui| {
                    let busy = self.amateur.operation.is_some();
                    let offline = download_tracker::control_state() == DownloadControlState::Offline;
                    if ui.add_enabled(!busy && !offline, egui::Button::new("Refresh from FCC"))
                        .on_hover_text("Download and refresh the local FCC license catalog.")
                        .on_disabled_hover_text(if offline {
                            "Turn off Work Offline to refresh from the FCC."
                        } else {
                            "Wait for the current catalog operation to finish."
                        })
                        .clicked() {
                        self.amateur.start_refresh(ui.ctx().clone());
                    }
                    if ui
                        .add_enabled(
                            !busy
                                && !offline
                                && view_is_local
                                && self.amateur.metadata.license_count > 0,
                            egui::Button::new("Find hams in current view"),
                        )
                        .on_hover_text(
                            "Uses a Census postal-area index, then sends FCC licensees' mailing addresses near the visible map to the Census geocoder.",
                        )
                        .on_disabled_hover_text(if offline {
                            "Turn off Work Offline to geocode nearby addresses."
                        } else {
                            "Load a catalog, zoom in, and wait for any current catalog operation to finish."
                        })
                        .clicked()
                    {
                        self.amateur.start_geocoding_nearby(ui.ctx().clone());
                    }
                    let folder_dialog = egui::Id::new("amateur-import-folder");
                    let choosing = crate::app::ui::file_dialog::is_pending(ui.ctx(), folder_dialog);
                    if ui.add_enabled(!busy && !choosing, egui::Button::new("Import folder…"))
                        .on_hover_text("Import FCC license data files from a local folder.")
                        .clicked()
                    {
                        crate::app::ui::file_dialog::request(ui.ctx(), folder_dialog, || {
                            rfd::FileDialog::new().pick_folder()
                        });
                    }
                    if let Some(Some(folder)) =
                        crate::app::ui::file_dialog::take(ui.ctx(), folder_dialog)
                    {
                        self.amateur.start_local_import(folder, ui.ctx().clone());
                    }
                });
                ui.horizontal(|ui| {
                    ui.label("Look beyond the visible map:");
                    let mut meters = self.amateur.nearby_margin_km * 1000.0;
                    if crate::app::units::distance_slider(
                        ui,
                        self.unit_system,
                        &mut meters,
                        0.0..=500_000.0,
                        "Search margin",
                        "Extend amateur-license queries this far beyond the visible map.",
                    )
                    .changed() {
                        self.amateur.nearby_margin_km = meters / 1000.0;
                    }
                });
                if self
                    .amateur
                    .current_bounds
                    .is_some_and(|_| !view_is_local)
                {
                    ui.colored_label(
                        egui::Color32::from_rgb(225, 170, 70),
                        "Zoom in before finding hams; this view is too broad.",
                    );
                }

                if self.amateur.operation.is_some() {
                    ui.add(
                        egui::ProgressBar::new(self.amateur.operation_progress)
                            .show_percentage()
                            .text(self.amateur.operation_message.clone()),
                    );
                }
                if let Some(error) = &self.amateur.last_error {
                    ui.colored_label(egui::Color32::from_rgb(230, 100, 80), error);
                }

                ui.separator();
                ui.strong("License status");
                ui.horizontal_wrapped(|ui| {
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.active, "Active").on_hover_text("Show currently active licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.expired, "Expired").on_hover_text("Show expired licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.canceled, "Canceled").on_hover_text("Show canceled licenses.").changed();
                    filters_changed |= ui.checkbox(&mut self.amateur.filter.terminated, "Terminated").on_hover_text("Show terminated licenses.").changed();
                });

                ui.add_space(4.0);
                ui.strong("Operator class");
                ui.horizontal_wrapped(|ui| {
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.technician, "Technician")
                        .on_hover_text("Show Technician class licenses (VHF/UHF and limited HF privileges).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.general, "General")
                        .on_hover_text("Show General class licenses (broad HF privileges).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.extra, "Extra")
                        .on_hover_text("Show Amateur Extra class licenses (all amateur frequency bands).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.advanced, "Advanced")
                        .on_hover_text("Show legacy Advanced class licenses (renewed licenses only).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.novice, "Novice")
                        .on_hover_text("Show legacy Novice class licenses (entry-level historical class).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.technician_plus, "Tech Plus")
                        .on_hover_text("Show legacy Technician Plus class licenses (Technician with Morse code credit).")
                        .changed();
                    filters_changed |= ui
                        .checkbox(&mut self.amateur.filter.no_class, "No class / club")
                        .on_hover_text("Show club stations, military recreation, and licenses with unassigned operator classes.")
                        .changed();
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    filters_changed |= ui
                        .checkbox(
                            &mut self.amateur.filter.recently_licensed_only,
                            "New hams licensed within",
                        )
                        .on_hover_text("Filter to show only amateur operators licensed within the specified number of years.")
                        .changed();
                    filters_changed |= ui
                        .add(
                            crate::app::ui::drag_value(&mut self.amateur.filter.recently_licensed_years)
                                .range(1..=50)
                                .suffix(" years"),
                        )
                        .on_hover_text("Number of years since initial license grant to consider an operator newly licensed.")
                        .changed();
                });
                ui.small(
                    "“New” uses the earliest event in FCC license history, so ordinary renewals are excluded.",
                );

                ui.separator();
                ui.horizontal(|ui| {
                    ui.strong(format!(
                        "Selected: {} licenses at {} locations",
                        self.amateur.selected.len(),
                        self.amateur.selected_location_count()
                    ));
                    if ui
                        .button("Clear")
                        .on_hover_text("Deselect all amateur licenses and clear candidate links.")
                        .clicked()
                    {
                        self.amateur.selected.clear();
                        self.amateur.candidate_links.clear();
                    }
                });

                let feet_first = self.unit_system.prefers_feet();
                egui::ComboBox::from_label("RF system for created nodes / analysis")
                    .selected_text(
                        self.amateur
                            .selected_system_id
                            .as_deref()
                            .and_then(|id| self.mesh.system_for_selection(id))
                            .map(|system| system.short_string_with(feet_first))
                            .unwrap_or_else(|| "Default System".into()),
                    )
                    .show_ui(ui, |ui| {
                        for system in self.mesh.available_systems() {
                            rf_system_changed |= ui.selectable_value(
                                &mut self.amateur.selected_system_id,
                                Some(system.id.clone()),
                                system.short_string_with(feet_first),
                            ).on_hover_text(format!(
                                "Use this profile for reference analysis; creating nodes adds an editable network copy if needed. ID: {}.",
                                system.id
                            )).changed();
                        }
                    })
                    .response
                    .on_hover_text(
                        "Selected amateur locations use this radio system for automatic coverage, candidate links, and newly created nodes.",
                    );
                ui.horizontal(|ui| {
                    create_selected = ui
                        .add_enabled(
                            !self.is_online_network() && !self.amateur.selected.is_empty(),
                            egui::Button::new("Create selected nodes"),
                        )
                        .on_hover_text("Create planning nodes from the selected amateur locations.")
                        .on_disabled_hover_text(if self.is_online_network() {
                            "Create a batch from amateur locations in a local network."
                        } else {
                            "Select one or more amateur locations first."
                        })
                        .clicked();
                });
                if self.amateur.selected.len() >= 2
                    && self.amateur.selected_location_count() < 2
                {
                    ui.small(
                        "All selected licenses are co-located; one coverage is calculated and there are no paths to evaluate.",
                    );
                } else if self.amateur.selected_location_count() >= 2 {
                    ui.small(
                        "Coverage and viable links are recalculated automatically after selection.",
                    );
                } else if self.amateur.selected_location_count() == 1 {
                    ui.small("Coverage is recalculated automatically for the selected location.");
                }
                if !self.amateur.candidate_links.is_empty() {
                    ui.label(format!(
                        "{} viable candidate pair{}",
                        self.amateur.candidate_links.len(),
                        if self.amateur.candidate_links.len() == 1 { "" } else { "s" }
                    ));
                    ui.push_id("ham_candidate_links", |ui| {
                            for link in self.amateur.candidate_links.iter() {
                                ui.horizontal_wrapped(|ui| {
                                    ui.strong(format!(
                                        "{} ↔ {}",
                                        link.source_callsign, link.target_callsign
                                    ));
                                    ui.label(format!(
                                        "{} · {:.1}/{:.1} dB",
                                        self.unit_system.distance(link.distance_m),
                                        link.snr_forward,
                                        link.snr_reverse
                                    ));
                                });
                            }
                        });
                }
            }));
        self.amateur.show_window = open;
        if filters_changed {
            self.amateur.filters_changed();
        }
        if create_selected {
            self.create_nodes_from_selected_hams(ui.ctx());
        }
        if rf_system_changed && !self.amateur.selected.is_empty() {
            self.trigger_coverage_for_selection(ui.ctx(), false);
        }
        self.show_amateur_group_window(ui);
    }

    /// Draws current search results and schedules matching on background workers.
    fn show_search_window(&mut self, ui: &mut egui::Ui) {
        let network_stamp = (
            self.network_document.epoch,
            self.network_document.authored_revision(),
        );
        if self
            .amateur
            .search_network_stamp
            .is_some_and(|stamp| stamp != network_stamp)
        {
            self.amateur.search_network_stamp = None;
            self.amateur.search_submission = None;
            self.amateur.clear_search_matches();
        }
        if !self.amateur.show_search_window {
            // Results that land after the window is closed must not move the
            // map the next time it is opened.
            self.amateur.search_just_completed = false;
            if !self.amateur.search_in_flight {
                self.amateur.search_submission = None;
            }
            return;
        }
        let mut open = self.amateur.show_search_window;
        let edit_nodes = self.can_edit_shared_nodes();
        let matches = &self.amateur.search_matches;
        let search_busy = self.amateur.search_in_flight || self.amateur.search_submission.is_some();
        let mut search_requested = false;
        let mut show_match = None;
        // Defer allocation and insertion until the search-result borrow ends.
        let mut add_node_from_search: Option<crate::graph::models::NodeProfile> = None;
        let mut selected_node_jump = None;

        const LATLON_DISABLED_TOOLTIP: &str =
            "Clear Lat/Long to search by address, callsign, name, or node.";
        const OTHER_DISABLED_TOOLTIP: &str =
            "Clear other search fields to search by Lat/Long coordinates.";

        let latlon_active = !self.amateur.search_query.latlon.trim().is_empty();
        let other_active = !self.amateur.search_query.callsign.trim().is_empty()
            || !self.amateur.search_query.name.trim().is_empty()
            || !self.amateur.search_query.address.trim().is_empty()
            || !self.amateur.search_query.city.trim().is_empty()
            || !self.amateur.search_query.state.trim().is_empty()
            || !self.amateur.search_query.zip.trim().is_empty()
            || !self.amateur.search_query.node.trim().is_empty();

        window_layout::fit_to_contents(
            egui::Window::new("Search")
                .open(&mut open)
                .default_width(430.0)
                .min_width(340.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| window_layout::scrolling_body(ui, |ui| {
                ui.label("Search nodes, locations, and the cached FCC amateur database.");
                ui.add_space(4.0);

                // Group 1: Location
                ui.group(|ui| {
                    ui.strong("Location");
                    egui::Grid::new("location_search_grid")
                        .num_columns(2)
                        .spacing([10.0, 4.0])
                        .show(ui, |ui| {
                            ui.label("Callsign:");
                            let response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.callsign)
                                        .hint_text("e.g. K7WIL or K7*"),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "Filter by FCC callsign or prefix (e.g. K7WIL or K7*)."
                                });
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            if self.amateur.focus_search && !latlon_active {
                                response.request_focus();
                                self.amateur.focus_search = false;
                            }
                            ui.end_row();

                            ui.label("Name:");
                            let response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.name)
                                        .hint_text("e.g. Will"),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "Filter by amateur licensee name."
                                });
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();

                            ui.label("Address:");
                            let address_response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.address)
                                        .hint_text("e.g. 555 233RD AVE CityName, WA 95558"),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "Street address. Pasting full address auto-parses street, city, state, and zip."
                                });
                            if address_response.changed()
                                && let Some(parsed) = crate::amateur::parse_full_address(&self.amateur.search_query.address)
                            {
                                self.amateur.search_query.address = parsed.street;
                                self.amateur.search_query.city = parsed.city;
                                self.amateur.search_query.state = parsed.state;
                                self.amateur.search_query.zip = parsed.zip;
                            }
                            if address_response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();

                            ui.label("City:");
                            let response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.city),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "Filter by city name."
                                });
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();

                            ui.label("State:");
                            let response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.state)
                                        .hint_text("e.g. WA"),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "2-letter state postal abbreviation (e.g. WA)."
                                });
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();

                            ui.label("ZIP Code:");
                            let response = ui
                                .add_enabled(
                                    !latlon_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.zip),
                                )
                                .on_hover_text(if latlon_active {
                                    LATLON_DISABLED_TOOLTIP
                                } else {
                                    "5-digit postal ZIP code."
                                });
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();

                            ui.label("Lat/Long:");
                            let response = ui
                                .add_enabled(
                                    !other_active,
                                    egui::TextEdit::singleline(&mut self.amateur.search_query.latlon)
                                        .hint_text("e.g. 47.6, -122.3"),
                                )
                                .on_hover_text(if other_active {
                                    OTHER_DISABLED_TOOLTIP
                                } else {
                                    "Map coordinates in decimal degrees (e.g. 47.6, -122.3)."
                                });
                            if self.amateur.focus_search && !other_active {
                                response.request_focus();
                                self.amateur.focus_search = false;
                            }
                            if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                search_requested = true;
                            }
                            ui.end_row();
                        });
                });

                ui.add_space(4.0);

                // Group 2: Node
                ui.group(|ui| {
                    ui.strong("Node");
                    ui.horizontal(|ui| {
                        ui.label("Node:");
                        let response = ui
                            .add_enabled(
                                !latlon_active,
                                egui::TextEdit::singleline(&mut self.amateur.search_query.node)
                                    .hint_text("Node name or shortname"),
                            )
                            .on_hover_text(if latlon_active {
                                LATLON_DISABLED_TOOLTIP
                            } else {
                                "Search network nodes by name or shortname. Autocomplete suggestions will appear below."
                            });
                        if response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                            search_requested = true;
                        }
                    });

                    // Autocomplete suggestions for Node search
                    let node_term = self.amateur.search_query.node.trim();
                    if !latlon_active
                        && let Some(suggestions) = self.amateur.node_search.matching(network_stamp, node_term)
                        && !suggestions.ids.is_empty()
                    {
                            ui.indent("node_autocomplete_indent", |ui| {
                                ui.small("Matching nodes:");
                                for node in suggestions.ids.iter().take(5).filter_map(|&id| self.mesh.get_node(id)) {
                                    let label = if let Some(short) = &node.shortname {
                                        format!("📍 {} ({})", node.name, short)
                                    } else {
                                        format!("📍 {}", node.name)
                                    };
                                    if ui
                                        .button(label)
                                        .on_hover_text("Select and jump to this node immediately.")
                                        .clicked()
                                    {
                                        self.amateur.search_query.node = node.name.clone();
                                        selected_node_jump = Some(node.clone());
                                    }
                                }
                            });
                    }
                });

                ui.add_space(8.0);
                let can_search =
                    !self.amateur.search_query.is_empty() && !search_busy;
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(can_search, egui::Button::new("Search"))
                        .on_hover_text(
                            "Search the local FCC catalog and this network's nodes. While online, a street or city \
                             search with callsign and name blank also sends the entered address fields to the Census geocoder.",
                        )
                        .on_disabled_hover_text(if search_busy {
                            "A search is already running."
                        } else {
                            "Fill in at least one field to search."
                        })
                        .clicked()
                    {
                        search_requested = true;
                    }
                    if search_busy {
                        ui.spinner();
                        ui.small("Searching…");
                    }
                });

                if let Some(error) = &self.amateur.search_error {
                    ui.colored_label(egui::Color32::from_rgb(230, 100, 80), error);
                }
                if !search_busy && matches.is_empty()
                    && self.amateur.search_error.is_none()
                    && !self.amateur.search_query.is_empty()
                {
                    ui.small("Run the search to see matches.");
                }

                const RESULTS_PER_PAGE: usize = 8;
                let page_count = matches.len().div_ceil(RESULTS_PER_PAGE);
                ui.push_id("search_results", |ui| {
                        for result in matches.chunks(RESULTS_PER_PAGE).nth(self.amateur.search_page).into_iter().flatten() {
                            ui.group(|ui| {
                                let group_response = ui
                                    .horizontal(|ui| {
                                        ui.vertical(|ui| match result {
                                            crate::amateur::SearchResult::Ham(h) => {
                                                ui.strong(&h.callsign);
                                                ui.label(format!(
                                                    "{} · {}",
                                                    h.status_label(),
                                                    h.class_label()
                                                ));
                                                if !h.entity_name.trim().is_empty() {
                                                    ui.label(&h.entity_name);
                                                }
                                                let address = h.display_address();
                                                if !address.is_empty() {
                                                    ui.small(address);
                                                }
                                            }
                                            crate::amateur::SearchResult::Location(l) => {
                                                ui.strong(&l.label);
                                                ui.label(&l.description);
                                            }
                                            crate::amateur::SearchResult::Node(n) => {
                                                ui.strong(format!("Node: {}", n.name));
                                                if let Some(short) = &n.shortname {
                                                    ui.label(format!("Shortname: {}", short));
                                                }
                                            }
                                        });
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                let can_show = match result {
                                                    crate::amateur::SearchResult::Ham(h) => {
                                                        h.lat.is_some() && h.lon.is_some()
                                                    }
                                                    _ => true,
                                                };
                                                if ui
                                                    .add_enabled(
                                                        can_show,
                                                        egui::Button::new("Show on map"),
                                                    )
                                                    .on_hover_text(if can_show {
                                                        "Center the map here."
                                                    } else {
                                                        "This address has not been geocoded yet."
                                                    })
                                                    .clicked()
                                                {
                                                    show_match = Some(result.clone());
                                                }
                                            },
                                        );
                                    })
                                    .response;

                                group_response.context_menu(|ui| {
                                    if ui.add_enabled(edit_nodes, egui::Button::new("Create Node here")).on_hover_text("Create a planning node at this result location.").on_disabled_hover_text(crate::app::ui::windows::VIEW_ONLY_NETWORK).clicked() {
                                        let (lat, lon) = match result {
                                            crate::amateur::SearchResult::Ham(h) => (h.lat, h.lon),
                                            crate::amateur::SearchResult::Location(l) => {
                                                (Some(l.lat), Some(l.lon))
                                            }
                                            crate::amateur::SearchResult::Node(n) => {
                                                (Some(n.lat), Some(n.lon))
                                            }
                                        };
                                        if let (Some(lat), Some(lon)) = (lat, lon) {
                                            let name = match result {
                                                crate::amateur::SearchResult::Ham(h) => {
                                                    h.callsign.clone()
                                                }
                                                crate::amateur::SearchResult::Location(l) => {
                                                    l.label.clone()
                                                }
                                                crate::amateur::SearchResult::Node(n) => {
                                                    format!("{}_copy", n.name)
                                                }
                                            };
                                            let id = crate::graph::models::deterministic_id(
                                                &format!("{}_{:.4}_{:.4}", name, lat, lon),
                                            );
                                            let node = crate::graph::models::NodeProfile {
                                                id,
                                                name,
                                                shortname: None,
                                                lat,
                                                lon,
                                                coverage_range_m: None,
                                                coverage_resolution_m: self
                                                    .coverage_hex_resolution_m,
                                                coverage_angular_resolution_deg: self
                                                    .coverage_angular_resolution_deg,
                                                ..Default::default()
                                            };
                                            add_node_from_search = Some(node);
                                            ui.close();
                                        }
                                    }
                                });
                            });
                        }
                    });
                if page_count > 1 {
                    ui.horizontal(|ui| {
                        if ui.add_enabled(self.amateur.search_page > 0, egui::Button::new("Previous results"))
                            .on_hover_text("Show the previous page of matching sites and locations.").clicked()
                        {
                            self.amateur.search_page -= 1;
                        }
                        ui.label(format!("Page {} of {page_count}", self.amateur.search_page + 1));
                        if ui.add_enabled(self.amateur.search_page + 1 < page_count, egui::Button::new("Next results"))
                            .on_hover_text("Show the next page of matching sites and locations.").clicked()
                        {
                            self.amateur.search_page += 1;
                        }
                    });
                }
            }));
        self.amateur.show_search_window = open;

        if let Some(mut node) = add_node_from_search
            && self.can_edit_shared_nodes()
        {
            let id = if self.is_online_network() {
                self.allocate_node_id_for_edit()
            } else {
                Some(node.id)
            };
            if let Some(id) = id {
                node.id = id;
                self.mesh.add_node(node.clone());
                self.push_command(crate::app::NetworkCommand::NodeAdded(node));
                self.save_network();
                self.trigger_recalculation(ui.ctx(), Some(id));
            }
        }

        if open {
            let network_stamp = (
                self.network_document.epoch,
                self.network_document.authored_revision(),
            );
            let node_term = self.amateur.search_query.node.trim();
            self.amateur
                .node_search
                .update(ui.ctx(), &self.mesh, network_stamp, node_term);
            if search_requested && !search_busy && !self.amateur.search_query.is_empty() {
                self.amateur.search_network_stamp =
                    (!node_term.is_empty()).then_some(network_stamp);
                self.amateur.search_submission = Some(self.amateur.search_query.clone());
                self.amateur.clear_search_matches();
            }
            if !self.amateur.search_in_flight
                && let Some(query) = self.amateur.search_submission.clone()
            {
                let term = query.node.trim();
                let matches = self
                    .amateur
                    .node_search
                    .matching(network_stamp, term)
                    .cloned();
                if query != self.amateur.search_query {
                    self.amateur.search_submission = None;
                } else if term.is_empty() || matches.is_some() {
                    if selected_node_jump.is_none() {
                        selected_node_jump = matches
                            .as_ref()
                            .and_then(|matches| matches.exact)
                            .and_then(|id| self.mesh.get_node(id))
                            .cloned();
                    }
                    let nodes = matches.map(|matches| (matches, self.mesh.node_list_source()));
                    self.amateur.spawn_search(query, nodes, ui.ctx().clone());
                }
            }
        }

        if let Some(node) = selected_node_jump {
            self.selected_nodes.clear();
            self.selected_nodes.insert(node.id);
            self.map_manager
                .memory
                .center_at(walkers::Position::new(node.lon, node.lat));
            let _ = self.map_manager.memory.set_zoom(15.0);
            self.save_map_settings();
            ui.ctx().request_repaint();
        }

        // A search that resolved to exactly one match jumps straight to it, the
        // same as it did when the query ran inline.
        if std::mem::take(&mut self.amateur.search_just_completed)
            && self.amateur.search_matches.len() == 1
        {
            show_match = Some(self.amateur.search_matches[0].clone());
        }

        if let Some(result) = show_match {
            match result {
                crate::amateur::SearchResult::Ham(ham) => {
                    if let Some(license) = ham.as_geocoded_license() {
                        match license.status.as_str() {
                            "A" => self.amateur.filter.active = true,
                            "E" => self.amateur.filter.expired = true,
                            "C" => self.amateur.filter.canceled = true,
                            "T" => self.amateur.filter.terminated = true,
                            _ => {}
                        }
                        match license.operator_class.as_str() {
                            "T" => self.amateur.filter.technician = true,
                            "G" => self.amateur.filter.general = true,
                            "E" => self.amateur.filter.extra = true,
                            "A" => self.amateur.filter.advanced = true,
                            "N" => self.amateur.filter.novice = true,
                            "P" => self.amateur.filter.technician_plus = true,
                            "" => self.amateur.filter.no_class = true,
                            _ => {}
                        }
                        self.amateur.filter.recently_licensed_only = false;
                        self.amateur.show_overlay = true;
                        self.amateur.selected.clear();
                        self.amateur
                            .selected
                            .insert(license.uls_id, license.clone());
                        self.amateur.candidate_links.clear();
                        self.amateur.filters_changed();
                        self.map_manager
                            .memory
                            .center_at(walkers::Position::new(license.lon, license.lat));
                        let _ = self.map_manager.memory.set_zoom(15.0);
                        self.save_map_settings();
                        ui.ctx().request_repaint();
                    }
                }
                crate::amateur::SearchResult::Location(loc) => {
                    self.map_manager
                        .memory
                        .center_at(walkers::Position::new(loc.lon, loc.lat));
                    if let Some(zoom) = loc.zoom {
                        let _ = self.map_manager.memory.set_zoom(zoom);
                    } else {
                        let _ = self.map_manager.memory.set_zoom(15.0);
                    }
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }
                crate::amateur::SearchResult::Node(node) => {
                    // Centering alone leaves the user hunting for which pin they
                    // just searched for, so select it as well.
                    if self.mesh.get_node(node.id).is_some() {
                        self.selected_nodes.clear();
                        self.selected_nodes.insert(node.id);
                    }
                    self.map_manager
                        .memory
                        .center_at(walkers::Position::new(node.lon, node.lat));
                    let _ = self.map_manager.memory.set_zoom(15.0);
                    self.save_map_settings();
                    ui.ctx().request_repaint();
                }
            }
        }
    }

    /// Confirmation dialog for a slow candidate-link analysis; records approval or dismissal
    /// against the analysis key so changing the selection asks again.
    fn show_ham_analysis_warning(&mut self, ui: &mut egui::Ui) {
        let Some(warning) = self.amateur.analysis_warning.clone() else {
            return;
        };
        let mut approve = false;
        let mut dismiss = false;
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("Ham link calculation may take a while")
                .open(&mut open)
                .collapsible(false)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .default_width(440.0),
            ui.ctx(),
        )
            .show(ui.ctx(), |ui| {
                window_layout::scrolling_body_with_footer(ui, |ui| {
                ui.label(format!(
                    "{} selected amateur licenses at {} unique locations produce {} link pairs.",
                    warning.selected_count, warning.location_count, warning.pair_count
                ));
                ui.label(format!(
                    "Estimated time: {}.",
                    format_analysis_duration(warning.expected_seconds)
                ));
                ui.small(
                    "This uses full CPU ITM, terrain, and land-cover data. Missing map data may make the first run take longer.",
                );
                }, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui
                        .button("Calculate links")
                        .on_hover_text("Proceed with calculating the links for these selections.")
                        .clicked()
                    {
                        approve = true;
                    }
                    if ui
                        .button("Not now")
                        .on_hover_text("Close this warning without calculating links.")
                        .clicked()
                    {
                        dismiss = true;
                    }
                });
                });
            });
        if approve {
            self.amateur.approved_analysis_key = warning.key;
            self.amateur.analysis_warning = None;
        } else if dismiss || !open {
            self.amateur.dismissed_analysis_key = warning.key;
            self.amateur.analysis_warning = None;
        }
    }

    fn show_amateur_group_window(&mut self, ui: &mut egui::Ui) {
        let Some(group_snapshot) = self.amateur.group.clone() else {
            return;
        };
        let mut open = true;
        window_layout::fit_to_contents(
            egui::Window::new("FCC licenses at this map location")
                .open(&mut open)
                .default_width(430.0)
                .min_width(340.0),
            ui.ctx(),
        )
        .show(ui.ctx(), |ui| {
            window_layout::scrolling_body(ui, |ui| {
                if group_snapshot.is_empty() {
                    ui.spinner();
                    ui.label("Loading licenses…");
                    return;
                }
                ui.label(format!(
                    "{} licenses are represented by this marker.",
                    group_snapshot.len()
                ));
                if group_snapshot
                    .iter()
                    .any(|license| license.location_quality.contains("centroid"))
                {
                    ui.colored_label(
                        egui::Color32::from_rgb(225, 170, 70),
                        "One or more addresses use a ZIP-centroid fallback.",
                    );
                }
                ui.horizontal(|ui| {
                    if ui
                        .button("Select all")
                        .on_hover_text("Select all amateur licenses in this group.")
                        .clicked()
                    {
                        for license in &group_snapshot {
                            self.amateur
                                .selected
                                .insert(license.uls_id, license.clone());
                        }
                    }
                    if ui
                        .button("Clear these")
                        .on_hover_text("Deselect all amateur licenses in this group.")
                        .clicked()
                    {
                        for license in &group_snapshot {
                            self.amateur.selected.remove(&license.uls_id);
                        }
                    }
                });
                ui.separator();
                ui.scope(|ui| {
                    for license in &group_snapshot {
                        let mut selected = self.amateur.selected.contains_key(&license.uls_id);
                        ui.horizontal(|ui| {
                            if ui
                                .checkbox(&mut selected, "")
                                .on_hover_text("Include this license in the current selection.")
                                .changed()
                            {
                                if selected {
                                    self.amateur
                                        .selected
                                        .insert(license.uls_id, license.clone());
                                } else {
                                    self.amateur.selected.remove(&license.uls_id);
                                }
                            }
                            ui.vertical(|ui| {
                                ui.strong(&license.callsign);
                                ui.label(format!(
                                    "{} · {} · first recorded {}",
                                    license.status_label(),
                                    license.class_label(),
                                    license.first_seen_date.as_deref().unwrap_or("unknown")
                                ));
                                ui.small(format!(
                                    "Current grant {} · expires {}",
                                    license.grant_date.as_deref().unwrap_or("unknown"),
                                    license.expired_date.as_deref().unwrap_or("unknown")
                                ));
                                ui.small(format!(
                                    "{} · {}",
                                    license.entity_name,
                                    license.display_address()
                                ));
                            });
                        });
                        ui.separator();
                    }
                });
            })
        });
        if !open {
            self.amateur.group = None;
        }
    }

    /// Adds a node per selected license, skipping ones already created (ids derive from the ULS id).
    fn create_nodes_from_selected_hams(&mut self, ctx: &egui::Context) {
        if self.is_online_network() {
            return;
        }
        let selected: Vec<_> = self.amateur.selected.values().cloned().collect();
        let system_id = self.amateur.selected_system_id.clone();
        let mut added = Vec::new();
        for ham in selected {
            let id = crate::graph::models::deterministic_id(&format!("fcc:{}", ham.uls_id));
            if self.mesh.get_node(id).is_some() {
                continue;
            }
            let node = NodeProfile {
                id,
                name: ham.callsign.clone(),
                shortname: Some(ham.callsign.clone()),
                lat: ham.lat,
                lon: ham.lon,
                enabled: true,
                hidden: false,
                system_id: system_id.clone(),
                tx_power_dbm: None,
                rx_sensitivity_dbm: None,
                antenna_gain_dbi: None,
                antenna_height_agl: None,
                system_loss_db: None,
                antenna_azimuth_deg: Some(0.0),
                antenna_elevation_deg: 0.0,
                coverage_range_m: Some(self.coverage_range_m),
                coverage_resolution_m: self.coverage_hex_resolution_m,
                coverage_angular_resolution_deg: self.coverage_angular_resolution_deg,
                ..NodeProfile::default()
            };
            self.mesh.add_node(node.clone());
            self.selected_nodes.insert(id);
            added.push(node);
        }
        if !added.is_empty() {
            // One entry for the whole selection: the user picked a set of
            // licences, not a node at a time.
            self.flush_system_selection_edits();
            let mut commands = Vec::new();
            if let Some(system_id) = system_id.as_deref()
                && let Some(command) = self.materialize_system_command(system_id)
            {
                commands.push(command);
            }
            commands.push(NetworkCommand::MultipleNodesAdded(added));
            self.push_command(if commands.len() == 1 {
                commands.pop().unwrap()
            } else {
                NetworkCommand::Compound(commands)
            });
            self.save_network();
            self.trigger_recalculation(ctx, None);
        }
    }

    /// One synthetic coverage node per distinct selected location, using the chosen RF system
    /// (or the default system if it no longer exists). These are not added to the network.
    pub(crate) fn selected_ham_coverage_nodes(&self) -> Vec<ResolvedNodeProfile> {
        let system = self
            .amateur
            .selected_system_id
            .as_ref()
            .and_then(|id| self.mesh.system_for_selection(id))
            .cloned()
            .unwrap_or_default();
        group_hams_by_location(self.amateur.selected.values().cloned())
            .into_iter()
            .map(|group| {
                let ham = &group[0];
                let location_key = ham_location_key(ham.lat, ham.lon);
                NodeProfile {
                    id: crate::graph::models::deterministic_id(&format!(
                        "fcc-coverage-location:{}:{}",
                        location_key.0, location_key.1
                    )),
                    name: ham.callsign.clone(),
                    shortname: Some(ham.callsign.clone()),
                    lat: ham.lat,
                    lon: ham.lon,
                    system_id: Some(system.id.clone()),
                    coverage_range_m: Some(self.coverage_range_m),
                    coverage_resolution_m: self.coverage_hex_resolution_m,
                    coverage_angular_resolution_deg: self.coverage_angular_resolution_deg,
                    ..NodeProfile::default()
                }
                .resolve(Some(&system))
            })
            .collect()
    }

    /// Starts at most one more Site Finder scoring batch for the visible hams when the color mode
    /// is `SiteFinderScore`; otherwise cancels any scoring. Called each frame on the UI thread.
    ///
    /// The batch itself runs on a worker using a dedicated rayon pool, and its results come back as
    /// `HamEvent`s tagged with the scoring revision. Scoring is also held off while the viewport
    /// query is moving or the coverage the score filters on is still being computed.
    pub(crate) fn maybe_start_visible_ham_site_scores(
        &mut self,
        view: Option<(
            super::amateur_render::ViewKey,
            Arc<super::amateur_render::View>,
        )>,
        ctx: egui::Context,
    ) {
        if !self.amateur.show_overlay
            || self.amateur.color_mode != HamColorMode::SiteFinderScore
            || self.amateur.query_in_flight
            || self.amateur.pending_query.is_some()
            || (self.site_finder_coverage_cutoff().is_some() && self.is_calculating_coverage)
        {
            self.amateur.cancel_site_score_request();
            return;
        }

        let reads_land_cover = super::amateur_render::score_reads_land_cover(
            self.site_finder_use_land_cover,
            self.site_finder_sample_mode,
        );
        let context = super::amateur_render::ScoreContext::new(
            [
                self.coverage_range_m.to_bits(),
                self.mesh.frequency_mhz.to_bits(),
                self.mesh.config.snr_color_good.to_bits(),
                self.mesh.config.snr_color_fair.to_bits(),
                self.mesh.config.snr_color_marginal.to_bits(),
                self.site_finder_resolution_m.to_bits(),
                self.network_document.epoch,
                u64::from(self.site_finder_use_land_cover),
            ],
            self.site_finder_coverage_cutoff().map(|cutoff| {
                (
                    cutoff.to_bits(),
                    self.coverage_filter_points.len(),
                    self.coverage_filter_revision,
                    self.coverage_hex_resolution_m.to_bits(),
                )
            }),
            &self.terrain_manager,
            reads_land_cover
                .then_some((&self.land_cover_manager, self.amateur.land_cover_revision)),
            self.site_finder_sample_mode,
        );
        // The terrain configuration revision is odd while settings are being swapped in, so
        // a snapshot taken now could mix old and new sampling. Retry shortly.
        if !context.terrain_revision.is_multiple_of(2) {
            self.amateur.cancel_site_score_request();
            ctx.request_repaint_after(Duration::from_millis(25));
            return;
        }
        self.amateur.prepare_site_score_request(context, view);

        let Some((revision, batch)) = self.amateur.begin_site_score_batch() else {
            return;
        };

        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let source_terrain = terrain.clone();
        let source_land_cover = reads_land_cover.then(|| land_cover.clone());
        let mut land_cover_config = self.land_cover_config.clone();
        land_cover_config.enabled = true;
        let use_land_cover = self.site_finder_use_land_cover;
        let sample_mode = self.site_finder_sample_mode;
        let score_resolution_m = self.site_finder_resolution_m;
        let gpu = self.gpu_engine.clone();
        let range_m = self.coverage_range_m;
        let frequency_mhz = self.mesh.frequency_mhz;
        let snr_good = self.mesh.config.snr_color_good;
        let snr_fair = self.mesh.config.snr_color_fair;
        let snr_marginal = self.mesh.config.snr_color_marginal;
        let tx = self.amateur.event_tx.clone();
        let generation = self.amateur.site_score_generation.clone();
        // Only clones the (potentially very large) coverage snapshot when the
        // filter will consume it. Holding an Arc clone forces Arc::make_mut in
        // the streaming coverage receiver to copy the entire accumulated point
        // set for every chunk, so the scan worker drops it after binning.
        let existing_coverage = self.site_finder_existing_coverage();
        let batch_locations = batch
            .iter()
            .map(|(lat, lon)| (lat.to_bits(), lon.to_bits()))
            .collect::<Vec<_>>();
        let batch_bounds = batch.iter().fold(
            (
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |(min_lon, min_lat, max_lon, max_lat), (lat, lon)| {
                (
                    min_lon.min(*lon),
                    min_lat.min(*lat),
                    max_lon.max(*lon),
                    max_lat.max(*lat),
                )
            },
        );
        std::thread::spawn(move || {
            let (site_tx, site_rx) = std::sync::mpsc::channel();
            crate::engine::site_finder::run_site_finder(
                batch_bounds,
                Some(batch),
                score_resolution_m,
                range_m,
                frequency_mhz,
                snr_good,
                snr_fair,
                snr_marginal,
                terrain,
                gpu,
                site_tx,
                generation.clone(),
                revision,
                existing_coverage,
                land_cover,
                land_cover_config,
                use_land_cover,
                sample_mode,
                None,
                None,
                crate::engine::site_finder::DEFAULT_WATER_WEIGHT,
                crate::engine::site_finder::DEFAULT_COASTLINE_ATTENUATION,
                crate::engine::site_finder::DEFAULT_COASTLINE_FALLOFF_M,
                crate::app::repaint_wake(&ctx),
                ham_site_score_pool(),
                Default::default(),
                crate::engine::propagation::settings(),
                None,
                None,
            );

            let mut completed = None;
            while let Ok(update) = site_rx.recv() {
                if update.is_finished {
                    completed = Some(update.results);
                    break;
                }
            }
            let failed = completed.is_none();
            if generation.load(Ordering::Acquire) == revision {
                let _ = tx.send(HamEvent::SiteScoreData {
                    revision,
                    data: super::amateur_render::ScoreDataRevision::capture(
                        &source_terrain,
                        source_land_cover.as_deref(),
                    ),
                });
                for result in completed.into_iter().flatten() {
                    let _ = tx.send(HamEvent::SiteScore {
                        revision,
                        location: (result.lat.to_bits(), result.lon.to_bits()),
                        score: crate::engine::site_finder::SiteScoreBreakdown {
                            score: result.score,
                            count_good: result.count_good as i32,
                            count_fair: result.count_fair as i32,
                            count_marg: result.count_marg as i32,
                            count_none: result.count_none as i32,
                            ..Default::default()
                        },
                    });
                }
            }
            let _ = tx.send(HamEvent::SiteScoreBatchFinished {
                revision,
                locations: batch_locations,
                failed: failed && generation.load(Ordering::Acquire) == revision,
            });
            ctx.request_repaint();
        });
    }

    /// Starts the candidate-link analysis for the selected hams once the selection has settled,
    /// any slow-run warning is approved, and two or more distinct locations exist.
    ///
    /// Every unordered pair of locations is evaluated on one worker thread, with progress and a
    /// cancellation check per pair. Only pairs that clear the SNR threshold in at least one
    /// direction are kept.
    pub(crate) fn maybe_start_selected_ham_link_analysis(&mut self, ctx: egui::Context) {
        if self.performance.is_running() {
            return;
        }
        let mut ids = self.amateur.selected.keys().copied().collect::<Vec<_>>();
        ids.sort_unstable();
        let analysis_key = format!(
            "{ids:?}|{:?}|{:.3}|{:.3}|{}|{:?}",
            self.amateur.selected_system_id,
            self.mesh.frequency_mhz,
            self.global_snr_threshold,
            land_cover_analysis_key(&self.land_cover_config),
            crate::engine::propagation::active_model().coverage_model(),
        );
        self.amateur.observe_analysis_key(analysis_key);
        if !self.amateur.analysis_ready() {
            return;
        }
        if self.amateur.slow_analysis_needs_confirmation() {
            return;
        }
        let grouped = group_hams_by_location(self.amateur.selected.values().cloned());
        if grouped.len() < 2 {
            return;
        }
        let system = self
            .amateur
            .selected_system_id
            .as_ref()
            .and_then(|id| self.mesh.system_for_selection(id))
            .cloned()
            .unwrap_or_default();
        let nodes: Vec<_> = grouped
            .iter()
            .map(|group| {
                let ham = &group[0];
                let location_key = ham_location_key(ham.lat, ham.lon);
                let name = if group.len() == 1 {
                    ham.callsign.clone()
                } else {
                    format!("{} +{} co-located", ham.callsign, group.len() - 1)
                };
                NodeProfile {
                    id: crate::graph::models::deterministic_id(&format!(
                        "fcc-location:{}:{}",
                        location_key.0, location_key.1
                    )),
                    name: name.clone(),
                    shortname: Some(name),
                    lat: ham.lat,
                    lon: ham.lon,
                    system_id: Some(system.id.clone()),
                    ..NodeProfile::default()
                }
                .resolve(Some(&system))
            })
            .collect();
        let (_, revision) = self.amateur.begin_analysis();
        self.calculations_stopped = false;
        let propagation_label = crate::engine::propagation::active_model()
            .coverage_model()
            .label();
        let model_label = if self.land_cover_config.enabled {
            format!("{propagation_label} + land cover")
        } else {
            format!("{propagation_label} (land cover disabled)")
        };
        self.amateur.operation_message = format!(
            "Evaluating {} candidate pairs with {model_label}",
            nodes.len() * (nodes.len() - 1) / 2,
        );
        self.amateur.candidate_links.clear();

        let terrain = self.terrain_manager.clone();
        let land_cover = self.land_cover_manager.clone();
        let land_cover_config = self.land_cover_config.clone();
        let frequency = self.mesh.frequency_mhz;
        let threshold = self.global_snr_threshold;
        let tx = self.amateur.event_tx.clone();
        let generation = self.amateur.analysis_generation.clone();
        let download_cancel = self.amateur.analysis_download_cancel.clone();
        let active_workers = self.amateur.candidate_link_workers.clone();
        active_workers.fetch_add(1, Ordering::Release);
        let wake = ctx.clone();
        let run = move || {
            let started = Instant::now();
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::PropagationCalculation,
            );
            let total = nodes.len() * (nodes.len() - 1) / 2;
            let mut completed = 0usize;
            let mut last_progress = started;
            let mut viable = Vec::new();
            let propagation = HamPropagationContext {
                terrain: &terrain,
                land_cover: &land_cover,
                land_cover_config: &land_cover_config,
                frequency_mhz: frequency,
                generation: &generation,
                revision,
            };
            for i in 0..nodes.len() {
                for j in (i + 1)..nodes.len() {
                    if !propagation.is_current() {
                        return;
                    }
                    let a = &nodes[i];
                    let b = &nodes[j];
                    let distance =
                        crate::engine::terrain::haversine_distance_m(a.lat, a.lon, b.lat, b.lon);
                    let distance_km = (distance / 1000.0).max(0.001);
                    // Free-space loss (dB) for MHz and km. It is a lower bound on path loss, so
                    // a pair that fails even this ceiling skips the expensive terrain model.
                    let free_space = 32.44 + 20.0 * frequency.log10() + 20.0 * distance_km.log10();
                    let forward_ceiling = a.eirp() - free_space + b.antenna_gain_dbi
                        - b.system_loss_db
                        - b.rx_sensitivity_dbm;
                    let reverse_ceiling = b.eirp() - free_space + a.antenna_gain_dbi
                        - a.system_loss_db
                        - a.rx_sensitivity_dbm;
                    if forward_ceiling >= threshold || reverse_ceiling >= threshold {
                        let path_loss =
                            safe_ham_path_loss(&propagation, a, b, distance, free_space);
                        if !propagation.is_current() {
                            return;
                        }
                        let forward = a.eirp() - path_loss + b.antenna_gain_dbi
                            - b.system_loss_db
                            - b.rx_sensitivity_dbm;
                        let reverse = b.eirp() - path_loss + a.antenna_gain_dbi
                            - a.system_loss_db
                            - a.rx_sensitivity_dbm;
                        if forward >= threshold || reverse >= threshold {
                            viable.push(HamCandidateLink {
                                source_callsign: a.name.clone(),
                                target_callsign: b.name.clone(),
                                source_lat: a.lat,
                                source_lon: a.lon,
                                target_lat: b.lat,
                                target_lon: b.lon,
                                distance_m: distance,
                                snr_forward: forward,
                                snr_reverse: reverse,
                            });
                        }
                    }
                    completed += 1;
                    // Fast free-space rejections can outpace the UI's event drain.
                    if last_progress.elapsed() >= Duration::from_millis(100) {
                        if tx
                            .send(HamEvent::CandidateLinkProgress {
                                revision,
                                completed,
                                total,
                            })
                            .is_err()
                        {
                            return;
                        }
                        last_progress = Instant::now();
                        ctx.request_repaint();
                    }
                }
            }
            if !propagation.is_current() {
                return;
            }
            let _ = tx.send(HamEvent::CandidateLinks {
                revision,
                links: Arc::new(viable),
                elapsed_seconds: started.elapsed().as_secs_f64(),
                pair_count: total,
            });
            ctx.request_repaint();
        };
        std::thread::spawn(move || {
            struct Finished(Arc<AtomicUsize>, egui::Context);
            impl Drop for Finished {
                fn drop(&mut self) {
                    self.0.fetch_sub(1, Ordering::Release);
                    self.1.request_repaint();
                }
            }
            let _finished = Finished(active_workers, wake);
            crate::engine::download_tracker::with_task_cancellation(download_cancel, run);
        });
    }
}

/// Shared read-only inputs for evaluating candidate-link path loss on the worker thread.
struct HamPropagationContext<'a> {
    terrain: &'a crate::engine::terrain::TerrainManager,
    land_cover: &'a crate::engine::landcover::LandCoverManager,
    land_cover_config: &'a crate::engine::landcover::LandCoverConfig,
    frequency_mhz: f64,
    generation: &'a AtomicU64,
    revision: u64,
}

impl HamPropagationContext<'_> {
    fn is_current(&self) -> bool {
        self.generation.load(Ordering::Acquire) == self.revision
    }
}

/// Path loss in dB between two ham locations, or `f64::NAN` when the active P.1812 model cannot
/// evaluate the pair.
///
/// Degenerate pairs (co-located, unsupported frequency, bad terrain samples or heights) fall back
/// to `free_space_loss` for the other models. P.1812 gets NaN instead so a fake free-space result
/// is never presented as a P.1812 prediction. Runs terrain and land-cover reads, so worker-only.
fn safe_ham_path_loss(
    context: &HamPropagationContext<'_>,
    a: &ResolvedNodeProfile,
    b: &ResolvedNodeProfile,
    distance_m: f64,
    free_space_loss: f64,
) -> f64 {
    // Co-located licenses are common at clubs and PO boxes. ITM requires a
    // positive sample interval, so those pairs use the one-meter FSPL already
    // calculated above rather than crossing the C++ boundary with step_m=0.
    if ham_link_requires_free_space(distance_m, context.frequency_mhz) {
        if crate::engine::propagation::active_model()
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
        {
            return f64::NAN;
        }
        return free_space_loss;
    }
    // About one sample per 30 m (roughly the terrain resolution), bounded so short paths still
    // resolve and very long ones stay cheap.
    let points = ((distance_m / 30.0).ceil() as usize).clamp(10, 600);
    let elevation = context.terrain.generate_profile(
        a.lat,
        a.lon,
        b.lat,
        b.lon,
        points,
        Some(context.generation),
        context.revision,
    );
    if !context.is_current() {
        return f64::NAN;
    }
    let step_m = distance_m / elevation.len().saturating_sub(1).max(1) as f64;
    if elevation.len() < 2
        || !step_m.is_finite()
        || step_m <= 0.0
        || elevation.iter().any(|value| !value.is_finite())
        || !a.antenna_height_agl.is_finite()
        || !b.antenna_height_agl.is_finite()
    {
        if crate::engine::propagation::active_model()
            == crate::engine::propagation::PropagationModel::ItuRP1812Complete
        {
            return f64::NAN;
        }
        return free_space_loss;
    }

    let mut tx_clutter = 0.0;
    let mut rx_clutter = 0.0;
    let mut clutter_profile: Vec<f64> = Vec::new();
    let mut class_profile: Vec<u8> = Vec::new();
    let tx_class;
    let rx_class;
    if context.land_cover_config.enabled {
        ensure_ham_land_cover_path(context, a, b, elevation.len());
        if !context.is_current() {
            return f64::NAN;
        }
        let classes = context.land_cover.generate_class_profile(
            a.lat,
            a.lon,
            b.lat,
            b.lon,
            elevation.len(),
            Some(context.generation),
            context.revision,
        );
        if classes.len() == elevation.len() {
            tx_class = classes.first().copied().unwrap_or(0);
            rx_class = classes.last().copied().unwrap_or(0);
            tx_clutter = context.land_cover_config.clutter_height(tx_class);
            rx_clutter = context.land_cover_config.clutter_height(rx_class);
            // Bare earth stays bare; the clutter layer is charged as traversal
            // loss instead of being diffracted over.
            clutter_profile = classes
                .iter()
                .map(|class| context.land_cover_config.clutter_height(*class))
                .collect();
            class_profile = classes;
        }
    }

    let tx_h = a.height_agl_over(tx_clutter);
    let rx_h = b.height_agl_over(rx_clutter);
    if !context.land_cover_config.enabled {
        clutter_profile = vec![0.0; elevation.len()];
    }
    let result = crate::engine::propagation::calculate_path_loss_with_terminal_clutter(
        context.frequency_mhz,
        tx_h,
        rx_h,
        step_m,
        &elevation,
        crate::engine::propagation::TerminalContext {
            receiver_at_start: false,
            endpoints: Some([(a.lat, a.lon), (b.lat, b.lon)]),
            clutter_profile: if crate::engine::propagation::active_model()
                == crate::engine::propagation::PropagationModel::ItuRP1812Complete
                && context.land_cover_config.enabled
                && class_profile.contains(&0)
            {
                None
            } else {
                Some(&clutter_profile)
            },
            tx_height_agl_m: tx_h,
            rx_height_agl_m: rx_h,
            tx_clutter_m: tx_clutter,
            rx_clutter_m: rx_clutter,
        },
    )
    .path_loss_db;
    if result.is_finite() {
        let mut full_loss = result;
        if crate::engine::propagation::uses_legacy_clutter_penalty() {
            full_loss += crate::engine::itm_dsm::clutter_excess_db(
                result,
                &elevation,
                &clutter_profile,
                &class_profile,
                // No LiDAR is prepared on this path, so there is no measured
                // density and every step keeps the one its class implies.
                crate::engine::itm_dsm::CanopyDensity::UNMEASURED,
                tx_h,
                rx_h,
                step_m,
                context.frequency_mhz,
                context.land_cover_config,
            );
        }
        full_loss
    } else if crate::engine::propagation::active_model()
        == crate::engine::propagation::PropagationModel::ItuRP1812Complete
    {
        f64::NAN
    } else {
        free_space_loss
    }
}

/// Loads every land-cover tile a straight path crosses so the class profile has no gaps.
fn ensure_ham_land_cover_path(
    context: &HamPropagationContext<'_>,
    a: &ResolvedNodeProfile,
    b: &ResolvedNodeProfile,
    points: usize,
) {
    // Class-profile generation only reads loaded tiles. Load every 1-degree
    // tile crossed by this path first so missing NLCD data cannot silently
    // become zero clutter in a ham candidate calculation.
    let mut seen_tiles = std::collections::HashSet::new();
    for index in 0..points {
        if !context.is_current() {
            return;
        }
        let ratio = index as f64 / points.saturating_sub(1).max(1) as f64;
        let lat = a.lat + (b.lat - a.lat) * ratio;
        let lon = a.lon + (b.lon - a.lon) * ratio;
        if seen_tiles.insert((lat.floor() as i32, lon.floor() as i32)) {
            let _ = context.land_cover.fetch_tile_for_point(lat, lon);
        }
    }
}

/// True when ITM cannot be run: nearly co-located endpoints (under 1 m) or a frequency outside
/// ITM's 20 MHz to 20 GHz validity range.
fn ham_link_requires_free_space(distance_m: f64, frequency_mhz: f64) -> bool {
    distance_m < 1.0 || !(20.0..=20_000.0).contains(&frequency_mhz)
}

/// Fixed-point (1e-6 degree) key identifying one physical location in sets and maps.
fn ham_location_key(lat: f64, lon: f64) -> (i64, i64) {
    // Census matches and ZIP fallbacks reuse exact coordinates. Quantizing to
    // roughly ten centimeters also absorbs harmless floating-point roundoff
    // when the same cached location is read through different queries.
    (
        (lat * 1_000_000.0).round() as i64,
        (lon * 1_000_000.0).round() as i64,
    )
}

/// Groups licenses sharing a location (see `ham_location_key`), ordered by key, each group sorted
/// by callsign so its first entry is a stable representative.
fn group_hams_by_location(licenses: impl IntoIterator<Item = HamLicense>) -> Vec<Vec<HamLicense>> {
    let mut groups = std::collections::BTreeMap::<(i64, i64), Vec<HamLicense>>::new();
    for license in licenses {
        groups
            .entry(ham_location_key(license.lat, license.lon))
            .or_default()
            .push(license);
    }
    groups
        .into_values()
        .map(|mut group| {
            group.sort_by(|left, right| left.callsign.cmp(&right.callsign));
            group
        })
        .collect()
}

/// Stable string fingerprint of the land-cover settings that affect link results; the maps are
/// sorted because `HashMap` iteration order is arbitrary.
fn land_cover_analysis_key(config: &crate::engine::landcover::LandCoverConfig) -> String {
    let mut heights = config.clutter_heights.iter().collect::<Vec<_>>();
    heights.sort_unstable_by_key(|(class, _)| **class);
    let mut densities = config.clutter_densities.iter().collect::<Vec<_>>();
    densities.sort_unstable_by_key(|(class, _)| **class);
    format!("{}:{heights:?}:{densities:?}", config.enabled)
}

#[cfg(test)]
mod tests {
    use super::{
        AmateurUiState, HamColorMode, HamEvent, HamLicense, geo_point_in_polygon,
        group_hams_by_location, ham_link_requires_free_space, ham_viewport_query_supported,
        land_cover_analysis_key, lasso_bounds, next_site_score_batch,
    };
    use std::{
        sync::{Arc, atomic::Ordering},
        time::Duration,
    };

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
        state.nearby_margin_km = 75.0;

        state.rebind_cache(second_root.path());

        assert_eq!(
            state.database_path,
            second_root.path().join("amateur").join("amateur.sqlite")
        );
        assert!(!state.show_overlay);
        assert!(state.show_callsigns);
        assert_eq!(state.color_mode, HamColorMode::LinkCount);
        assert_eq!(state.nearby_margin_km, 75.0);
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
}

#[cfg(test)]
#[path = "amateur_ui/render_tests.rs"]
mod render_tests;
