//! Frozen prepared inputs and provenance for a propagation calculation.

use super::coverage_geometry::bounds_for_rings;
use super::overlay::{GeoBounds, PreparedOverlay, SurfaceOrigin};
use super::plan::SurfacePlan;
use super::preparation::PreparationFailure;
use super::profile::TERMINAL_SEARCH_RADIUS_M;
use super::requests::Site;
use super::{ResidentGraph, SurfaceContextAdmission, memory};
use crate::engine::lidar::report::PreparationReport;
use crate::engine::lidar::{SurfaceError, geometry, surface as surface_extract};
use crate::engine::propagation::GroundPolicy;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;

/// Immutable prepared input for one calculation. Its rasters remain alive even
/// if the shared cache evicts them, and new cache entries never enter this run.
#[derive(Clone, Debug)]
pub struct SurfaceContext {
    pub(super) plan: SurfacePlan,
    pub(super) overlays: Vec<Arc<PreparedOverlay>>,
    pub(super) cache_misses: usize,
    pub(super) preparation_failures: Vec<PreparationFailure>,
    pub(super) acquisition_requested: bool,
    pub(super) offline: bool,
    pub(super) downloads_canceled: bool,
    pub(super) resource_limited: bool,
    pub(super) missing_requests: bool,
    /// Missing requests whose area is not confirmed to lack LiDAR coverage.
    pub(super) unconfirmed_missing_requests: bool,
}

/// Aggregate retained-payload admission for one coverage job. Identical overlay
/// Arcs count once across node contexts; candidate construction is separate.
pub(crate) struct SurfaceContextBudget {
    limit: u64,
    pub(super) retained: u64,
    pub(super) graph: memory::ResidentGraph,
}

