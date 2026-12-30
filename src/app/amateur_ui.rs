//! UI-facing state and background orchestration for FCC amateur licenses.
//!
//! Database import and queries live in `crate::amateur`; this module keeps
//! viewport queries, selections, Site Finder scoring, and link analysis away
//! from the main rendering path.

use crate::amateur::{
    HamBounds, HamCallsignMatch, HamCatalogMetadata, HamFilter, HamLicense, HamMarker,
};
use eframe::egui;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::time::Instant;

mod candidate_links;
mod catalog;
mod node_search;
mod search;
mod site_scores;
mod viewport;
mod window;

pub(crate) use search::FindScope;

pub(crate) struct FindPoint {
    pub lat: f64,
    pub lon: f64,
    pub license_id: Option<i64>,
    label: String,
}

impl FindPoint {
    pub(crate) fn paint(&self, painter: &egui::Painter, pos: egui::Pos2) {
        let accent = egui::Color32::from_rgb(56, 189, 248);
        painter.circle_stroke(pos, 8.0, egui::Stroke::new(4.0, egui::Color32::BLACK));
        painter.circle_stroke(pos, 8.0, egui::Stroke::new(2.0, accent));
        painter.circle_filled(pos, 3.0, accent);
        let galley = painter.layout_no_wrap(
            self.label.clone(),
            egui::FontId::proportional(11.5),
            egui::Color32::WHITE,
        );
        let anchor = pos + egui::vec2(13.0, -galley.size().y * 0.5);
        let pill = egui::Rect::from_min_size(anchor, galley.size()).expand2(egui::vec2(5.0, 2.0));
        painter.rect_filled(
            pill,
            3.0,
            egui::Color32::from_rgba_unmultiplied(15, 23, 42, 210),
        );
        painter.galley(anchor, galley, egui::Color32::WHITE);
    }
}

pub(crate) fn license_location_summary(quality: &str) -> &'static str {
    if quality.contains("centroid") {
        "Approximate ZIP location"
    } else {
        "Approximate street location"
    }
}

#[cfg(test)]
mod render_tests;
#[cfg(test)]
mod tests;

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
    GeocodingViewResolved(HamCatalogMetadata),
    GeocodingFinished {
        metadata: Option<HamCatalogMetadata>,
        error: Option<String>,
    },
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
        reference_points: Arc<[(f64, f64)]>,
        has_network_nodes: bool,
        geocode_generation: Option<u64>,
    },
    SearchGeocoded {
        revision: u64,
        matches: Vec<HamCallsignMatch>,
        failed: bool,
    },
    ReferencePoints {
        stamp: node_search::Stamp,
        points: Arc<[(f64, f64)]>,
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
    pub auto_geocode: bool,
    pub show_window: bool,
    pub color_mode: HamColorMode,
    pub show_callsigns: bool,
    show_search_window: bool,
    pub(crate) find_scope: FindScope,
    pub find_input: String,
    pub fcc_location_filter: String,
    pub highlighted_county: Option<Arc<crate::amateur::CountyMatch>>,
    pub(crate) highlighted_find_point: Option<FindPoint>,
    focus_search: bool,
    pub search_matches: Vec<crate::amateur::SearchResult>,
    pub search_error: Option<String>,
    /// A license/location/county query is running on a worker thread. The search button stays
    /// disabled while it is, so one slow scan cannot be stacked up behind another.
    pub search_in_flight: bool,
    /// Set for the single frame after results land, so the window can jump
    /// straight to a lone match the way an inline search would have.
    pub search_just_completed: bool,
    search_allow_automatic_jump: bool,
    search_revision: u64,
    search_submission: Option<search::FindSubmission>,
    search_result_key: Option<search::FindSubmission>,
    search_result_ref_points: Arc<[(f64, f64)]>,
    search_result_has_nodes: bool,
    search_geocode_ids: Vec<i64>,
    search_geocoding: bool,
    search_geocode_failed: bool,
    search_geocode_cancel: Option<Arc<AtomicU64>>,
    search_network_stamp: Option<node_search::Stamp>,
    ref_points_stamp: Option<node_search::Stamp>,
    ref_points_in_flight: Option<node_search::Stamp>,
    ref_points_cache: Arc<[(f64, f64)]>,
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
    geocoding_view: Option<catalog::GeocodingView>,
    geocoding_job: Option<catalog::GeocodingJob>,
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
        self.cancel_find_geocoding();
        self.cancel_geocoding();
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
    fn highlight_find_point(&mut self, lat: f64, lon: f64, label: String, license_id: Option<i64>) {
        self.highlighted_find_point = Some(FindPoint {
            lat,
            lon,
            label,
            license_id,
        });
    }

    pub fn new(cache_override: Option<&Path>) -> Self {
        let database_path = crate::amateur::database_path(cache_override);
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let state = Self {
            show_overlay: true,
            auto_geocode: false,
            show_window: false,
            color_mode: HamColorMode::LicenseClass,
            show_callsigns: false,
            show_search_window: false,
            find_scope: FindScope::default(),
            find_input: String::new(),
            fcc_location_filter: String::new(),
            highlighted_county: None,
            highlighted_find_point: None,
            focus_search: false,
            search_matches: Vec::new(),
            search_error: None,
            search_in_flight: false,
            search_just_completed: false,
            search_allow_automatic_jump: false,
            search_revision: 0,
            search_submission: None,
            search_result_key: None,
            search_result_ref_points: Arc::from([]),
            search_result_has_nodes: false,
            search_geocode_ids: Vec::new(),
            search_geocoding: false,
            search_geocode_failed: false,
            search_geocode_cancel: None,
            search_network_stamp: None,
            ref_points_stamp: None,
            ref_points_in_flight: None,
            ref_points_cache: Arc::from([]),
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
            geocoding_view: None,
            geocoding_job: None,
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
        replacement.auto_geocode = self.auto_geocode;
        replacement.show_window = self.show_window;
        replacement.color_mode = self.color_mode;
        replacement.show_callsigns = self.show_callsigns;
        replacement.filter = self.filter.clone();
        replacement.selected_system_id = self.selected_system_id.clone();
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
}
