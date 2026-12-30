use super::{AmateurUiState, HamEvent};
use crate::amateur::{HamBounds, HamFilter, HamMarker, geocode_view_supported};
use crate::engine::download_tracker::{self, DownloadControlState};
use eframe::egui;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const GEOCODING_SETTLE: Duration = Duration::from_millis(500);

pub(super) struct GeocodingView {
    edges: [i32; 4],
    filter: HamFilter,
    changed_at: Instant,
    attempted: bool,
}

pub(super) struct GeocodingJob {
    cancel: Arc<AtomicU64>,
    automatic: bool,
}

impl AmateurUiState {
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

    /// Called from the 2D overlay while a local view is drawn. Marker queries run
    /// independently so cached markers can appear while new addresses resolve.
    pub fn update_geocoding_view(&mut self, bounds: HamBounds, ctx: &egui::Context) {
        if !geocode_view_supported(bounds) {
            self.cancel_auto_geocoding();
            self.geocoding_view = None;
            return;
        }
        let edges = [bounds.west, bounds.south, bounds.east, bounds.north]
            .map(|edge| (edge * 10_000.0).round() as i32);
        if !self
            .geocoding_view
            .as_ref()
            .is_some_and(|view| view.edges == edges && view.filter == self.filter)
        {
            self.cancel_auto_geocoding();
            self.geocoding_view = Some(GeocodingView {
                edges,
                filter: self.filter.clone(),
                changed_at: Instant::now(),
                attempted: false,
            });
        }
        let view = self.geocoding_view.as_ref().unwrap();
        if !self.auto_geocode
            || view.attempted
            || self.operation.is_some()
            || self.metadata.license_count == 0
            || download_tracker::control_state() != DownloadControlState::Running
        {
            return;
        }
        if let Some(delay) = GEOCODING_SETTLE.checked_sub(view.changed_at.elapsed()) {
            ctx.request_repaint_after(delay);
        } else {
            self.start_geocoding_nearby(ctx.clone(), true);
        }
    }

    pub fn cancel_auto_geocoding(&mut self) {
        if self.geocoding_job.as_ref().is_some_and(|job| job.automatic) {
            self.cancel_geocoding();
        }
    }

    pub(super) fn cancel_geocoding(&mut self) {
        if let Some(job) = &self.geocoding_job
            && job.cancel.swap(0, Ordering::AcqRel) == 1
            && let Some(view) = &mut self.geocoding_view
        {
            view.attempted = false;
        }
    }

    pub(super) fn finish_geocoding(&mut self, error: Option<String>) {
        if let Some(job) = self.geocoding_job.take()
            && job.cancel.load(Ordering::Acquire) == 1
        {
            self.last_error = error.map(|error| format!("Geocoding: {error}"));
        }
        self.operation = None;
        self.operation_progress = 1.0;
    }

    /// Resolve the visible scope first, then prefetch its neighbors on the same worker.
    pub fn start_geocoding_nearby(&mut self, ctx: egui::Context, automatic: bool) {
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
        if let Some(view) = &mut self.geocoding_view {
            view.attempted = true;
        }
        let database = self.database_path.clone();
        let filter = self.filter.clone();
        let tx = self.event_tx.clone();
        let generation = download_tracker::cancel_all_generation();
        let cancel = Arc::new(AtomicU64::new(1));
        self.geocoding_job = Some(GeocodingJob {
            cancel: cancel.clone(),
            automatic,
        });
        std::thread::spawn(move || {
            let _trigger = crate::engine::download_tracker::set_download_trigger(
                crate::engine::download_tracker::DownloadTrigger::CensusGeocoder,
            );
            let result = download_tracker::with_task_cancellation(cancel, || {
                download_tracker::with_download_generation(generation, || {
                    crate::amateur::geocode_view_and_neighbors(
                        &database,
                        bounds,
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
                        |metadata| {
                            let _ = tx.send(HamEvent::GeocodingViewResolved(metadata));
                            ctx.request_repaint();
                        },
                    )
                })
            });
            let (metadata, error) = match result {
                Ok(metadata) => (Some(metadata), None),
                Err(error) => (
                    crate::amateur::load_metadata(&database).ok(),
                    Some(error.to_string()),
                ),
            };
            let _ = tx.send(HamEvent::GeocodingFinished { metadata, error });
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
pub(super) fn lasso_bounds(polygon: &[(f64, f64)]) -> HamBounds {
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

pub(super) fn geo_point_in_polygon(point: (f64, f64), polygon: &[(f64, f64)]) -> bool {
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