impl SurfaceContextBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            limit,
            retained: 0,
            graph: memory::ResidentGraph::default(),
        }
    }

    /// Returns an admission's bytes and graph entries, e.g. when its context is discarded.
    pub(crate) fn rollback(&mut self, admission: &SurfaceContextAdmission) {
        self.retained = self.retained.saturating_sub(admission.bytes);
        for identity in &admission.added {
            self.graph.remove(identity);
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceUse {
    #[default]
    Categorical,
    Partial,
    Measured,
}

/// Counts actual sampled cells, not acquisition bounding-box coverage. These
/// diagnostics describe the profile probes; they do not claim survey quality.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SurfaceStatus {
    pub use_kind: SurfaceUse,
    pub source_details: Vec<surface_extract::SourceDetail>,
    pub omitted_source_details: usize,
    pub ground_policy: GroundPolicy,
    /// Compatibility alias for policy_usable_probes, not an observed-ground count.
    pub measured_probes: usize,
    pub failed_source_probes: usize,
    pub catalog_incomplete_surfaces: usize,
    pub failed_nodes: usize,
    pub failed_acquisitions: usize,
    pub recovered_nodes: u64,
    /// Regions use each prepared product's local frame (included separately).
    pub source_reports: Vec<ResultSourceReport>,
    pub preparation_errors: Vec<SurfaceError>,
    pub omitted_source_reports: usize,
    pub omitted_preparation_errors: usize,
    pub policy_usable_probes: usize,
    pub observed_ground_probes: usize,
    pub interpolated_ground_probes: usize,
    pub estimated_ground_probes: usize,
    pub missing_ground_probes: usize,
    pub observed_surface_probes: usize,
    pub inferred_surface_probes: usize,
    pub missing_surface_probes: usize,
    pub rejected_probes: usize,
    pub missing_probes: usize,
    /// Valid supplied DSM/DTM raster probes; these do not claim classified LAS ground support.
    pub registered_raster_probes: usize,
    pub total_probes: usize,
    pub cache_misses: usize,
    pub acquisition_requested: bool,
    pub offline: bool,
    pub downloads_canceled: bool,
    pub resource_limited: bool,
    pub enabled: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResultSourceReport {
    pub origin_lat: f64,
    pub origin_lon: f64,
    pub bearing_rad: f64,
    pub catalog_complete: bool,
    pub catalog_footprint_fraction: Option<f64>,
    pub preparation: PreparationReport,
    #[serde(default)]
    pub omitted_failures: usize,
}

impl SurfaceStatus {
    fn record_prepared_source(&mut self, surface: &PreparedOverlay) {
        for detail in &surface.source_details {
            if self.source_details.contains(detail) {
                continue;
            }
            if self.source_details.len() < 64 {
                self.source_details.push(detail.clone());
            } else {
                self.omitted_source_details += 1;
            }
        }
        if !surface.catalog_complete
            || !surface.preparation_report.complete()
            || surface.preparation_report.recovered_nodes() > 0
        {
            // Copy only the bounded diagnostic prefix; never clone every
            // failed node merely to calculate one profile's status.
            let (preparation, omitted_failures) = surface.preparation_report.diagnostic_prefix(64);
            self.catalog_incomplete_surfaces += usize::from(!surface.catalog_complete);
            self.failed_nodes += surface.preparation_report.failed_nodes();
            self.failed_acquisitions += surface.preparation_report.failed_acquisitions();
            self.recovered_nodes += surface.preparation_report.recovered_nodes();
            if self.source_reports.len() < 16 {
                self.source_reports.push(ResultSourceReport {
                    origin_lat: surface.frame.origin_lat,
                    origin_lon: surface.frame.origin_lon,
                    bearing_rad: surface.frame.bearing_rad,
                    catalog_complete: surface.catalog_complete,
                    catalog_footprint_fraction: surface.catalog_footprint_fraction,
                    preparation,
                    omitted_failures,
                });
            } else {
                self.omitted_source_reports += 1;
            }
        }
    }

    fn record_source(&mut self, source: &ResultSourceReport) {
        self.catalog_incomplete_surfaces += usize::from(!source.catalog_complete);
        self.failed_nodes += source.preparation.failed_nodes();
        self.failed_acquisitions += source.preparation.failed_acquisitions();
        self.recovered_nodes += source.preparation.recovered_nodes();
        if self.source_reports.len() >= 16 {
            self.omitted_source_reports += 1;
            return;
        }
        let (preparation, omitted_failures) = source.preparation.diagnostic_prefix(64);
        self.source_reports.push(ResultSourceReport {
            origin_lat: source.origin_lat,
            origin_lon: source.origin_lon,
            bearing_rad: source.bearing_rad,
            catalog_complete: source.catalog_complete,
            catalog_footprint_fraction: source.catalog_footprint_fraction,
            preparation,
            omitted_failures: omitted_failures.saturating_add(source.omitted_failures),
        });
    }
}

impl std::fmt::Display for SurfaceStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let usage = match self.use_kind {
            SurfaceUse::Categorical => "categorical clutter",
            SurfaceUse::Partial => "partial surface + categorical clutter",
            SurfaceUse::Measured => "surface",
        };
        if !self.enabled {
            return write!(f, "{usage}; measured LiDAR disabled for this calculation");
        }
        let cache = if self.cache_misses == 0 {
            "warm cache"
        } else {
            "cold cache"
        };
        write!(
            f,
            "{usage}; {cache}; {}: {} / {} usable centerline probes (ground: {} observed, {} inferred, {} estimated; {} rejected, {} missing)",
            self.ground_policy.label(),
            self.policy_usable_probes,
            self.total_probes,
            self.observed_ground_probes,
            self.interpolated_ground_probes,
            self.estimated_ground_probes,
            self.rejected_probes,
            self.missing_probes
        )?;
        if let Some(detail) = self.source_details.first() {
            write!(
                f,
                "; {:.2} m grid, ~{:.2} m nominal EPT spacing at depth cap {}",
                detail.requested_grid_spacing_m,
                detail.selected_source_spacing_m,
                detail.selected_depth
            )?;
            if let (Some(depth), Some(spacing)) = (
                detail.deepest_populated_depth,
                detail.finest_populated_spacing_m,
            ) {
                write!(f, "; finest populated depth {depth} (~{spacing:.2} m)")?;
            }
            let reduced = self
                .source_details
                .iter()
                .filter(|d| d.budget_fallback.is_some())
                .count();
            if reduced > 0 {
                write!(
                    f,
                    "; per-request node-budget reduction in {reduced} source selection(s)"
                )?;
            }
            if self.source_details.iter().any(|d| d.maximum_depth_limited) {
                write!(f, "; maximum EPT depth reached")?;
            }
            if self.source_details.len() > 1 {
                write!(
                    f,
                    "; first of {} source selections",
                    self.source_details.len()
                )?;
            }
            if self.omitted_source_details > 0 {
                write!(
                    f,
                    "; {} additional source details omitted",
                    self.omitted_source_details
                )?;
            }
        }
        if let Some(error) = self.preparation_errors.first() {
            write!(f, "; preparation: {}", error.reason())?;
        }
        if self.catalog_incomplete_surfaces > 0 {
            write!(
                f,
                "; {} incomplete catalog selections",
                self.catalog_incomplete_surfaces
            )?;
        }
        if self.failed_nodes + self.failed_acquisitions > 0 {
            write!(
                f,
                "; {} failed nodes, {} unavailable acquisitions, {} failed-source probes",
                self.failed_nodes, self.failed_acquisitions, self.failed_source_probes
            )?;
        }
        if self.recovered_nodes > 0 {
            write!(
                f,
                "; {} corrupt cached nodes recovered",
                self.recovered_nodes
            )?;
        }
        if self.registered_raster_probes > 0 {
            write!(
                f,
                "; {} supplied DSM/DTM probes",
                self.registered_raster_probes
            )?;
        }
        if self.offline {
            write!(f, "; offline")?;
        }
        if self.downloads_canceled {
            write!(f, "; downloads canceled")?;
        }
        if !self.acquisition_requested {
            write!(f, "; cache only")?;
        }
        if self.resource_limited {
            write!(f, "; surface memory limit reached")?;
        }
        Ok(())
    }
}

impl SurfaceContext {
    pub(crate) fn add_residents(&self, graph: &mut ResidentGraph) {
        graph.context(self);
    }
    /// Charges this context's overlays and failure reports against the job-wide `budget`. Anything
    /// that does not fit is dropped (handed back in the admission so it frees later) and marks the
    /// context `resource_limited`.
    pub(crate) fn admit(&mut self, budget: &mut SurfaceContextBudget) -> SurfaceContextAdmission {
        let mut admission = SurfaceContextAdmission {
            bytes: 0,
            added: Vec::new(),
            _overlays: Vec::new(),
            _reports: Vec::new(),
        };
        let mut retained = Vec::new();
        for overlay in std::mem::take(&mut self.overlays) {
            let mut candidate = budget.graph.clone();
            candidate.overlay(&overlay);
            let bytes = candidate.bytes().saturating_sub(budget.graph.bytes());
            if bytes <= budget.limit.saturating_sub(budget.retained) {
                budget.retained += bytes;
                admission.bytes += bytes;
                admission.added.extend(candidate.added(&budget.graph));
                budget.graph = candidate;
                retained.push(overlay);
            } else {
                self.resource_limited = true;
                admission._overlays.push(overlay);
            }
        }
        self.overlays = retained;
        for failure in &mut self.preparation_failures {
            let Some(source) = &mut failure.source else {
                continue;
            };
            let bytes = source.preparation.decoded_bytes();
            if bytes <= budget.limit.saturating_sub(budget.retained) {
                budget.retained += bytes;
                admission.bytes += bytes;
            } else {
                self.resource_limited = true;
                let report = std::mem::take(&mut source.preparation);
                source.omitted_failures = source.omitted_failures.saturating_add(
                    report
                        .failed_nodes()
                        .saturating_add(report.failed_acquisitions()),
                );
                // Keep the error and geographic/catalog diagnostics; disclose
                // omitted identities instead of retaining an uncharged report.
                admission._reports.push(report);
            }
        }
        admission
    }

    pub fn overlays(&self) -> &[Arc<PreparedOverlay>] {
        &self.overlays
    }

    /// True when this context was planned for the link, in either direction.
    pub fn accepts_link(&self, start: (f64, f64), end: (f64, f64)) -> bool {
        self.plan.links.iter().any(|link| {
            let a = (link.a.lat, link.a.lon);
            let b = (link.b.lat, link.b.lon);
            (a == start && b == end) || (b == start && a == end)
        })
    }

    /// Overlays whose bounds intersect the path's bounding box, padded by the terminal search
    /// radius so a terminal sitting just outside a crop still finds it. Bounding-box only, so
    /// it can include surfaces the path never crosses.
    pub fn overlays_for_path(
        &self,
        start: (f64, f64),
        end: (f64, f64),
    ) -> Vec<Arc<PreparedOverlay>> {
        let margin_lat = TERMINAL_SEARCH_RADIUS_M / 111_320.0;
        let margin_lon = margin_lat / start.0.to_radians().cos().abs().max(0.01);
        let bounds = GeoBounds {
            west: geometry::normalize_lon(
                start.1.min(geometry::unwrap_lon(end.1, start.1)) - margin_lon,
            ),
            east: geometry::normalize_lon(
                start.1.max(geometry::unwrap_lon(end.1, start.1)) + margin_lon,
            ),
            south: start.0.min(end.0) - margin_lat,
            north: start.0.max(end.0) + margin_lat,
        };
        self.overlays
            .iter()
            .filter(|surface| surface.bounds.intersects(bounds))
            .cloned()
            .collect()
    }

    /// Overlays intersecting the node's blob request footprint. Empty when the node has no blob
    /// request (blobs off, no land-cover footprint). Nodes are matched by coordinates, not ID.
    pub fn overlays_for_node(&self, site: &Site) -> Vec<Arc<PreparedOverlay>> {
        let Some(request) = self.plan.requests.iter().find(|request| {
            !request.clutter_footprints.is_empty()
                && ((request.a.lat == site.lat && request.a.lon == site.lon)
                    || (request.b.lat == site.lat && request.b.lon == site.lon))
        }) else {
            return Vec::new();
        };
        let frame = geometry::LocalFrame::for_pair(request);
        let Some(bounds) = bounds_for_rings(&geometry::surface_rings(request, &frame), &frame)
        else {
            return Vec::new();
        };
        self.overlays
            .iter()
            .filter(|surface| surface.bounds.intersects(bounds))
            .cloned()
            .collect()
    }

    pub fn settings(&self) -> &crate::engine::propagation::PropagationSettings {
        &self.plan.settings
    }

    /// Incomplete or memory-limited preparation must be retried on a later
    /// solve, rather than freezing categorical fallback into a result cache.
    pub(crate) fn persistent_cache_eligible(&self) -> bool {
        fn complete(surface: &PreparedOverlay) -> bool {
            (surface.dsm_source.is_none() || surface.catalog_complete)
                && (surface.dsm_source.is_none()
                    || surface
                        .disk_identity
                        .as_ref()
                        .is_some_and(|(directory, identity)| {
                            crate::engine::link_cache::metadata_inventory(directory, &|| true)
                                == Some(*identity)
                        }))
                && surface.preparation_report.failed_nodes() == 0
                && surface.preparation_report.failed_acquisitions() == 0
                && surface.public_fallback.as_deref().is_none_or(complete)
        }
        !self.resource_limited
            && self.plan.footprint_inputs_complete
            && !self.missing_requests
            && !self.downloads_canceled
            && self.preparation_failures.is_empty()
            && self.overlays.iter().all(|s| complete(s))
    }

    /// Whether every surface input the path needs is present and complete, for
    /// a calibration that uses the result once and never persists it. Unlike
    /// [`Self::persistent_cache_eligible`], a surface recovered from memory
    /// (with no on-disk identity to revalidate) is acceptable, and an area the
    /// survey index has confirmed has no LiDAR is a known empty result.
    pub(crate) fn calibration_inputs_complete(&self) -> Result<(), &'static str> {
        fn complete(surface: &PreparedOverlay) -> bool {
            (surface.dsm_source.is_none() || surface.catalog_complete)
                && surface.preparation_report.failed_nodes() == 0
                && surface.preparation_report.failed_acquisitions() == 0
                && surface.public_fallback.as_deref().is_none_or(complete)
        }
        if self.downloads_canceled {
            Err("downloads were canceled while its surface data was being read")
        } else if self.resource_limited {
            Err("its surface data exceeded the calculation memory allowance")
        } else if !self.plan.footprint_inputs_complete {
            Err("land cover around an endpoint is not on disk")
        } else if self.unconfirmed_missing_requests {
            Err("LiDAR surface data along the path has not been prepared")
        } else if !self.preparation_failures.is_empty()
            || !self.overlays.iter().all(|s| complete(s))
        {
            Err("its LiDAR surface preparation is incomplete or failed")
        } else {
            Ok(())
        }
    }

    /// Order-sensitive hash of the content fingerprints of the node's overlays; zero when it has
    /// none. Changes when a refreshed acquisition replaces the data, not when unrelated
    /// surfaces are prepared.
    pub fn node_revision(&self, site: &Site) -> u64 {
        self.overlays_for_node(site)
            .iter()
            .fold(0_u64, |revision, surface| {
                revision.rotate_left(7) ^ surface.cache_fingerprint()
            })
    }

    /// Whether a measured-surface blob was requested (or could still be obtained
    /// once NLCD finishes loading) for `site`.
    pub fn node_needs_surface(&self, site: &Site) -> bool {
        self.plan.requests.iter().any(|request| {
            !request.clutter_footprints.is_empty()
                && ((request.a.lat == site.lat && request.a.lon == site.lon)
                    || (request.b.lat == site.lat && request.b.lon == site.lon))
        }) || self
            .plan
            .incomplete_footprint_sites
            .contains(&(site.lat, site.lon))
    }

    pub fn surface_revision(&self) -> u64 {
        self.overlays.iter().fold(0, |revision, surface| {
            revision.rotate_left(7) ^ surface.cache_fingerprint()
        })
    }

    /// Diagnostic counts for a profile of `points` evenly spaced samples from `start` to `end`
    /// (lat, lon). Mirrors the sampler's precedence but only counts, so it is cheap and
    /// does no I/O. Reports are capped (16 source reports, 64 details) to keep results small.
    pub fn status(&self, start: (f64, f64), end: (f64, f64), points: usize) -> SurfaceStatus {
        let denominator = points.saturating_sub(1).max(1) as f64;
        let policy = self.settings().itm_dsm.ground_policy;
        let mut counts = SurfaceStatus::default();
        for failure in &self.preparation_failures {
            if counts.preparation_errors.len() < 16 {
                counts.preparation_errors.push(failure.error.clone());
            } else {
                counts.omitted_preparation_errors += 1;
            }
            if let Some(source) = &failure.source {
                counts.record_source(source);
            }
        }
        let mut seen_sources = HashSet::new();
        for overlay in self.overlays_for_path(start, end) {
            let mut source = Some(overlay.as_ref());
            while let Some(surface) = source {
                // Several supplied wrappers may own the same native fallback.
                // Report that retained product once, using its own local frame.
                if !seen_sources.insert(surface as *const PreparedOverlay) {
                    break;
                }
                counts.record_prepared_source(surface);
                source = surface.public_fallback.as_deref();
            }
        }
        for index in 0..points {
            let t = index as f64 / denominator;
            let lat = start.0 + (end.0 - start.0) * t;
            let lon = geometry::interpolate_lon(start.1, end.1, t);
            let sample = self
                .overlays
                .iter()
                .find_map(|surface| surface.diagnostic_at(lat, lon, policy, true))
                .or_else(|| {
                    self.overlays
                        .iter()
                        .find_map(|surface| surface.diagnostic_at(lat, lon, policy, false))
                });
            if let Some(sample) = sample {
                if sample.policy_usable() {
                    counts.policy_usable_probes += 1;
                } else {
                    counts.rejected_probes += 1;
                }
            } else {
                counts.missing_probes += 1;
            }
            if sample.is_some_and(|sample| sample.origin == SurfaceOrigin::SuppliedRaster) {
                counts.registered_raster_probes += 1;
                continue;
            }
            // DSM evidence survives a missing DTM, and vice versa. Numeric
            // availability and method breakdowns answer different questions.
            let evidence = sample.and_then(|sample| sample.support).or_else(|| {
                self.overlays
                    .iter()
                    .find_map(|surface| surface.support_at(lat, lon, policy))
            });
            let Some(evidence) = evidence else {
                counts.missing_ground_probes += 1;
                counts.missing_surface_probes += 1;
                continue;
            };
            counts.failed_source_probes +=
                usize::from(evidence.failed_source_overlap || evidence.inferred_from_failed_source);
            use geometry::{GroundMethod as G, SurfaceMethod as S};
            match evidence.ground_method {
                G::ClassifiedObserved => counts.observed_ground_probes += 1,
                G::ClassifiedFocal | G::ClassifiedBracketed => {
                    counts.interpolated_ground_probes += 1
                }
                G::MinimumReturnObserved
                | G::MinimumReturnFocal
                | G::MinimumReturnBracketed
                | G::UnknownLegacy => counts.estimated_ground_probes += 1,
                G::Missing => counts.missing_ground_probes += 1,
            }
            match evidence.surface_method {
                S::Observed => counts.observed_surface_probes += 1,
                S::Focal => counts.inferred_surface_probes += 1,
                S::Missing => counts.missing_surface_probes += 1,
            }
        }
        let measured_probes = counts.policy_usable_probes;
        SurfaceStatus {
            ground_policy: policy,
            use_kind: if measured_probes == 0 {
                SurfaceUse::Categorical
            } else if measured_probes == points {
                SurfaceUse::Measured
            } else {
                SurfaceUse::Partial
            },
            measured_probes,
            total_probes: points,
            cache_misses: self.cache_misses,
            acquisition_requested: self.acquisition_requested,
            offline: self.offline,
            downloads_canceled: self.downloads_canceled,
            resource_limited: self.resource_limited,
            enabled: self.plan.settings.model
                == crate::engine::propagation::PropagationModel::ItmLongleyRice
                && self.plan.settings.itm_dsm.enabled(),
            ..counts
        }
    }
}
