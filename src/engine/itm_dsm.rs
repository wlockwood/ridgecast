//! LiDAR-derived obstruction overlays for ITM terrain profiles.
//!
//! The expensive work is done once per bounded node footprint or eligible
//! unordered link and retained in the shared surface cache. Profile evaluation
//! is then only coordinate interpolation and two raster reads per sample.
//!
//! RidgeCast's DEM remains authoritative for bare-earth elevation. LiDAR is
//! reduced to a normalized surface height (`max(DSM - DTM, 0)`) before being
//! added to that DEM. This avoids both vertical-datum seams and double-counting
//! the ground elevation contained in a DSM.
//!
//! Threading: preparation (`SurfacePlan::resolve`/`prepare`, `prepare_*`, `restore_*`) blocks on
//! disk, network and CPU/GPU work and runs on workers only. The `cached_*` samplers and
//! `cache_status` are memory-only and safe for the UI thread. The clutter model that consumes
//! these surfaces is explained in docs/concepts/clutter-and-lidar.md.

use crate::engine::lidar::{
    PairRequest, SurfaceError, SurfaceErrorCode, Terminal, cache, geometry,
    report::{AcquisitionReport, PreparationReport},
    surface as surface_extract,
};

use crate::engine::propagation::{DsmSource, GroundPolicy};
pub(crate) mod benchmark;
mod build_coordinator;
mod display;
mod memory;
mod prepare_eta;
mod remote;
mod support;
#[cfg(test)]
use crate::engine::lidar::catalog;
pub(crate) use memory::ResidentGraph;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
pub use support::{SupportDiagnostic, SupportRejection, SupportSummary};

/// Identifies the cached DSM/DTM rasters on disk. Bump only when the *stored*
/// surface changes; the rasters are expensive to rebuild.
pub const ALGORITHM_VERSION: u32 = 8;

/// Identifies how those rasters are turned into a clutter profile.
///
/// Kept separate from [`ALGORITHM_VERSION`] because the two invalidate very
/// different things. Changing how a profile summarises an interval changes
/// every propagation result while leaving the surfaces themselves perfectly
/// good, so this belongs in the coverage cache key and not in the surface path.
pub const COMPOSITION_VERSION: u32 = 9;

/// On-disk layout of a prepared surface directory.
///
/// Version 6 corrects ground registration while retaining support, source
/// failures and frozen selection identities. Older derived caches are misses;
/// cached raw LAZ inputs remain reusable.
const SURFACE_FORMAT: u32 = 6;
static PUBLICATION_LOCK: RwLock<()> = RwLock::new(());
static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
static DECODED_CACHE_LIMIT_BYTES: AtomicU64 = AtomicU64::new(4096 * 1024 * 1024);
static DECODED_CACHE_AUTOMATIC: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_decoded_cache_automatic(automatic: bool) {
    DECODED_CACHE_AUTOMATIC.store(automatic, Ordering::Relaxed);
    static REGISTER: std::sync::Once = std::sync::Once::new();
    REGISTER.call_once(|| {
        crate::engine::decoded_memory::register_cache(&SURFACES, |cache| {
            let (own_bytes, mut candidates) = if let Ok(cache) = cache.try_lock() {
                (cache.bytes, cache.eviction_candidates())
            } else {
                return;
            };
            let limit = if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
                crate::engine::decoded_memory::allowance(own_bytes)
            } else {
                decoded_cache_limit()
            };
            if own_bytes <= limit {
                return;
            }
            candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
            candidates.truncate(16);
            let retired = if let Ok(mut cache) = cache.try_lock() {
                cache.trim_candidates(limit, candidates)
            } else {
                Vec::new()
            };
            drop(retired);
        })
    });
}

/// Sets the decoded-surface RAM budget, floored at 512 MiB so a bad setting cannot make every
/// surface evict itself.
pub fn set_decoded_cache_limit(bytes: u64) {
    DECODED_CACHE_LIMIT_BYTES.store(bytes.max(512 * 1024 * 1024), Ordering::Relaxed);
}

pub fn decoded_cache_limit() -> u64 {
    if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
        // Preserve the minimum build allowance; retention itself may shrink
        // below it. Job admission still accounts for its pinned working set.
        crate::engine::decoded_memory::target_bytes().max(512 * 1024 * 1024)
    } else {
        DECODED_CACHE_LIMIT_BYTES.load(Ordering::Relaxed)
    }
}

// Map-visible decoded residency changes independently of the persistent index.
// The native data revision remains stable for ordinary known-disk cache hits.
static DECODED_DISPLAY_REVISION: AtomicU64 = AtomicU64::new(0);
static SURFACES: LazyLock<Arc<Mutex<SurfaceMemoryCache>>> = LazyLock::new(|| {
    Arc::new(Mutex::new(SurfaceMemoryCache {
        display_revision: Some(&DECODED_DISPLAY_REVISION),
        ..Default::default()
    }))
});

static INDEX: LazyLock<Mutex<SurfaceIndex>> = LazyLock::new(|| Mutex::new(SurfaceIndex::default()));
static MEMORY_HITS: AtomicU64 = AtomicU64::new(0);
static DISK_HITS: AtomicU64 = AtomicU64::new(0);
static COVERAGE_REUSES: AtomicU64 = AtomicU64::new(0);
static BUILDS: AtomicU64 = AtomicU64::new(0);
static FAILURES: AtomicU64 = AtomicU64::new(0);
static DATA_REVISION: AtomicU64 = AtomicU64::new(0);
static LAST_EVENT: LazyLock<RwLock<String>> =
    LazyLock::new(|| RwLock::new("No LiDAR surface activity yet".to_string()));
static DECODE_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));
// Same-key work has one owner. Shared byte reservations separately bound
// independent native readers, encoding and staged reloads.
static PREPARE_GATES: LazyLock<build_coordinator::BuildCoordinator> =
    LazyLock::new(build_coordinator::BuildCoordinator::default);
/// Frozen calculations also obey a finite retained-raster budget.
const MAX_CONTEXT_OVERLAYS: usize = 256;

#[cfg(test)]
thread_local! {
    static ORDERING_PAYLOAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static FINGERPRINT_PAYLOAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Supplied registered DSM/DTM rasters, not classified native point returns.
#[derive(Clone, Debug)]
struct FrozenLocalSurface {
    priority: usize,
    pair: Option<crate::engine::local_raster::LocalSurfacePair>,
    height: crate::engine::local_raster::RasterSnapshot,
    ground: Option<crate::engine::local_raster::RasterSnapshot>,
    leases: Vec<Arc<crate::engine::disk_cache::CacheLease>>,
}

/// Snapshots the enabled supplied DSM/DTM pairs in priority (list) order. Pairs whose derived
/// height raster is not registered are skipped; a missing DTM only drops the elevation readout.
/// Called when a calculation captures its settings, so later edits cannot change its surfaces.
fn frozen_local_surfaces(
    settings: &crate::engine::propagation::PropagationSettings,
) -> Vec<FrozenLocalSurface> {
    settings
        .itm_dsm
        .local_surfaces
        .iter()
        .enumerate()
        .filter_map(|(priority, pair)| {
            if !pair.enabled {
                return None;
            }
            let height =
                crate::engine::local_raster::SURFACE_RASTERS.snapshot(pair.derived.as_ref()?)?;
            let ground = crate::engine::local_raster::SURFACE_RASTERS.snapshot(&pair.dtm);
            Some(FrozenLocalSurface {
                priority,
                pair: Some(pair.clone()),
                height,
                ground,
                // This constructor also runs during map hover/rendering.
                // Provider crop leases are acquired on build/restore workers.
                leases: Vec::new(),
            })
        })
        .collect()
}

/// One decoded surface: native LiDAR planes for a node footprint or link corridor, plus any
/// frozen supplied rasters that take precedence and an optional public-surface fallback.
/// Immutable once shared; every sampler scans local rasters, then the fallback, then native planes.
#[derive(Clone, Debug)]
pub struct PreparedOverlay {
    local_surfaces: Vec<FrozenLocalSurface>,
    source_order: Vec<SurfaceProduct>,
    public_fallback: Option<Arc<PreparedOverlay>>,
    frame: geometry::LocalFrame,
    bounds: GeoBounds,
    dsm_source: Option<DsmSource>,
    catalog_source_id: Option<String>,
    catalog_revision: Option<[u8; 32]>,
    resolution_m: f64,
    /// Closed WGS84 `(lon, lat)` ring of the area actually prepared. Older
    /// manifests omit this and remain usable by exact key, but cannot satisfy
    /// a different request through spatial reuse.
    coverage_ring: Vec<(f64, f64)>,
    /// Complete footprint for multi-part products. Empty for legacy and
    /// single-ring products, whose footprint remains `coverage_ring`.
    coverage_rings: Vec<Vec<(f64, f64)>>,
    request_kind: Option<SurfaceRequestKind>,
    attribution: CoverageAttribution,
    // One aligned pair per acquisition. Keeping the rasters separate avoids
    // cell-for-cell merging grids whose crop bounds differ by a pixel.
    //
    // Height above ground at full resolution, and the bare earth it was
    // measured from decimated by `GROUND_DECIMATION`. Propagation only ever
    // reads the first; the second exists so the store can still answer for
    // absolute elevation, which the hillshade overlay needs for relief and the
    // hover readout prints beside the DEM. Bare earth is smooth enough to
    // survive that decimation, and at 1/64 of a float per pixel it costs almost
    // nothing against the byte the obstruction takes.
    obstruction: Vec<geometry::ObstructionRaster>,
    ground: Vec<geometry::Raster>,
    /// Diagnostic LiDAR return density aligned with `obstruction`. Empty for a
    /// surface built before this metadata was stored. RF attenuation continues
    /// to use categorical land-cover density.
    density: Vec<geometry::DensityRaster>,
    support: Vec<geometry::SupportRaster>,
    support_summary: SupportSummary,
    acquisition_ids: Vec<String>,
    catalog_complete: bool,
    catalog_footprint_fraction: Option<f64>,
    preparation_report: PreparationReport,
    source_details: Vec<surface_extract::SourceDetail>,
    /// Computed while decoding on a worker, before publication. Ordering never
    /// walks raster payloads, including on map hover.
    ordering_digest: [u8; 32],
    /// Finalized with the private immutable payload before sharing any Arc.
    fingerprint: u64,
    remote_selection: Option<[u8; 32]>,
    /// Disk generation actually decoded, checked before persisting RF results.
    disk_identity: Option<(PathBuf, [u8; 32])>,
}

/// Per-cell precedence across supplied numeric products and native point planes.
/// Empty ordering retains the legacy authored-raster precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SurfaceProduct {
    Supplied(usize),
    Native(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SurfaceSample {
    /// A policy-usable height in meters. See SupportDiagnostic for whether
    /// ground was observed, interpolated, or estimated under the legacy policy.
    Measured(f64),
    /// The point falls within the raster footprint, but has NODATA.
    MissingData,
    /// The point falls outside the raster footprint entirely.
    OutsideFootprint,
}

/// Which cached surfaces a lookup may reuse. `Complete` rejects surfaces whose catalog or
/// acquisitions were only partly available (they get refreshed); `Partial` accepts them, which is
/// all that can be done while downloads are offline.
#[derive(Clone, Copy)]
enum ReusePolicy {
    Complete,
    Partial,
}
impl ReusePolicy {
    fn online() -> Self {
        if crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        {
            Self::Partial
        } else {
            Self::Complete
        }
    }
    fn accepts(self, surface: &PreparedOverlay) -> bool {
        matches!(self, Self::Partial)
            || (surface.catalog_complete && surface.preparation_report.complete())
    }
}

impl PreparedOverlay {
    fn product_diagnostic(
        &self,
        product: SurfaceProduct,
        lat: f64,
        lon: f64,
        policy: GroundPolicy,
        usable_only: bool,
    ) -> Option<MeasuredSurface> {
        match product {
            SurfaceProduct::Supplied(index) => {
                let local = self.local_surfaces.get(index)?;
                let height = f64::from(local.height.nearest(lat, lon)?);
                Some(MeasuredSurface {
                    obstruction_height_m: height,
                    dsm_elevation_m: local.ground.as_ref().and_then(|ground| {
                        ground.nearest(lat, lon).map(|elevation| {
                            height + f64::from(elevation) + ground.source.vertical_offset_m
                        })
                    }),
                    origin: SurfaceOrigin::SuppliedRaster,
                    support: None,
                })
            }
            SurfaceProduct::Native(index) => {
                let (x, y) = self.frame.forward(lat, lon);
                let raster = self.obstruction.get(index)?;
                let (col, row) = raster.cell_at(x, y)?;
                let height = raster.get(col, row)?;
                let evidence = SupportDiagnostic::new(
                    self.support.get(index)?.get(col, row)?,
                    raster.resolution_m,
                    policy,
                );
                if usable_only && evidence.rejection.is_some() {
                    return None;
                }
                let ground = self.ground.get(index)?;
                let elevation = ground.cell_at(x, y).and_then(|(c, r)| ground.get(c, r));
                Some(MeasuredSurface {
                    obstruction_height_m: height,
                    dsm_elevation_m: elevation.map(|ground| f64::from(ground) + height),
                    origin: SurfaceOrigin::NativeLidar,
                    support: Some(evidence),
                })
            }
        }
    }

    fn ordered_diagnostic_at(
        &self,
        lat: f64,
        lon: f64,
        policy: GroundPolicy,
        usable_only: bool,
    ) -> Option<MeasuredSurface> {
        self.source_order
            .iter()
            .find_map(|&product| self.product_diagnostic(product, lat, lon, policy, usable_only))
    }
    /// Local wrappers contain handles/digests only; updating their fallback on
    /// a memory-only lookup never walks public or registered raster samples.
    fn with_fingerprint(mut self) -> Self {
        self.fingerprint = self.compute_fingerprint();
        self
    }

    pub fn preparation_report(&self) -> &PreparationReport {
        &self.preparation_report
    }
    pub fn catalog_complete(&self) -> bool {
        self.catalog_complete
    }
    pub fn catalog_footprint_fraction(&self) -> Option<f64> {
        self.catalog_footprint_fraction
    }

    /// Called only while constructing an unpublished overlay on its worker.
    /// Include plane geometry and content so coincident crops have a stable
    /// tie-break even when their cell origins or acquisition data differ.
    fn with_ordering_digest(mut self) -> Self {
        use sha2::{Digest, Sha256};
        #[cfg(test)]
        ORDERING_PAYLOAD_READS.with(|reads| reads.set(reads.get() + 1));
        let mut hash = Sha256::new();
        macro_rules! plane {
            ($raster:expr) => {{
                let raster = $raster;
                hash.update((raster.width as u64).to_le_bytes());
                hash.update((raster.height as u64).to_le_bytes());
                hash.update(raster.origin_x.to_le_bytes());
                hash.update(raster.origin_y.to_le_bytes());
                hash.update(raster.resolution_m.to_le_bytes());
            }};
        }
        for local in &self.local_surfaces {
            hash.update((local.priority as u64).to_le_bytes());
            hash.update(local.height.digest);
            if let Some(ground) = &local.ground {
                hash.update(ground.digest);
            }
        }
        if !self.source_order.is_empty() {
            hash.update(crate::engine::coverage_cache::stable_digest(
                &self.source_order,
            ));
        }
        if let Some(fallback) = &self.public_fallback {
            hash.update(fallback.ordering_digest);
        }
        hash.update((self.obstruction.len() as u64).to_le_bytes());
        for raster in &self.obstruction {
            plane!(raster);
            hash.update(&raster.levels);
        }
        hash.update((self.density.len() as u64).to_le_bytes());
        for raster in &self.density {
            plane!(raster);
            hash.update(&raster.percent);
        }
        hash.update((self.ground.len() as u64).to_le_bytes());
        for raster in &self.ground {
            plane!(raster);
            for value in &raster.values {
                hash.update(value.to_le_bytes());
            }
        }
        hash.update((self.support.len() as u64).to_le_bytes());
        for raster in &self.support {
            plane!(raster);
            for cell in &raster.cells {
                hash.update(cell.to_bytes());
            }
        }
        hash.update(crate::engine::coverage_cache::stable_digest(
            &self.acquisition_ids,
        ));
        hash.update(crate::engine::coverage_cache::stable_digest(
            &self.support_summary,
        ));
        hash.update(crate::engine::coverage_cache::stable_digest(
            &self.preparation_report,
        ));
        hash.update(crate::engine::coverage_cache::stable_digest(
            &self.source_details,
        ));
        hash.update([u8::from(self.catalog_complete)]);
        self.ordering_digest = hash.finalize().into();
        self.fingerprint = self.compute_fingerprint();
        self
    }

    pub fn bounds(&self) -> GeoBounds {
        self.bounds
    }

    fn cache_fingerprint(&self) -> u64 {
        self.fingerprint
    }

    fn compute_fingerprint(&self) -> u64 {
        #[cfg(test)]
        if !self.obstruction.is_empty() || !self.ground.is_empty() {
            FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(reads.get() + 1));
        }
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.ordering_digest);
        for local in &self.local_surfaces {
            hash.update(crate::engine::coverage_cache::stable_digest(&local.pair));
            hash.update(local.height.digest);
            if let Some(ground) = &local.ground {
                hash.update(ground.digest);
            }
        }
        if let Some(fallback) = &self.public_fallback {
            hash.update(fallback.cache_fingerprint().to_le_bytes());
        }
        hash.update(crate::engine::coverage_cache::stable_digest(
            &serde_json::json!({
            "bounds": self.bounds, "source": self.dsm_source,
            "frame": [self.frame.origin_lat.to_bits(), self.frame.origin_lon.to_bits(), self.frame.bearing_rad.to_bits()],
                "resolution": self.resolution_m.to_bits(), "ring": self.coverage_ring,
                "kind": self.request_kind.map(|kind| kind as u8),
            }),
        ));
        if !self.coverage_rings.is_empty() {
            hash.update(crate::engine::coverage_cache::stable_digest(
                &self.coverage_rings,
            ));
        }
        if let Some(id) = &self.catalog_source_id {
            hash.update(b"catalog-source:");
            hash.update(id.as_bytes());
            hash.update(self.catalog_revision.unwrap_or_default());
        }
        if self.catalog_source_id.is_none()
            && let Some(revision) = self.catalog_revision
        {
            hash.update(revision);
        }
        if let Some(selection) = self.remote_selection {
            hash.update(selection);
        }
        // Geometry alone cannot distinguish a refreshed acquisition from the old one.
        for raster in &self.obstruction {
            hash.update(crate::engine::coverage_cache::stable_digest(&(
                raster.width as u64,
                raster.height as u64,
                raster.origin_x.to_bits(),
                raster.origin_y.to_bits(),
                raster.resolution_m.to_bits(),
            )));
            hash.update(&raster.levels);
        }
        for raster in &self.ground {
            hash.update(crate::engine::coverage_cache::stable_digest(&(
                raster.width as u64,
                raster.height as u64,
                raster.origin_x.to_bits(),
                raster.origin_y.to_bits(),
                raster.resolution_m.to_bits(),
            )));
            for value in &raster.values {
                hash.update(value.to_le_bytes());
            }
        }
        let bytes = hash.finalize();
        u64::from_le_bytes(bytes[..8].try_into().expect("digest has eight bytes"))
    }

    pub fn has_local_surfaces(&self) -> bool {
        !self.local_surfaces.is_empty()
    }

    /// Follows any local wrapper down to the underlying native surface overlay.
    fn native_surface(&self) -> &PreparedOverlay {
        let mut current = self;
        while let Some(fallback) = current.public_fallback.as_deref() {
            current = fallback;
        }
        current
    }

    /// Samples only registered local raster pairs at `(lat, lon)`, returning
    /// `(dsm_elevation_m, obstruction_height_m)`.
    pub fn local_dsm_and_clutter_m(&self, lat: f64, lon: f64) -> Option<(f64, Option<f64>)> {
        if !self.source_order.is_empty() {
            let sample = self.ordered_diagnostic_at(lat, lon, GroundPolicy::default(), false)?;
            return (sample.origin == SurfaceOrigin::SuppliedRaster)
                .then_some(sample)
                .and_then(|sample| {
                    sample
                        .dsm_elevation_m
                        .map(|elevation| (elevation, Some(sample.obstruction_height_m)))
                });
        }
        for local in &self.local_surfaces {
            if let Some(ground) = &local.ground
                && let (Some(height), Some(ground_height)) =
                    (local.height.nearest(lat, lon), ground.nearest(lat, lon))
            {
                return Some((
                    (height + ground_height) as f64 + ground.source.vertical_offset_m,
                    Some(height as f64),
                ));
            }
        }
        None
    }

    /// Combined `(dsm_elevation_m, obstruction_height_m)` sample matching
    /// [`Self::dsm_elevation_m`] precedence in a single raster lookup.
    pub fn dsm_and_clutter_m(&self, lat: f64, lon: f64) -> Option<(f64, Option<f64>)> {
        if !self.source_order.is_empty() {
            let sample = self.ordered_diagnostic_at(lat, lon, GroundPolicy::default(), false)?;
            return sample
                .dsm_elevation_m
                .map(|elevation| (elevation, Some(sample.obstruction_height_m)));
        }
        if let Some(sample) = self.local_dsm_and_clutter_m(lat, lon) {
            return Some(sample);
        }
        if let Some(surface) = &self.public_fallback {
            return surface.dsm_and_clutter_m(lat, lon);
        }

        let (x, y) = self.frame.forward(lat, lon);
        self.obstruction
            .iter()
            .zip(&self.ground)
            .find_map(|(obstruction, ground)| {
                let (column, row) = obstruction.cell_at(x, y)?;
                let height = obstruction.get(column, row)?;
                let (ground_column, ground_row) = ground.cell_at(x, y)?;
                let elevation = ground.get(ground_column, ground_row)?;
                Some((f64::from(elevation) + height, Some(height)))
            })
    }

    fn raster_uses_thin_splat(obstruction: &geometry::ObstructionRaster, pixel_m: f64) -> bool {
        if !obstruction.resolution_m.is_finite() || obstruction.resolution_m <= 0.0 {
            return false;
        }
        let span_x_m = obstruction.width as f64 * obstruction.resolution_m;
        let span_y_m = obstruction.height as f64 * obstruction.resolution_m;
        let narrow_m = span_x_m.min(span_y_m);
        pixel_m > 0.75 * obstruction.resolution_m && narrow_m <= 5.5 * pixel_m
    }

    /// Returns the native surface leaf if any of its native raster acquisitions is wide
    /// enough to be sampled directly at tile pixel resolution `pixel_m`.
    pub fn broad_native_surface_if_needed(&self, pixel_m: f64) -> Option<&PreparedOverlay> {
        let native = self.native_surface();
        native
            .obstruction
            .iter()
            .any(|obs| !Self::raster_uses_thin_splat(obs, pixel_m))
            .then_some(native)
    }

    /// Projects & aggregates thin native corridors/strips (such as link strips) into
    /// phase-aligned sub-pixel bins within `padded_bounds` and invokes
    /// `emit_thin(lat, lon, dsm_m, clutter_m)` so narrow corridors remain continuous across
    /// zoom levels.
    pub fn visit_thin_raster_bins<T>(&self, padded_bounds: GeoBounds, pixel_m: f64, emit_thin: T)
    where
        T: FnMut(f64, f64, f64, f64),
    {
        self.visit_thin_raster_bins_for(padded_bounds, pixel_m, None, emit_thin);
    }

    /// Restrict one rendering pass to a source product without copying planes.
    fn visit_thin_raster_bins_for<T>(
        &self,
        padded_bounds: GeoBounds,
        pixel_m: f64,
        selected: Option<usize>,
        mut emit_thin: T,
    ) where
        T: FnMut(f64, f64, f64, f64),
    {
        let native = self.native_surface();
        let any_thin = native
            .obstruction
            .iter()
            .any(|obs| Self::raster_uses_thin_splat(obs, pixel_m));
        if !any_thin {
            return;
        }

        let wide_lon = padded_bounds.longitude_width() >= 45.0;
        let (tile_min_x, tile_max_x, tile_min_y, tile_max_y) = if wide_lon {
            (0.0, 0.0, 0.0, 0.0)
        } else {
            let mid_lat = (padded_bounds.north + padded_bounds.south) * 0.5;
            let mid_lon = (padded_bounds.west + padded_bounds.east) * 0.5;
            let probes = [
                (padded_bounds.north, padded_bounds.west),
                (padded_bounds.north, mid_lon),
                (padded_bounds.north, padded_bounds.east),
                (mid_lat, padded_bounds.west),
                (mid_lat, padded_bounds.east),
                (padded_bounds.south, padded_bounds.west),
                (padded_bounds.south, mid_lon),
                (padded_bounds.south, padded_bounds.east),
            ];
            let (mut min_x, mut max_x) = (f64::INFINITY, f64::NEG_INFINITY);
            let (mut min_y, mut max_y) = (f64::INFINITY, f64::NEG_INFINITY);
            for (lat, lon) in probes {
                let (px, py) = native.frame.forward(lat, lon);
                min_x = min_x.min(px);
                max_x = max_x.max(px);
                min_y = min_y.min(py);
                max_y = max_y.max(py);
            }
            (min_x, max_x, min_y, max_y)
        };

        for (index, (obstruction, ground)) in
            native.obstruction.iter().zip(&native.ground).enumerate()
        {
            if selected.is_some_and(|selected| selected != index) {
                continue;
            }
            if !Self::raster_uses_thin_splat(obstruction, pixel_m)
                || obstruction.width == 0
                || obstruction.height == 0
            {
                continue;
            }
            let res = obstruction.resolution_m;
            let step = ((0.35 * pixel_m) / res).floor().max(1.0) as usize;
            let (raw_col_start, raw_col_end, raw_row_start, raw_row_end) = if wide_lon {
                (0, obstruction.width, 0, obstruction.height)
            } else {
                let pad_m = pixel_m * 2.0 + step as f64 * res;
                let c0 = ((tile_min_x - pad_m - obstruction.origin_x) / res)
                    .floor()
                    .max(0.0) as usize;
                let c1 = (((tile_max_x + pad_m - obstruction.origin_x) / res).ceil() as isize + 1)
                    .clamp(0, obstruction.width as isize) as usize;
                let r0 = ((obstruction.origin_y - (tile_max_y + pad_m)) / res)
                    .floor()
                    .max(0.0) as usize;
                let r1 = (((obstruction.origin_y - (tile_min_y - pad_m)) / res).ceil() as isize + 1)
                    .clamp(0, obstruction.height as isize) as usize;
                (c0, c1, r0, r1)
            };
            if raw_col_start >= raw_col_end || raw_row_start >= raw_row_end {
                continue;
            }
            let col_start = (raw_col_start / step) * step;
            let row_start = (raw_row_start / step) * step;

            let mut row_bin = row_start;
            while row_bin < raw_row_end {
                let r_end = (row_bin + step).min(obstruction.height);
                let mut col_bin = col_start;
                while col_bin < raw_col_end {
                    let c_end = (col_bin + step).min(obstruction.width);
                    let mut sum_x = 0.0;
                    let mut sum_y = 0.0;
                    let mut sum_dsm = 0.0;
                    let mut sum_clutter = 0.0;
                    let mut count = 0usize;
                    for row in row_bin..r_end {
                        let y = obstruction.origin_y - row as f64 * res;
                        for col in col_bin..c_end {
                            let Some(height) = obstruction.get(col, row) else {
                                continue;
                            };
                            let x = obstruction.origin_x + col as f64 * res;
                            if selected.is_some_and(|index| {
                                native.earlier_display_sample(SurfaceProduct::Native(index), x, y)
                            }) {
                                continue;
                            }
                            let Some((gc, gr)) = ground.cell_at(x, y) else {
                                continue;
                            };
                            let Some(ground_elev) = ground.get(gc, gr) else {
                                continue;
                            };
                            sum_x += x;
                            sum_y += y;
                            sum_dsm += f64::from(ground_elev) + height;
                            sum_clutter += height;
                            count += 1;
                        }
                    }
                    if count > 0 {
                        let inv = (count as f64).recip();
                        let (lat, lon) = native.frame.inverse(sum_x * inv, sum_y * inv);
                        emit_thin(lat, lon, sum_dsm * inv, sum_clutter * inv);
                    }
                    col_bin += step;
                }
                row_bin += step;
            }
        }
    }

    /// Samples broad (non-splatted) native acquisitions of `self` at `(lat, lon)`.
    pub fn broad_native_dsm_and_clutter_m(
        &self,
        lat: f64,
        lon: f64,
        pixel_m: f64,
    ) -> Option<(f64, Option<f64>)> {
        if !self.source_order.is_empty() {
            let (x, y) = self.frame.forward(lat, lon);
            for &product in &self.source_order {
                let Some(sample) =
                    self.product_diagnostic(product, lat, lon, GroundPolicy::default(), false)
                else {
                    continue;
                };
                let SurfaceProduct::Native(index) = product else {
                    return None;
                };
                let obstruction = self.obstruction.get(index)?;
                if Self::raster_uses_thin_splat(obstruction, pixel_m)
                    || obstruction.cell_at(x, y).is_none()
                {
                    return None;
                }
                return sample
                    .dsm_elevation_m
                    .map(|elevation| (elevation, Some(sample.obstruction_height_m)));
            }
            return None;
        }
        let (x, y) = self.frame.forward(lat, lon);
        self.obstruction
            .iter()
            .zip(&self.ground)
            .filter(|(obs, _)| !Self::raster_uses_thin_splat(obs, pixel_m))
            .find_map(|(obstruction, ground)| {
                let (column, row) = obstruction.cell_at(x, y)?;
                let height = obstruction.get(column, row)?;
                let (ground_column, ground_row) = ground.cell_at(x, y)?;
                let elevation = ground.get(ground_column, ground_row)?;
                Some((f64::from(elevation) + height, Some(height)))
            })
    }

    /// Absolute surface elevation, used only by the diagnostic hillshade
    /// overlay and the hover readout.
    ///
    /// Reconstructed as decimated bare earth plus the height above it, rather
    /// than stored. The ground term is what carries the landform, so the
    /// hillshade still shows a wooded hillside as a hillside; the obstruction
    /// term is what gives buildings and canopy their edges.
    pub fn dsm_elevation_m(&self, lat: f64, lon: f64) -> Option<f64> {
        if !self.source_order.is_empty() {
            return self.source_order.iter().find_map(|&product| {
                self.product_diagnostic(product, lat, lon, GroundPolicy::default(), false)
                    .and_then(|sample| sample.dsm_elevation_m)
            });
        }
        for local in &self.local_surfaces {
            if let Some(ground) = &local.ground
                && let (Some(height), Some(ground_height)) =
                    (local.height.nearest(lat, lon), ground.nearest(lat, lon))
            {
                return Some((height + ground_height) as f64 + ground.source.vertical_offset_m);
            }
        }
        if let Some(surface) = &self.public_fallback {
            return surface.dsm_elevation_m(lat, lon);
        }

        let (x, y) = self.frame.forward(lat, lon);
        self.obstruction
            .iter()
            .zip(&self.ground)
            .find_map(|(obstruction, ground)| {
                let (column, row) = obstruction.cell_at(x, y)?;
                let height = obstruction.get(column, row)?;
                let (ground_column, ground_row) = ground.cell_at(x, y)?;
                let elevation = ground.get(ground_column, ground_row)?;
                Some(f64::from(elevation) + height)
            })
    }

    /// Evaluates the surface overlay at a WGS84 point, distinguishing between a
    /// valid measured height, a NODATA cell inside the raster footprint, and
    /// a point that lies outside the raster footprint entirely.
    pub fn sample_obstruction_height(&self, lat: f64, lon: f64) -> SurfaceSample {
        self.sample_obstruction_height_with_policy(lat, lon, GroundPolicy::default())
    }

    pub fn sample_obstruction_height_with_policy(
        &self,
        lat: f64,
        lon: f64,
        policy: GroundPolicy,
    ) -> SurfaceSample {
        if !self.source_order.is_empty() {
            if let Some(sample) = self.ordered_diagnostic_at(lat, lon, policy, true) {
                return SurfaceSample::Measured(sample.obstruction_height_m);
            }
            let (x, y) = self.frame.forward(lat, lon);
            let inside = self.source_order.iter().any(|product| match *product {
                SurfaceProduct::Supplied(index) => self
                    .local_surfaces
                    .get(index)
                    .is_some_and(|local| local.height.source.bounds.contains(lat, lon)),
                SurfaceProduct::Native(index) => self
                    .obstruction
                    .get(index)
                    .is_some_and(|raster| raster.cell_at(x, y).is_some()),
            });
            return if inside {
                SurfaceSample::MissingData
            } else {
                SurfaceSample::OutsideFootprint
            };
        }
        let mut local_inside = false;
        for local in &self.local_surfaces {
            local_inside |= local.height.source.bounds.contains(lat, lon);
            if let Some(height) = local.height.nearest(lat, lon) {
                return SurfaceSample::Measured(height as f64);
            }
        }
        if let Some(surface) = &self.public_fallback {
            match surface.sample_obstruction_height_with_policy(lat, lon, policy) {
                SurfaceSample::Measured(height) => return SurfaceSample::Measured(height),
                SurfaceSample::MissingData => local_inside = true,
                SurfaceSample::OutsideFootprint => {}
            }
        }
        let (x, y) = self.frame.forward(lat, lon);
        let mut inside_footprint = local_inside;
        for (raster, support) in self.obstruction.iter().zip(&self.support) {
            if let Some((column, row)) = raster.cell_at(x, y) {
                inside_footprint = true;
                if let Some(height) = raster.get(column, row)
                    && let Some(cell) = support.get(column, row)
                    && support::rejection(cell, raster.resolution_m, policy).is_none()
                {
                    return SurfaceSample::Measured(height);
                }
            }
        }
        if inside_footprint {
            SurfaceSample::MissingData
        } else {
            SurfaceSample::OutsideFootprint
        }
    }

    /// Raw diagnostic sample, optionally requiring policy acceptance. Scans
    /// acquisitions in their retained order without combining their planes.
    fn diagnostic_at(
        &self,
        lat: f64,
        lon: f64,
        policy: GroundPolicy,
        usable_only: bool,
    ) -> Option<MeasuredSurface> {
        if !self.source_order.is_empty() {
            return self.ordered_diagnostic_at(lat, lon, policy, usable_only);
        }
        for local in &self.local_surfaces {
            if let Some(height) = local.height.nearest(lat, lon) {
                return Some(MeasuredSurface {
                    obstruction_height_m: height as f64,
                    dsm_elevation_m: local.ground.as_ref().and_then(|ground| {
                        ground.nearest(lat, lon).map(|elevation| {
                            height as f64 + elevation as f64 + ground.source.vertical_offset_m
                        })
                    }),
                    origin: SurfaceOrigin::SuppliedRaster,
                    support: None,
                });
            }
        }
        if let Some(fallback) = &self.public_fallback
            && let Some(sample) = fallback.diagnostic_at(lat, lon, policy, usable_only)
        {
            return Some(sample);
        }
        let (x, y) = self.frame.forward(lat, lon);
        self.obstruction
            .iter()
            .zip(&self.support)
            .zip(&self.ground)
            .find_map(|((raster, support), ground)| {
                let (column, row) = raster.cell_at(x, y)?;
                let height = raster.get(column, row)?;
                let evidence =
                    SupportDiagnostic::new(support.get(column, row)?, raster.resolution_m, policy);
                if usable_only && evidence.rejection.is_some() {
                    return None;
                }
                let dsm_elevation_m = ground
                    .cell_at(x, y)
                    .and_then(|(col, row)| ground.get(col, row))
                    .map(|ground| f64::from(ground) + height);
                Some(MeasuredSurface {
                    obstruction_height_m: height,
                    dsm_elevation_m,
                    origin: SurfaceOrigin::NativeLidar,
                    support: Some(evidence),
                })
            })
    }

    fn support_at(&self, lat: f64, lon: f64, policy: GroundPolicy) -> Option<SupportDiagnostic> {
        if !self.source_order.is_empty() {
            return self
                .ordered_diagnostic_at(lat, lon, policy, true)
                .or_else(|| self.ordered_diagnostic_at(lat, lon, policy, false))
                .and_then(|sample| sample.support);
        }
        // Supplied data has no native return evidence. Do not attach unrelated
        // fallback counts to a valid registered surface.
        if self
            .local_surfaces
            .iter()
            .any(|local| local.height.nearest(lat, lon).is_some())
        {
            return None;
        }
        if let Some(fallback) = &self.public_fallback
            && let Some(evidence) = fallback.support_at(lat, lon, policy)
        {
            return Some(evidence);
        }
        let (x, y) = self.frame.forward(lat, lon);
        self.obstruction
            .iter()
            .zip(&self.support)
            .find_map(|(raster, support)| {
                let (col, row) = raster.cell_at(x, y)?;
                let mut evidence =
                    SupportDiagnostic::new(support.get(col, row)?, raster.resolution_m, policy);
                if raster.get(col, row).is_none() && evidence.rejection.is_none() {
                    evidence.rejection = Some(SupportRejection::MissingHeight);
                }
                Some(evidence)
            })
    }

    /// Raw reconstructed height for the diagnostic map layer, including legacy
    /// estimates; it does not select RF clutter or confer policy acceptance.
    pub fn diagnostic_obstruction_height_m(&self, lat: f64, lon: f64) -> Option<f64> {
        self.diagnostic_at(lat, lon, GroundPolicy::default(), false)
            .map(|sample| sample.obstruction_height_m)
    }

    /// Obstruction height usable under the default conservative policy.
    pub fn obstruction_height_m(&self, lat: f64, lon: f64) -> Option<f64> {
        match self.sample_obstruction_height(lat, lon) {
            SurfaceSample::Measured(height) => Some(height),
            _ => None,
        }
    }

    /// Diagnostic non-bare LiDAR return share at one WGS84 point.
    ///
    /// `None` where nothing was tallied — no LiDAR here, or an acquisition that
    /// never classified its ground — and the caller keeps the categorical
    /// density its land-cover class implies.
    pub fn sample_density(&self, lat: f64, lon: f64) -> Option<u8> {
        if !self.source_order.is_empty() {
            let product = self.source_order.iter().find(|&&product| {
                self.product_diagnostic(product, lat, lon, GroundPolicy::default(), true)
                    .is_some()
            })?;
            return match *product {
                SurfaceProduct::Supplied(_) => None,
                SurfaceProduct::Native(index) => {
                    let (x, y) = self.frame.forward(lat, lon);
                    let density = self.density.get(index)?;
                    let (col, row) = density.cell_at(x, y)?;
                    density.get(col, row)
                }
            };
        }
        let (x, y) = self.frame.forward(lat, lon);
        self.density.iter().find_map(|raster| {
            let (column, row) = raster.cell_at(x, y)?;
            raster.get(column, row)
        })
    }

    fn decoded_bytes(&self) -> u64 {
        memory::overlay_bytes(self)
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub struct GeoBounds {
    pub west: f64,
    pub south: f64,
    pub east: f64,
    pub north: f64,
}

/// Longitude is circular: `east < west` means the box crosses the antimeridian, and a width of
/// 360 or more covers every longitude.
impl GeoBounds {
    fn longitude_width(self) -> f64 {
        if self.east - self.west >= 360.0 {
            360.0
        } else {
            (self.east - self.west).rem_euclid(360.0)
        }
    }
    /// Antimeridian-aware overlap test (touching edges count as overlap).
    fn intersects(self, other: Self) -> bool {
        let offset = (other.west - self.west).rem_euclid(360.0);
        let width = self.longitude_width();
        let other_width = other.longitude_width();
        self.south <= other.north
            && self.north >= other.south
            && (offset <= width || offset + other_width >= 360.0)
    }
    /// True when `other` lies wholly inside `self`, with a 1e-10 degree slack on the east edge.
    fn contains(self, other: Self) -> bool {
        self.south <= other.south
            && self.north >= other.north
            && (self.longitude_width() >= 360.0
                || (other.west - self.west).rem_euclid(360.0) + other.longitude_width()
                    <= self.longitude_width() + 1e-10)
    }
}

#[derive(Clone, Debug)]
struct CachedSurface {
    surface: Arc<PreparedOverlay>,
    bytes: u64,
    last_used: u64,
}

#[derive(Default)]
struct SurfaceMemoryCache {
    entries: HashMap<String, CachedSurface>,
    bytes: u64,
    clock: u64,
    display_revision: Option<&'static AtomicU64>,
}

/// Decoded-surface LRU bounded by bytes, not entry count. Always reached through the `SURFACES`
/// mutex.
impl SurfaceMemoryCache {
    /// Returns the surface and marks it most recently used.
    fn get(&mut self, key: &str) -> Option<Arc<PreparedOverlay>> {
        let entry = self.entries.get_mut(key)?;
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        MEMORY_HITS.fetch_add(1, Ordering::Relaxed);
        Some(entry.surface.clone())
    }

    fn insert(&mut self, key: String, surface: Arc<PreparedOverlay>) {
        memory::track_overlay(&surface);
        let own_bytes = self
            .bytes
            .saturating_sub(self.entries.get(&key).map_or(0, |old| old.bytes))
            .saturating_add(surface.decoded_bytes());
        let limit = if DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed) {
            crate::engine::decoded_memory::allowance(own_bytes)
        } else {
            decoded_cache_limit()
        };
        self.insert_with_limit(key, surface, limit);
    }

    /// Evicts least-recently-used entries until under `limit_bytes`, but never the last one, so a
    /// single oversized surface stays resident. Bumps the display revision only when the set of
    /// resident surfaces actually changed (re-inserting the same `Arc` does not).
    fn insert_with_limit(&mut self, key: String, surface: Arc<PreparedOverlay>, limit_bytes: u64) {
        let mut changed = true;
        if let Some(previous) = self.entries.remove(&key) {
            changed = !Arc::ptr_eq(&previous.surface, &surface);
            self.bytes = self.bytes.saturating_sub(previous.bytes);
        }
        self.clock = self.clock.wrapping_add(1);
        let bytes = surface.decoded_bytes();
        self.bytes = self.bytes.saturating_add(bytes);
        self.entries.insert(
            key,
            CachedSurface {
                surface,
                bytes,
                last_used: self.clock,
            },
        );
        let retired = self.evict_to_limit(limit_bytes);
        changed |= !retired.is_empty();
        if changed && let Some(revision) = self.display_revision {
            revision.fetch_add(1, Ordering::Release);
        }
    }

    fn trim_candidates(
        &mut self,
        limit_bytes: u64,
        candidates: Vec<(String, u64)>,
    ) -> Vec<CachedSurface> {
        let retired = self.evict_candidates(limit_bytes, candidates);
        if !retired.is_empty()
            && let Some(revision) = self.display_revision
        {
            revision.fetch_add(1, Ordering::Release);
        }
        retired
    }

    fn evict_to_limit(&mut self, limit_bytes: u64) -> Vec<CachedSurface> {
        if self.bytes <= limit_bytes {
            return Vec::new();
        }
        let mut candidates = self.eviction_candidates();
        candidates.sort_unstable_by_key(|(_, stamp)| *stamp);
        self.evict_candidates(limit_bytes, candidates)
    }

    fn eviction_candidates(&self) -> Vec<(String, u64)> {
        self.entries
            .iter()
            .map(|(key, entry)| (key.clone(), entry.last_used))
            .collect()
    }

    fn evict_candidates(
        &mut self,
        limit_bytes: u64,
        candidates: Vec<(String, u64)>,
    ) -> Vec<CachedSurface> {
        let mut retired = Vec::new();
        for (key, stamp) in candidates {
            if self.bytes <= limit_bytes || self.entries.len() <= 1 {
                break;
            }
            if self
                .entries
                .get(&key)
                .is_some_and(|entry| entry.last_used == stamp)
                && let Some(removed) = self.entries.remove(&key)
            {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
                retired.push(removed);
            }
        }
        retired
    }

    fn intersecting(&mut self, bounds: GeoBounds) -> Vec<Arc<PreparedOverlay>> {
        let mut surfaces = Vec::new();
        for entry in self.entries.values_mut() {
            if entry.surface.bounds().intersects(bounds) {
                self.clock = self.clock.wrapping_add(1);
                entry.last_used = self.clock;
                MEMORY_HITS.fetch_add(1, Ordering::Relaxed);
                surfaces.push(entry.surface.clone());
            }
        }
        surfaces
    }
}

#[derive(Clone)]
struct SurfaceDescriptor {
    key: String,
    directory: PathBuf,
    bounds: GeoBounds,
    frame: geometry::LocalFrame,
    dsm_source: Option<DsmSource>,
    catalog_source_id: Option<String>,
    catalog_revision: Option<[u8; 32]>,
    resolution_m: f64,
    coverage_ring: Vec<(f64, f64)>,
    coverage_rings: Vec<Vec<(f64, f64)>>,
    request_kind: Option<SurfaceRequestKind>,
    attribution: CoverageAttribution,
    disk_bytes: u64,
    support_summary: SupportSummary,
    source_complete: bool,
    content_digest: Option<[u8; 32]>,
    fingerprint: Option<u64>,
    has_supplied_surfaces: bool,
    validated_inventory: Option<[u8; 32]>,
}

#[derive(Default)]
struct SurfaceIndex {
    root: Option<PathBuf>,
    entries: Vec<SurfaceDescriptor>,
    scanned: bool,
}

#[derive(Clone, Debug)]
pub struct DsmCacheStatus {
    pub support_summary: SupportSummary,
    pub decoded_surfaces: usize,
    pub decoded_bytes: u64,
    pub decoded_limit_bytes: u64,
    pub indexed_surfaces: usize,
    pub link_surfaces: usize,
    pub blob_surfaces: usize,
    pub unclassified_surfaces: usize,
    pub disk_link_bytes: u64,
    pub disk_blob_bytes: u64,
    pub disk_context_bytes: u64,
    pub disk_unclassified_bytes: u64,
    pub memory_hits: u64,
    pub disk_hits: u64,
    pub coverage_reuses: u64,
    pub builds: u64,
    pub failures: u64,
    pub last_event: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SurfaceRequestKind {
    Link,
    Blob,
}

/// Footprint areas (m^2) used to split a surface's disk bytes between link corridors, node
/// blobs and the extra context margin. All zero for manifests that predate attribution.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
struct CoverageAttribution {
    link_area_m2: f64,
    blob_area_m2: f64,
    context_area_m2: f64,
}

#[derive(Debug, Serialize, Deserialize)]
struct SurfaceManifest {
    format: u32,
    origin_lat: f64,
    origin_lon: f64,
    /// Bearing the frame's axes are turned to, in radians clockwise from north.
    /// Surfaces written before link corridors were path-aligned are north-up and
    /// omit it, so it defaults to zero — which is exactly the frame they were
    /// built in.
    #[serde(default)]
    bearing_rad: f64,
    resolution_m: f64,
    source_details: Vec<surface_extract::SourceDetail>,
    product_identity: [u8; 32],
    acquisition_ids: Vec<String>,
    /// Fraction of required corridor/footprint probes covered by LiDAR. Older
    /// complete-only caches omit this, so it remains optional on read.
    #[serde(default)]
    lidar_coverage_fraction: Option<f64>,
    #[serde(default)]
    catalog_complete: bool,
    #[serde(default)]
    preparation_report: PreparationReport,
    /// Height-above-ground rasters, and the decimated bare earth aligned with
    /// them. Read back in lockstep, so the two lists are the same length.
    obstruction_files: Vec<String>,
    ground_files: Vec<String>,
    /// Diagnostic return-density planes aligned with `obstruction_files`.
    /// Surfaces built before this metadata was stored omit them.
    #[serde(default)]
    density_files: Vec<String>,
    support_files: Vec<String>,
    support_summary: SupportSummary,
    #[serde(default)]
    supplied_surfaces: Vec<remote::SuppliedManifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    source_order: Vec<SurfaceProduct>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    remote_selection: Option<[u8; 32]>,
    #[serde(default)]
    dsm_source: Option<DsmSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    catalog_revision: Option<[u8; 32]>,
    #[serde(default)]
    coverage_ring: Vec<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    coverage_rings: Vec<Vec<(f64, f64)>>,
    #[serde(default)]
    request_kind: Option<SurfaceRequestKind>,
    #[serde(default)]
    attribution: CoverageAttribution,
    #[serde(default)]
    bounds: Option<GeoBounds>,
    /// Persisted ordering digest and content fingerprint so preflight checks can
    /// validate node surface revisions without decoding and hashing every raster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ordering_digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    payload_identity: Option<[u8; 32]>,
}

#[derive(Clone, Debug, Default)]
struct CachedIndexSummary {
    data_revision: u64,
    decoded_revision: u64,
    support_summary: SupportSummary,
    decoded_surfaces: usize,
    decoded_bytes: u64,
    decoded_limit_bytes: u64,
    indexed_surfaces: usize,
    link_surfaces: usize,
    blob_surfaces: usize,
    unclassified_surfaces: usize,
    disk_link_bytes: u64,
    disk_blob_bytes: u64,
    disk_context_bytes: u64,
    disk_unclassified_bytes: u64,
}

static LAST_STATUS_SUMMARY: LazyLock<Mutex<CachedIndexSummary>> =
    LazyLock::new(|| Mutex::new(CachedIndexSummary::default()));

/// How surface requests were answered so far in this process. Cheap enough to
/// read around every task, unlike [`cache_status`].
pub struct ReuseCounters {
    pub memory_hits: u64,
    pub disk_hits: u64,
    /// Answered by a larger cached surface covering the requested area.
    pub area_reuses: u64,
    pub builds: u64,
    pub failures: u64,
}

pub fn reuse_counters() -> ReuseCounters {
    ReuseCounters {
        memory_hits: MEMORY_HITS.load(Ordering::Relaxed),
        disk_hits: DISK_HITS.load(Ordering::Relaxed),
        area_reuses: COVERAGE_REUSES.load(Ordering::Relaxed),
        builds: BUILDS.load(Ordering::Relaxed),
        failures: FAILURES.load(Ordering::Relaxed),
    }
}

/// Snapshot of cache sizes and counters for the status UI. Never blocks on the cache locks: when
/// a build holds them it serves the last summary with live counters, so it is safe on the UI
/// thread. The per-entry totals are only recomputed when a revision counter moved.
pub fn cache_status() -> DsmCacheStatus {
    let current_data_rev = DATA_REVISION.load(Ordering::Acquire);
    let current_decoded_rev = DECODED_DISPLAY_REVISION.load(Ordering::Acquire);

    if let (Ok(cache), Ok(index)) = (SURFACES.try_lock(), INDEX.try_lock()) {
        let mut summary = LAST_STATUS_SUMMARY
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if summary.data_revision != current_data_rev
            || summary.decoded_revision != current_decoded_rev
            || summary.indexed_surfaces != index.entries.len()
        {
            let indexed_surfaces = index.entries.len();
            let link_surfaces = index
                .entries
                .iter()
                .filter(|entry| entry.request_kind == Some(SurfaceRequestKind::Link))
                .count();
            let blob_surfaces = index
                .entries
                .iter()
                .filter(|entry| entry.request_kind == Some(SurfaceRequestKind::Blob))
                .count();
            let unclassified_surfaces = indexed_surfaces - link_surfaces - blob_surfaces;
            let mut disk_link_bytes = 0;
            let mut disk_blob_bytes = 0;
            let mut disk_context_bytes = 0;
            let mut disk_unclassified_bytes = 0;
            let mut support_summary = SupportSummary::default();
            for entry in &index.entries {
                support_summary.add(&entry.support_summary);
                let (link, blob, context, unclassified) =
                    attributed_disk_bytes(entry.disk_bytes, entry.attribution);
                disk_link_bytes += link;
                disk_blob_bytes += blob;
                disk_context_bytes += context;
                disk_unclassified_bytes += unclassified;
            }
            *summary = CachedIndexSummary {
                data_revision: current_data_rev,
                decoded_revision: current_decoded_rev,
                support_summary,
                decoded_surfaces: cache.entries.len(),
                decoded_bytes: cache.bytes,
                decoded_limit_bytes: decoded_cache_limit(),
                indexed_surfaces,
                link_surfaces,
                blob_surfaces,
                unclassified_surfaces,
                disk_link_bytes,
                disk_blob_bytes,
                disk_context_bytes,
                disk_unclassified_bytes,
            };
        } else {
            summary.decoded_surfaces = cache.entries.len();
            summary.decoded_bytes = cache.bytes;
            summary.decoded_limit_bytes = decoded_cache_limit();
        }
    }

    let summary = LAST_STATUS_SUMMARY
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    DsmCacheStatus {
        support_summary: summary.support_summary,
        decoded_surfaces: summary.decoded_surfaces,
        decoded_bytes: summary.decoded_bytes,
        decoded_limit_bytes: summary.decoded_limit_bytes,
        indexed_surfaces: summary.indexed_surfaces,
        link_surfaces: summary.link_surfaces,
        blob_surfaces: summary.blob_surfaces,
        unclassified_surfaces: summary.unclassified_surfaces,
        disk_link_bytes: summary.disk_link_bytes,
        disk_blob_bytes: summary.disk_blob_bytes,
        disk_context_bytes: summary.disk_context_bytes,
        disk_unclassified_bytes: summary.disk_unclassified_bytes,
        memory_hits: MEMORY_HITS.load(Ordering::Relaxed),
        disk_hits: DISK_HITS.load(Ordering::Relaxed),
        coverage_reuses: COVERAGE_REUSES.load(Ordering::Relaxed),
        builds: BUILDS.load(Ordering::Relaxed),
        failures: FAILURES.load(Ordering::Relaxed),
        last_event: LAST_EVENT
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone(),
    }
}

/// Splits `bytes` proportionally by area into `(link, blob, context, unclassified)`. Entries
/// without usable attribution land wholly in `unclassified`. Rounding remainder goes to context.
fn attributed_disk_bytes(bytes: u64, attribution: CoverageAttribution) -> (u64, u64, u64, u64) {
    let total = attribution.link_area_m2 + attribution.blob_area_m2 + attribution.context_area_m2;
    if !total.is_finite() || total <= 0.0 {
        return (0, 0, 0, bytes);
    }
    let link = ((bytes as f64 * attribution.link_area_m2 / total).round() as u64).min(bytes);
    let blob = ((bytes as f64 * attribution.blob_area_m2 / total).round() as u64)
        .min(bytes.saturating_sub(link));
    let used = link + blob;
    let context = bytes - used;
    (link, blob, context, 0)
}

/// Counts changes to the persistent surface index (a new surface, or changed content). Re-indexing
/// a surface already known does not move it, so downstream caches keyed on it stay valid.
pub fn data_revision() -> u64 {
    DATA_REVISION.load(Ordering::Relaxed)
}

/// Decoded insertion/replacement/eviction revision for cache-only map renderers.
/// Reading this counter never locks, decodes or acquires a native surface.
pub fn decoded_display_revision() -> u64 {
    DECODED_DISPLAY_REVISION.load(Ordering::Acquire)
}

/// Indexes lightweight manifests so cache status and map visibility are ready
/// before the first propagation request. Raster pixels remain lazily decoded.
pub fn initialize_cache_index() {
    ensure_surface_index();
}

/// Spawns background indexing for persistent manifests so cache status and map
/// visibility are ready off the UI thread. Calls `on_complete` upon finish.
pub fn initialize_cache_index_async(on_complete: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .name("dsm-cache-index".to_string())
        .spawn(move || {
            ensure_surface_index();
            on_complete();
        })
        .expect("could not spawn LiDAR cache index thread");
}

/// Reconstructed LiDAR height and its evidence. A rejected estimate remains
/// visible here; it must not be presented as policy-usable measured clutter.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct MeasuredSurface {
    /// Above-ground obstruction height, `max(DSM - DTM, 0)`. This is the number
    /// that can replace categorical clutter when `support.rejection` is absent.
    pub obstruction_height_m: f64,
    /// Absolute DSM elevation, for display alongside the DEM.
    pub dsm_elevation_m: Option<f64>,
    pub origin: SurfaceOrigin,
    /// Native return evidence is absent for supplied DSM/DTM rasters.
    pub support: Option<SupportDiagnostic>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfaceOrigin {
    NativeLidar,
    SuppliedRaster,
}

impl MeasuredSurface {
    pub fn policy_usable(&self) -> bool {
        self.origin == SurfaceOrigin::SuppliedRaster
            || self
                .support
                .is_some_and(|support| support.rejection.is_none())
    }

    pub fn evidence_description(&self) -> String {
        self.support.map_or_else(
            || "Supplied DSM/DTM raster; usable under both ground policies. Native ground classification, return counts and source distances are not available.".into(),
            |support| support.to_string(),
        )
    }
}

/// Reconstructed surface and support at one point, from decoded memory only.
///
/// Cache-only by design: this backs a hover readout, so it must never trigger a
/// catalog query or a point-cloud download. A `None` means "nothing prepared
/// here with a numeric height", not "no obstruction".
pub fn cached_surface_at(lat: f64, lon: f64) -> Option<MeasuredSurface> {
    cached_surface_at_with_settings(lat, lon, &crate::engine::propagation::settings())
}

pub fn cached_surface_at_with_policy(
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<MeasuredSurface> {
    let mut settings = crate::engine::propagation::settings();
    settings.itm_dsm.ground_policy = policy;
    cached_surface_at_with_settings(lat, lon, &settings)
}

/// Memory-only diagnostic selection using one caller's policy and registered
/// pair priority. Native public cache inspection remains shared.
pub fn cached_surface_at_with_settings(
    lat: f64,
    lon: f64,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<MeasuredSurface> {
    let policy = settings.itm_dsm.ground_policy;
    // A degenerate box is enough; surfaces are indexed by their own extent and
    // the intersection test is inclusive.
    let overlays = cached_overlays_for_bounds_with_settings(
        GeoBounds {
            west: lon,
            south: lat,
            east: lon,
            north: lat,
        },
        settings,
    );
    // A rejected preferred acquisition must not hide usable older evidence.
    overlays
        .iter()
        .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, true))
        .or_else(|| {
            overlays
                .iter()
                .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, false))
        })
}

/// Includes evidence for cells lacking a numeric obstruction (for example a
/// roof with missing classified ground). Memory-only, like the hover sampler.
pub fn cached_support_at_with_policy(
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<SupportDiagnostic> {
    let mut settings = crate::engine::propagation::settings();
    settings.itm_dsm.ground_policy = policy;
    cached_support_at_with_settings(lat, lon, &settings)
}

/// Native evidence only; valid supplied raster products have no native counts.
pub fn cached_support_at_with_settings(
    lat: f64,
    lon: f64,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<SupportDiagnostic> {
    let policy = settings.itm_dsm.ground_policy;
    let overlays = cached_overlays_for_bounds_with_settings(
        GeoBounds {
            west: lon,
            east: lon,
            south: lat,
            north: lat,
        },
        settings,
    );
    if let Some(sample) = overlays
        .iter()
        .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, true))
        .or_else(|| {
            overlays
                .iter()
                .find_map(|overlay| overlay.diagnostic_at(lat, lon, policy, false))
        })
    {
        return sample.support;
    }
    overlays
        .iter()
        .find_map(|overlay| overlay.support_at(lat, lon, policy))
}

/// Returns only decoded in-memory surfaces that intersect a map tile.
///
/// Map rendering and hover diagnostics call this path, so a miss must stay a
/// miss: it may not acquire the decode lock or read a raster from disk.
pub fn cached_overlays_for_bounds(bounds: GeoBounds) -> Vec<Arc<PreparedOverlay>> {
    cached_overlays_for_bounds_with_settings(bounds, &crate::engine::propagation::settings())
}

/// Clones decoded handles and eager identities without I/O or payload hashing.
pub fn cached_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Vec<Arc<PreparedOverlay>> {
    let mut overlays: Vec<_> = frozen_local_surfaces(settings)
        .into_iter()
        .filter_map(|local| {
            let b = local.height.source.bounds;
            let extent = GeoBounds {
                west: b.west,
                south: b.south,
                east: b.east,
                north: b.north,
            };
            if !extent.intersects(bounds) {
                return None;
            }
            // Content was hashed at import/restore, before the raster entered the store.
            let ordering_digest = local.height.digest;
            // Approximate east-west cell size, only used to rank this raster against LiDAR crops.
            let resolution_m = (extent.east - extent.west)
                * 111320.
                * ((extent.north + extent.south) * 0.5)
                    .to_radians()
                    .cos()
                    .abs()
                / local.height.source.width as f64;
            Some(Arc::new(
                PreparedOverlay {
                    local_surfaces: vec![local],
                    source_order: Vec::new(),
                    public_fallback: None,
                    source_details: Vec::new(),
                    ordering_digest,
                    fingerprint: 0,
                    remote_selection: None,
                    disk_identity: None,
                    frame: geometry::LocalFrame::centered(
                        (extent.north + extent.south) * 0.5,
                        (extent.east + extent.west) * 0.5,
                    ),
                    bounds: extent,
                    dsm_source: None,
                    catalog_source_id: None,
                    catalog_revision: None,
                    resolution_m,
                    coverage_ring: Vec::new(),
                    coverage_rings: Vec::new(),
                    request_kind: None,
                    attribution: CoverageAttribution::default(),
                    obstruction: Vec::new(),
                    ground: Vec::new(),
                    density: Vec::new(),
                    support: Vec::new(),
                    support_summary: SupportSummary::default(),
                    acquisition_ids: Vec::new(),
                    catalog_complete: true,
                    catalog_footprint_fraction: None,
                    preparation_report: PreparationReport::default(),
                }
                .with_fingerprint(),
            ))
        })
        .collect();
    overlays.extend(
        SURFACES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .intersecting(bounds),
    );
    order_overlays(&mut overlays);
    overlays
}

/// Cache-only map composition, with native link corridors below blob surfaces.
///
/// Stable partitioning preserves supplied raster priority and the existing
/// resolution/geometry order within each group. Renderers fill uncovered cells
/// from later overlays, so links still supply gaps and extend beyond blobs.
pub fn cached_display_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Vec<Arc<PreparedOverlay>> {
    let mut overlays = cached_overlays_for_bounds_with_settings(bounds, settings);
    order_display_overlays(&mut overlays);
    overlays
}

/// Restores intersecting persisted surfaces for map rendering, without acquiring
/// source data. Worker-only: manifest indexing and surface decoding perform I/O.
/// Retained surfaces obey the existing decoded-byte and overlay-count ceilings.
pub fn load_cached_display_overlays_for_bounds_with_settings(
    bounds: GeoBounds,
    settings: &crate::engine::propagation::PropagationSettings,
    keep_running: impl Fn() -> bool,
) -> Option<Vec<Arc<PreparedOverlay>>> {
    if !keep_running() {
        return None;
    }
    ensure_surface_index();
    let mut descriptors: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .filter(|entry| entry.bounds.intersects(bounds))
        .cloned()
        .collect();
    descriptors.sort_by(|a, b| {
        (a.request_kind == Some(SurfaceRequestKind::Link))
            .cmp(&(b.request_kind == Some(SurfaceRequestKind::Link)))
            .then_with(|| a.resolution_m.total_cmp(&b.resolution_m))
            .then_with(|| geo_bounds_area(a.bounds).total_cmp(&geo_bounds_area(b.bounds)))
            .then_with(|| a.key.cmp(&b.key))
    });
    enum Candidate {
        Resident(Arc<PreparedOverlay>),
        Stored(Box<SurfaceDescriptor>),
    }
    let mut candidates: Vec<_> = cached_overlays_for_bounds_with_settings(bounds, settings)
        .into_iter()
        .map(Candidate::Resident)
        .collect();
    candidates.extend(descriptors.into_iter().map(Box::new).map(Candidate::Stored));
    // A resident link must not spend the allowance before a disk-only blob.
    candidates.sort_by_key(|candidate| match candidate {
        Candidate::Resident(surface)
            if surface
                .local_surfaces
                .iter()
                .any(|local| local.pair.is_some()) =>
        {
            0
        }
        Candidate::Resident(surface) => {
            1 + u8::from(surface.request_kind == Some(SurfaceRequestKind::Link))
        }
        Candidate::Stored(descriptor) => {
            1 + u8::from(descriptor.request_kind == Some(SurfaceRequestKind::Link))
        }
    });
    let limit = decoded_cache_limit().min(surface_extract::memory::available());
    let mut overlays = Vec::new();
    let mut bytes = 0_u64;
    for candidate in candidates {
        if !keep_running() {
            return None;
        }
        if bytes >= limit || overlays.len() >= MAX_CONTEXT_OVERLAYS {
            break;
        }
        let surface = match candidate {
            Candidate::Resident(surface) => Some(surface),
            Candidate::Stored(descriptor) => {
                surface_extract::memory::with_available(limit.saturating_sub(bytes), || {
                    load_descriptor_if(&descriptor, &keep_running)
                })
            }
        };
        if let Some(surface) = surface {
            if overlays
                .iter()
                .any(|existing| Arc::ptr_eq(existing, &surface))
            {
                continue;
            }
            let next_bytes = bytes.saturating_add(surface.decoded_bytes());
            if next_bytes > limit {
                continue;
            }
            bytes = next_bytes;
            overlays.push(surface);
        }
    }
    if !keep_running() {
        return None;
    }
    order_overlays(&mut overlays);
    order_display_overlays(&mut overlays);
    Some(overlays)
}

fn order_display_overlays(overlays: &mut [Arc<PreparedOverlay>]) {
    overlays.sort_by_key(|overlay| {
        overlay.request_kind == Some(SurfaceRequestKind::Link)
            && !overlay
                .local_surfaces
                .iter()
                .any(|local| local.pair.is_some())
    });
}

/// Propagation and hover use this precedence: supplied rasters by list priority, then finest cells,
/// corridor before blob, smallest footprint, then stable geometry/content. Missing cells continue
/// through the remaining crops. No cache insertion or hash-map order matters.
fn overlay_order(a: &PreparedOverlay, b: &PreparedOverlay) -> std::cmp::Ordering {
    let kind = |surface: &PreparedOverlay| match surface.request_kind {
        Some(SurfaceRequestKind::Link) => 0,
        Some(SurfaceRequestKind::Blob) => 1,
        None => 2,
    };
    let local_priority = |surface: &PreparedOverlay| {
        surface
            .local_surfaces
            .iter()
            .find(|local| local.pair.is_some())
            .map_or(usize::MAX, |local| local.priority)
    };
    local_priority(a)
        .cmp(&local_priority(b))
        .then_with(|| a.resolution_m.total_cmp(&b.resolution_m))
        .then_with(|| kind(a).cmp(&kind(b)))
        .then_with(|| geo_bounds_area(a.bounds).total_cmp(&geo_bounds_area(b.bounds)))
        .then_with(|| a.frame.origin_lat.total_cmp(&b.frame.origin_lat))
        .then_with(|| a.frame.origin_lon.total_cmp(&b.frame.origin_lon))
        .then_with(|| a.frame.bearing_rad.total_cmp(&b.frame.bearing_rad))
        .then_with(|| a.bounds.west.total_cmp(&b.bounds.west))
        .then_with(|| a.bounds.south.total_cmp(&b.bounds.south))
        .then_with(|| a.bounds.east.total_cmp(&b.bounds.east))
        .then_with(|| a.bounds.north.total_cmp(&b.bounds.north))
        .then_with(|| a.ordering_digest.cmp(&b.ordering_digest))
}

fn order_overlays(overlays: &mut Vec<Arc<PreparedOverlay>>) {
    overlays.sort_by(|a, b| overlay_order(a, b));
    overlays.dedup_by(|a, b| Arc::ptr_eq(a, b));
}

/// Preserve the composition boundary's stable precedence without cloning an
/// already ordered overlay list. Adjacent repeated Arcs use the existing
/// deduplication path as well.
fn ordered_overlays(overlays: &[Arc<PreparedOverlay>]) -> Cow<'_, [Arc<PreparedOverlay>]> {
    if overlays
        .windows(2)
        .all(|pair| !overlay_order(&pair[0], &pair[1]).is_gt() && !Arc::ptr_eq(&pair[0], &pair[1]))
    {
        Cow::Borrowed(overlays)
    } else {
        let mut ordered = overlays.to_vec();
        order_overlays(&mut ordered);
        Cow::Owned(ordered)
    }
}

fn same_prepared_area(a: &PreparedOverlay, b: &PreparedOverlay) -> bool {
    a.dsm_source == b.dsm_source
        && a.catalog_source_id == b.catalog_source_id
        && a.catalog_revision == b.catalog_revision
        && a.resolution_m == b.resolution_m
        && a.request_kind == b.request_kind
        && a.coverage_ring == b.coverage_ring
        && a.coverage_rings == b.coverage_rings
        && a.frame.origin_lat == b.frame.origin_lat
        && a.frame.origin_lon == b.frame.origin_lon
        && a.frame.bearing_rad == b.frame.bearing_rad
}

/// Scans the surface store's manifests once per cache root and then returns immediately. Does
/// directory I/O on the first call, so keep it off the UI thread (see
/// [`initialize_cache_index_async`]). Skips directories from other algorithm versions and
/// manifests that fail validation; they are treated as cache misses.
fn ensure_surface_index() {
    let Some(root) = cache::Store::Surfaces.path() else {
        return;
    };
    {
        let index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        if index.root.as_ref() == Some(&root) && index.scanned {
            return;
        }
    }
    let mut scanned_entries = Vec::new();
    if let Ok(directories) = std::fs::read_dir(&root) {
        for directory in directories.flatten() {
            let key = directory.file_name().to_string_lossy().into_owned();
            if !key.starts_with(&format!("itm-v{ALGORITHM_VERSION}-")) {
                continue;
            }
            let path = directory.path();
            let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
            let manifest: Option<SurfaceManifest> = read_manifest_bytes(&path.join("surface.json"))
                .and_then(|bytes| serde_json::from_slice(&bytes).ok());
            if let Some(manifest) = manifest
                && manifest.format == SURFACE_FORMAT
                && manifest.valid_selection()
                && (!manifest.support_files.is_empty() || !manifest.supplied_surfaces.is_empty())
                && manifest.support_files.len() == manifest.obstruction_files.len()
                && manifest.ground_files.len() == manifest.obstruction_files.len()
                && let Some(bounds) = manifest.bounds
            {
                let disk_bytes = directory_size(&path);
                let frame = geometry::LocalFrame::aligned(
                    manifest.origin_lat,
                    manifest.origin_lon,
                    manifest.bearing_rad,
                );
                let has_supplied_surfaces = !manifest.supplied_surfaces.is_empty();
                let validated_inventory = manifest.payload_identity.and_then(|expected| {
                    let inventory = crate::engine::link_cache::metadata_inventory(&path, &|| true)?;
                    (manifest.payload_file_identity(&path) == Some(expected)).then_some(inventory)
                });
                scanned_entries.push(SurfaceDescriptor {
                    key,
                    directory: path,
                    bounds,
                    frame,
                    dsm_source: manifest.dsm_source,
                    catalog_source_id: manifest.catalog_source_id.clone(),
                    catalog_revision: manifest.catalog_revision,
                    resolution_m: manifest.resolution_m,
                    coverage_ring: manifest.coverage_ring,
                    coverage_rings: manifest.coverage_rings,
                    request_kind: manifest.request_kind,
                    attribution: manifest.attribution,
                    disk_bytes,
                    content_digest: manifest.ordering_digest,
                    fingerprint: manifest.fingerprint,
                    has_supplied_surfaces,
                    validated_inventory,
                    source_complete: manifest.catalog_complete
                        && manifest.preparation_report.complete(),
                    support_summary: manifest.support_summary,
                });
            }
        }
    }
    let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
    if index.root.as_ref() == Some(&root) && index.scanned {
        return;
    }
    index.root = Some(root);
    index.entries = scanned_entries;
    index.scanned = true;
    DATA_REVISION.fetch_add(1, Ordering::Release);
}

fn index_surface(key: &str, directory: &Path, surface: &PreparedOverlay) {
    clear_uncovered_for_surface(key, surface.bounds());
    let Some(root) = cache::Store::Surfaces.path() else {
        return;
    };
    let mut index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
    if index.root.as_ref() != Some(&root) {
        index.root = Some(root);
        index.entries.clear();
        index.scanned = false;
    }
    if index_surface_into(&mut index, key, directory, surface) {
        DATA_REVISION.fetch_add(1, Ordering::Relaxed);
    }
}

/// Adds or refreshes the descriptor for `key`. Returns true when the index changed in a way that
/// should move [`data_revision`]: a new surface, or known content replaced by different content.
fn index_surface_into(
    index: &mut SurfaceIndex,
    key: &str,
    directory: &Path,
    surface: &PreparedOverlay,
) -> bool {
    let mut changed = false;
    if let Some(entry) = index.entries.iter_mut().find(|entry| entry.key == key) {
        if entry
            .content_digest
            .is_some_and(|digest| digest != surface.ordering_digest)
        {
            changed = true;
        }
        entry.content_digest = Some(surface.ordering_digest);
        entry.fingerprint = Some(surface.cache_fingerprint());
        entry.has_supplied_surfaces = !surface.local_surfaces.is_empty();
        entry.validated_inventory = surface
            .disk_identity
            .as_ref()
            .map(|(_, identity)| *identity);
        entry.directory = directory.to_path_buf();
        entry.bounds = surface.bounds();
        entry.frame = surface.frame;
        entry.dsm_source = surface.dsm_source;
        entry.catalog_source_id = surface.catalog_source_id.clone();
        entry.catalog_revision = surface.catalog_revision;
        entry.resolution_m = surface.resolution_m;
        entry.coverage_ring = surface.coverage_ring.clone();
        entry.coverage_rings = surface.coverage_rings.clone();
        entry.request_kind = surface.request_kind;
        entry.attribution = surface.attribution;
        entry.disk_bytes = directory_size(directory);
        entry.source_complete = surface.catalog_complete && surface.preparation_report.complete();
        entry.support_summary = surface.support_summary.clone();
    } else {
        index.entries.push(SurfaceDescriptor {
            key: key.to_string(),
            directory: directory.to_path_buf(),
            bounds: surface.bounds(),
            frame: surface.frame,
            dsm_source: surface.dsm_source,
            catalog_source_id: surface.catalog_source_id.clone(),
            catalog_revision: surface.catalog_revision,
            resolution_m: surface.resolution_m,
            coverage_ring: surface.coverage_ring.clone(),
            coverage_rings: surface.coverage_rings.clone(),
            request_kind: surface.request_kind,
            attribution: surface.attribution,
            disk_bytes: directory_size(directory),
            support_summary: surface.support_summary.clone(),
            content_digest: Some(surface.ordering_digest),
            fingerprint: Some(surface.cache_fingerprint()),
            has_supplied_surfaces: !surface.local_surfaces.is_empty(),
            validated_inventory: surface
                .disk_identity
                .as_ref()
                .map(|(_, identity)| *identity),
            source_complete: surface.catalog_complete && surface.preparation_report.complete(),
        });
        // Only a surface the index had never seen changes what the model will
        // answer, and so only that may invalidate anything downstream.
        //
        // This runs on cache hits too -- `lookup` and `load_or_build` both
        // re-index a surface they just read back from disk. Re-indexing a
        // known surface must therefore not move the revision: the revision is
        // still useful to map layers and diagnostics, but coverage caching is
        // intentionally independent of unrelated surface preparation.
        changed = true;
    }
    changed
}

/// Returns a compatible cached surface only when it contains the complete
/// requested preparation polygon. Partial intersections are still composed at
/// profile evaluation time, but are not treated as complete: doing so would
/// silently turn an uncovered part of a link back into categorical clutter.
fn covering_surface(request: &PairRequest, policy: ReusePolicy) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    ensure_surface_index();
    let exact_key = surface_key_for(request);
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    let requested_bounds = bounds_for_rings(&rings, &frame)?;
    let mut candidates: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .entries
        .iter()
        .filter(|entry| {
            entry.key != exact_key
                && (matches!(policy, ReusePolicy::Partial) || entry.source_complete)
                && entry.bounds.contains(requested_bounds)
        })
        .cloned()
        .collect();
    // Polygon proofs can be more expensive than metadata checks. Do not hold
    // the shared index lock while proving coverage.
    candidates
        .retain(|entry| descriptor_covers(entry, request, &requested_rings, requested_bounds));
    // Prefer the smallest containing area, keeping broad node surfaces hot for
    // requests that genuinely need their full extent.
    candidates.sort_by(|left, right| {
        geo_bounds_area(left.bounds)
            .total_cmp(&geo_bounds_area(right.bounds))
            .then_with(|| left.key.cmp(&right.key))
    });
    let surface = candidates.iter().find_map(|candidate| {
        load_descriptor(candidate).filter(|surface| policy.accepts(surface))
    })?;
    COVERAGE_REUSES.fetch_add(1, Ordering::Relaxed);
    set_last_event(format!(
        "Reused a compatible cached LiDAR area covering {}",
        request.label
    ));
    Some(surface)
}

fn descriptor_covers(
    entry: &SurfaceDescriptor,
    request: &PairRequest,
    requested_rings: &[Vec<(f64, f64)>],
    requested_bounds: GeoBounds,
) -> bool {
    entry.dsm_source == Some(request.dsm_source)
        && entry.catalog_source_id == request.catalog_source_id
        && entry.catalog_revision == request.catalog_revision
        && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6
        && entry.bounds.contains(requested_bounds)
        && coverage_contains(&entry.coverage_ring, &entry.coverage_rings, requested_rings)
}

/// Returns the decoded surface for an indexed descriptor, reading it from disk if needed. Decodes
/// are serialized by `DECODE_LOCK` and the memory cache is re-checked after taking it, so
/// concurrent callers decode a given surface once.
fn load_descriptor(descriptor: &SurfaceDescriptor) -> Option<Arc<PreparedOverlay>> {
    load_descriptor_if(descriptor, &|| true)
}

fn load_descriptor_if(
    descriptor: &SurfaceDescriptor,
    keep_running: &impl Fn() -> bool,
) -> Option<Arc<PreparedOverlay>> {
    if !keep_running() {
        return None;
    }
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&descriptor.key)
    {
        return Some(surface);
    }
    let _decode = DECODE_LOCK
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if !keep_running() {
        return None;
    }
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .get(&descriptor.key)
    {
        return Some(surface);
    }
    let surface = Arc::new(load_surface(&descriptor.directory)?);
    index_surface(&descriptor.key, &descriptor.directory, &surface);
    DISK_HITS.fetch_add(1, Ordering::Relaxed);
    SURFACES
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .insert(descriptor.key.clone(), surface.clone());
    Some(surface)
}

fn ring_to_wgs84(ring: &[(f64, f64)], frame: &geometry::LocalFrame) -> Vec<(f64, f64)> {
    ring.iter()
        .map(|(x, y)| {
            let (lat, lon) = frame.inverse(*x, *y);
            (lon, lat)
        })
        .collect()
}

fn geo_bounds_area(bounds: GeoBounds) -> f64 {
    bounds.longitude_width() * (bounds.north - bounds.south).abs()
}

/// Even-odd point-in-polygon on a closed `(lon, lat)` ring; points on the boundary (within 1e-9
/// degrees) count as inside. Rings need at least four points (three plus the closing one).
fn point_in_ring_inclusive(ring: &[(f64, f64)], point: (f64, f64)) -> bool {
    if ring.len() < 4 {
        return false;
    }
    // Shift each ring longitude to within 180 degrees of the point so antimeridian rings work.
    let unwrap_lon = |lon: f64| point.0 + (lon - point.0 + 540.0).rem_euclid(360.0) - 180.0;
    let (px, py) = point;
    let mut inside = false;
    for edge in ring.windows(2) {
        let (ax, ay) = (unwrap_lon(edge[0].0), edge[0].1);
        let (bx, by) = (unwrap_lon(edge[1].0), edge[1].1);
        let cross = (px - ax) * (by - ay) - (py - ay) * (bx - ax);
        let on_segment = cross.abs() <= 1e-9 * (bx - ax).hypot(by - ay)
            && px >= ax.min(bx) - 1e-9
            && px <= ax.max(bx) + 1e-9
            && py >= ay.min(by) - 1e-9
            && py <= ay.max(by) + 1e-9;
        if on_segment {
            return true;
        }
        if (ay > py) != (by > py) {
            let intersection_x = (bx - ax) * (py - ay) / (by - ay) + ax;
            if px < intersection_x {
                inside = !inside;
            }
        }
    }
    inside
}

/// Persist the full footprint only for multi-part products, preserving existing
/// single-ring selection identities and manifest compatibility.
fn multipart_coverage(
    rings: &[Vec<(f64, f64)>],
    frame: &geometry::LocalFrame,
) -> Vec<Vec<(f64, f64)>> {
    if rings.len() > 1 {
        rings
            .iter()
            .map(|ring| ring_to_wgs84(ring, frame))
            .collect()
    } else {
        Vec::new()
    }
}

/// Each requested polygon must fit one known prepared polygon. Bounding boxes
/// and vertices alone cannot prove coverage across gaps or concave boundaries.
/// This deliberately makes no claim about unions of separate partial products.
fn coverage_contains(
    first: &[(f64, f64)],
    all: &[Vec<(f64, f64)>],
    requested: &[Vec<(f64, f64)>],
) -> bool {
    // Includes every point-in-ring edge visit as well as intersection work.
    // Complex imported footprints fail closed and retain exact-key reuse.
    let mut work = 65_536_usize;
    !requested.is_empty()
        && requested.iter().all(|ring| {
            if all.is_empty() {
                ring_contains_ring(first, ring, &mut work)
            } else {
                all.iter()
                    .any(|prepared| ring_contains_ring(prepared, ring, &mut work))
            }
        })
}

fn ring_contains_ring(prepared: &[(f64, f64)], requested: &[(f64, f64)], work: &mut usize) -> bool {
    let spend = |work: &mut usize, count: usize| {
        if let Some(left) = work.checked_sub(count) {
            *work = left;
            true
        } else {
            *work = 0;
            false
        }
    };
    if prepared.len() < 4
        || requested.len() < 4
        || prepared.first() != prepared.last()
        || requested.first() != requested.last()
        || !spend(work, prepared.len().saturating_mul(requested.len()))
        || !requested
            .iter()
            .all(|&point| point_in_ring_inclusive(prepared, point))
    {
        return false;
    }
    // Split each requested edge at every prepared boundary crossing and test
    // every open interval. This also catches exits through concave vertices,
    // where a proper-crossing-only test would miss an uncovered interval.
    let reference = requested[0].0;
    let unwrap = |p: (f64, f64)| {
        (
            reference + (p.0 - reference + 540.0).rem_euclid(360.0) - 180.0,
            p.1,
        )
    };
    let cross = |a: (f64, f64), b: (f64, f64)| a.0 * b.1 - a.1 * b.0;
    let sub = |a: (f64, f64), b: (f64, f64)| (a.0 - b.0, a.1 - b.1);
    for edge in requested.windows(2) {
        let a = unwrap(edge[0]);
        let delta = sub(unwrap(edge[1]), a);
        let length2 = delta.0 * delta.0 + delta.1 * delta.1;
        if length2 == 0.0 {
            continue;
        }
        let mut cuts = vec![0.0, 1.0];
        if !spend(work, prepared.len()) {
            return false;
        }
        for boundary in prepared.windows(2) {
            let c = unwrap(boundary[0]);
            let side = sub(unwrap(boundary[1]), c);
            let offset = sub(c, a);
            let denominator = cross(delta, side);
            if denominator != 0.0 {
                let t = cross(offset, side) / denominator;
                let u = cross(offset, delta) / denominator;
                if (0.0..=1.0).contains(&t) && (0.0..=1.0).contains(&u) {
                    cuts.push(t);
                }
            } else if cross(offset, delta).abs() <= f64::EPSILON * length2 {
                // Collinear boundary ends are cuts too.
                for point in boundary {
                    let offset = sub(unwrap(*point), a);
                    let t = (offset.0 * delta.0 + offset.1 * delta.1) / length2;
                    if (0.0..=1.0).contains(&t) {
                        cuts.push(t);
                    }
                }
            }
        }
        cuts.sort_by(f64::total_cmp);
        if !spend(work, prepared.len().saturating_mul(cuts.len() - 1)) {
            return false;
        }
        if cuts.windows(2).any(|range| {
            let t = (range[0] + range[1]) * 0.5;
            !point_in_ring_inclusive(prepared, (a.0 + t * delta.0, a.1 + t * delta.1))
        }) {
            return false;
        }
    }
    true
}

pub(crate) fn set_last_event(message: impl Into<String>) {
    *LAST_EVENT
        .write()
        .unwrap_or_else(|error| error.into_inner()) = message.into();
}

/// A node as the surface layer needs to see it.
///
/// The display name travels with the identity so that every log line, status
/// message, and download the surface layer produces can name the node the way
/// the user named it. IDs and coordinates stay for cache identity, which is the
/// only thing they are good for.
#[derive(Clone, Debug)]
pub struct Site {
    pub id: crate::graph::models::NodeId,
    pub name: String,
    pub lat: f64,
    pub lon: f64,
}

impl Site {
    /// A resolved profile already carries the node's active name, so this never
    /// has to fall back to the ID.
    pub fn new(node: &crate::graph::models::ResolvedNodeProfile) -> Self {
        Self {
            id: node.id,
            name: node.name.clone(),
            lat: node.lat,
            lon: node.lon,
        }
    }
}

/// Prepares the bounded four-connected land-cover component containing a node.
/// Returns `None` when the option is disabled or public LiDAR is unavailable;
/// callers then retain their categorical clutter profile unchanged.
pub fn prepare_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    // Polygonization is memory-only, but `blob_request` makes sure the
    // containing NLCD tile is decoded before asking for the component.
    prepare(&blob_request(site, land_cover)?)
}

/// Prepares a narrow DSM/DTM strip for one link. The caller must invoke this
/// only after the existing FSPL reachability gate accepts the unordered pair.
pub fn prepare_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    prepare(&link_request(a, b)?)
}

/// Worker-only disk reuse; a cache miss never resolves a public catalog.
pub fn restore_cached_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    lookup_public(&link_request(a, b)?)
}

/// Worker-only disk reuse for the selected bounded clutter component.
pub fn restore_cached_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    land_cover.load_cached_tile_for_point(site.lat, site.lon);
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    lookup_public(&blob_request_for(site, footprints, &settings.itm_dsm))
}

/// Memory-only compatibility lookup for a whole corridor, including configured
/// supplied rasters and already-decoded native fallback. It performs no disk I/O,
/// catalog resolution, or acquisition. Workers that need disk restoration use
/// [`restore_cached_link`]; calculation consumers retain a [`SurfaceContext`]
/// so narrowed corridors, supplied handles, and settings stay frozen.
pub fn cached_link(a: &Site, b: &Site) -> Option<Arc<PreparedOverlay>> {
    lookup(&link_request(a, b)?)
}

/// Memory-only lookup for a node's clutter component. Like [`cached_link`], it never downloads,
/// and returns `None` when blobs are off or the land-cover footprint is not already loaded.
pub fn cached_node_blob(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<Arc<PreparedOverlay>> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    // Deliberately without `fetch_tile_for_point`: a lookup must not download.
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    lookup(&blob_request_for(site, footprints, &settings.itm_dsm))
}

/// Stable cache-key input for the prepared surface a coverage node can use.
/// A missing surface is distinct from any prepared surface, but surfaces for
/// unrelated nodes do not affect this value.
pub fn node_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> u64 {
    node_surface_revision_with_settings(site, land_cover, &crate::engine::propagation::settings())
}

/// Returns 0 when no surface is available for the node (nothing cached, or the feature is off).
/// Cache-only: it plans against what is already stored and never acquires data.
pub fn node_surface_revision_with_settings(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
) -> u64 {
    let cancel = Arc::new(AtomicBool::new(false));
    SurfacePlan::cached(
        std::slice::from_ref(site),
        &[],
        land_cover,
        settings,
        &cancel,
    )
    .prepare(&cancel, false)
    .map(|context| context.node_revision(site))
    .unwrap_or(0)
}

#[derive(Clone)]
struct CachedSurfaceMeta {
    key: String,
    arc_ptr: Option<usize>,
    dsm_source: Option<DsmSource>,
    catalog_source_id: Option<String>,
    catalog_revision: Option<[u8; 32]>,
    resolution_m: f64,
    request_kind: Option<SurfaceRequestKind>,
    frame: geometry::LocalFrame,
    bounds: GeoBounds,
    coverage_ring: Vec<(f64, f64)>,
    coverage_rings: Vec<Vec<(f64, f64)>>,
    ordering_digest: [u8; 32],
    fingerprint: u64,
}

impl CachedSurfaceMeta {
    fn from_descriptor(descriptor: &SurfaceDescriptor) -> Option<Self> {
        if descriptor.has_supplied_surfaces {
            return None;
        }
        let expected = descriptor.validated_inventory?;
        let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
        if crate::engine::link_cache::metadata_inventory(&descriptor.directory, &|| true)
            != Some(expected)
        {
            return None;
        }
        Some(Self {
            key: descriptor.key.clone(),
            arc_ptr: None,
            dsm_source: descriptor.dsm_source,
            catalog_source_id: descriptor.catalog_source_id.clone(),
            catalog_revision: descriptor.catalog_revision,
            resolution_m: descriptor.resolution_m,
            request_kind: descriptor.request_kind,
            frame: descriptor.frame,
            bounds: descriptor.bounds,
            coverage_ring: descriptor.coverage_ring.clone(),
            coverage_rings: descriptor.coverage_rings.clone(),
            ordering_digest: descriptor.content_digest?,
            fingerprint: descriptor.fingerprint?,
        })
    }

    fn from_overlay(key: String, surface: &Arc<PreparedOverlay>) -> Option<Self> {
        if !surface.local_surfaces.is_empty() {
            return None;
        }
        Some(Self {
            key,
            arc_ptr: Some(Arc::as_ptr(surface) as usize),
            dsm_source: surface.dsm_source,
            catalog_source_id: surface.catalog_source_id.clone(),
            catalog_revision: surface.catalog_revision,
            resolution_m: surface.resolution_m,
            request_kind: surface.request_kind,
            frame: surface.frame,
            bounds: surface.bounds,
            coverage_ring: surface.coverage_ring.clone(),
            coverage_rings: surface.coverage_rings.clone(),
            ordering_digest: surface.ordering_digest,
            fingerprint: surface.cache_fingerprint(),
        })
    }

    fn same_area(&self, other: &Self) -> bool {
        self.dsm_source == other.dsm_source
            && self.catalog_source_id == other.catalog_source_id
            && self.catalog_revision == other.catalog_revision
            && self.resolution_m == other.resolution_m
            && self.request_kind == other.request_kind
            && self.coverage_ring == other.coverage_ring
            && self.coverage_rings == other.coverage_rings
            && self.frame.origin_lat == other.frame.origin_lat
            && self.frame.origin_lon == other.frame.origin_lon
            && self.frame.bearing_rad == other.frame.bearing_rad
    }

    fn cmp_overlay_order(&self, other: &Self) -> std::cmp::Ordering {
        let kind = |meta: &Self| match meta.request_kind {
            Some(SurfaceRequestKind::Link) => 0,
            Some(SurfaceRequestKind::Blob) => 1,
            None => 2,
        };
        self.resolution_m
            .total_cmp(&other.resolution_m)
            .then_with(|| kind(self).cmp(&kind(other)))
            .then_with(|| geo_bounds_area(self.bounds).total_cmp(&geo_bounds_area(other.bounds)))
            .then_with(|| self.frame.origin_lat.total_cmp(&other.frame.origin_lat))
            .then_with(|| self.frame.origin_lon.total_cmp(&other.frame.origin_lon))
            .then_with(|| self.frame.bearing_rad.total_cmp(&other.frame.bearing_rad))
            .then_with(|| self.bounds.west.total_cmp(&other.bounds.west))
            .then_with(|| self.bounds.south.total_cmp(&other.bounds.south))
            .then_with(|| self.bounds.east.total_cmp(&other.bounds.east))
            .then_with(|| self.bounds.north.total_cmp(&other.bounds.north))
            .then_with(|| self.ordering_digest.cmp(&other.ordering_digest))
            .then_with(|| self.key.cmp(&other.key))
    }
}

/// Ensures LiDAR source catalogs and the on-disk surface manifest index are loaded on a worker
/// before parallel cache preflight checks run.
pub(crate) fn warm_cached_surface_index() {
    crate::engine::lidar::sources::ensure_loaded_on_worker();
    ensure_surface_index();
}

/// Outcome of checking whether a node already has a usable measured-surface
/// state for coverage preflight without decoding persisted rasters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CachedNodeSurfaceStatus {
    /// Measured node surfaces are off/invalid, or no land-cover footprint can
    /// be formed (outside NLCD with no WorldCover, or empty footprint on a
    /// complete tile). Revision 0 is final and reusable in preflight.
    NoSurfaceNeeded,
    /// Clutter footprints exist, but online discovery already confirmed
    /// `NoAcquisitionCoverage` under the current catalog configuration in
    /// this session. Revision 0 is reusable in preflight until invalidated.
    ConfirmedUncovered,
    /// A prepared measured surface exists with this non-zero revision.
    Measured(u64),
    /// A measured surface may still be obtainable (downloadable NLCD tile not
    /// yet loaded, or clutter footprints exist without a cached surface or
    /// confirmed absence of coverage).
    NeedsPreparation,
}

impl CachedNodeSurfaceStatus {
    pub fn revision(self) -> u64 {
        match self {
            Self::Measured(revision) => revision,
            Self::NoSurfaceNeeded | Self::ConfirmedUncovered | Self::NeedsPreparation => 0,
        }
    }

    pub fn is_fallback_without_surface(self) -> bool {
        matches!(self, Self::ConfirmedUncovered | Self::NeedsPreparation)
    }
}

type UncoveredSurfaceKey = (Option<PathBuf>, String, String);

static UNCOVERED_SURFACES: LazyLock<Mutex<lru::LruCache<UncoveredSurfaceKey, GeoBounds>>> =
    LazyLock::new(|| {
        Mutex::new(lru::LruCache::new(
            std::num::NonZeroUsize::new(2048).expect("non-zero cache capacity"),
        ))
    });

fn uncovered_surface_key(request: &PairRequest) -> UncoveredSurfaceKey {
    let expanded = expanded_for_miss(request);
    (
        cache::Store::Surfaces.path(),
        surface_key_for(request),
        cache::catalog_key(&expanded),
    )
}

fn uncovered_surface_file_key(key: &UncoveredSurfaceKey) -> String {
    cache::uncovered_surface_file_key(&key.1, &key.2)
}

fn is_confirmed_uncovered(request: &PairRequest) -> bool {
    let key = uncovered_surface_key(request);
    if UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .peek(&key)
        .is_some()
    {
        return true;
    }
    let file_key = uncovered_surface_file_key(&key);
    let Some(record) = cache::load_uncovered_surface(&file_key) else {
        return false;
    };
    if record.surface_key != key.1 {
        return false;
    }
    let bounds = GeoBounds {
        west: record.bounds[0],
        south: record.bounds[1],
        east: record.bounds[2],
        north: record.bounds[3],
    };
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(key, bounds);
    true
}

fn record_uncovered_surface(request: &PairRequest) {
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return;
    };
    let key = uncovered_surface_key(request);
    let file_key = uncovered_surface_file_key(&key);
    let recorded_unix_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    cache::store_uncovered_surface(
        &file_key,
        &cache::UncoveredSurfaceRecord {
            format: cache::UNCOVERED_SURFACE_FORMAT_VERSION,
            surface_key: key.1.clone(),
            bounds: [bounds.west, bounds.south, bounds.east, bounds.north],
            recorded_unix_secs,
        },
    );
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .put(key, bounds);
}

fn clear_uncovered_for_surface_key(exact_key: &str) {
    let current_root = cache::Store::Surfaces.path();
    {
        let mut cache = UNCOVERED_SURFACES.lock().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<_> = cache
            .iter()
            .filter(|(key, _)| key.0 == current_root && key.1 == exact_key)
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            cache.pop(&key);
        }
    }
    cache::remove_uncovered_surfaces_matching(|record| record.surface_key == exact_key);
}

fn clear_uncovered_for_surface(surface_key: &str, bounds: GeoBounds) {
    let current_root = cache::Store::Surfaces.path();
    {
        let mut cache = UNCOVERED_SURFACES.lock().unwrap_or_else(|e| e.into_inner());
        let stale: Vec<_> = cache
            .iter()
            .filter(|(key, entry_bounds)| {
                key.0 == current_root && (key.1 == surface_key || entry_bounds.intersects(bounds))
            })
            .map(|(key, _)| key.clone())
            .collect();
        for key in stale {
            cache.pop(&key);
        }
    }
    cache::remove_uncovered_surfaces_matching(|record| {
        let entry_bounds = GeoBounds {
            west: record.bounds[0],
            south: record.bounds[1],
            east: record.bounds[2],
            north: record.bounds[3],
        };
        record.surface_key == surface_key || entry_bounds.intersects(bounds)
    });
}

/// Clears session-level and persisted confirmed-uncovered LiDAR records so explicit
/// recalculation retries LiDAR discovery.
pub fn clear_uncovered_surfaces() {
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
    cache::clear_uncovered_surfaces();
}

#[cfg(test)]
pub(crate) fn clear_uncovered_surfaces_memory_only() {
    UNCOVERED_SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

/// Computes `node_revision` for cached coverage validation without decoding or hashing LiDAR
/// rasters when persisted manifests already record `ordering_digest` and `fingerprint`.
///
/// Falls back to `node_surface_revision_with_settings` for legacy manifests, supplied rasters, or
/// crowded intersections approaching `MAX_CONTEXT_OVERLAYS` / `decoded_cache_limit()`.
pub fn cached_node_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> u64 {
    cached_node_surface_status(site, land_cover, settings, cancel).revision()
}

/// Classifies a node's cached measured-surface status for coverage preflight
/// without decoding persisted rasters.
pub fn cached_node_surface_status(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
) -> CachedNodeSurfaceStatus {
    if cancel.load(Ordering::Relaxed) {
        return CachedNodeSurfaceStatus::NeedsPreparation;
    }
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
        || !geometry::valid_coordinate(site.lat, site.lon)
    {
        return CachedNodeSurfaceStatus::NoSurfaceNeeded;
    }
    warm_cached_surface_index();
    let _settings = crate::engine::propagation::enter_settings_snapshot(settings.clone());
    land_cover.load_cached_tile_for_point(site.lat, site.lon);
    let footprint_complete = land_cover
        .loaded_tile_for_point(site.lat, site.lon)
        .is_some_and(|tile| tile.get_pixel(site.lat, site.lon) != 0);
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return if footprint_complete || !land_cover.can_fetch_tile_for_point(site.lat, site.lon) {
            CachedNodeSurfaceStatus::NoSurfaceNeeded
        } else {
            CachedNodeSurfaceStatus::NeedsPreparation
        };
    }
    let request = blob_request_for(site, footprints, &settings.itm_dsm);
    if request.validate().is_err() {
        return CachedNodeSurfaceStatus::NoSurfaceNeeded;
    }
    let revision = if !settings.itm_dsm.local_surfaces.is_empty() {
        node_surface_revision_with_settings(site, land_cover, settings)
    } else {
        cached_blob_surface_revision(site, land_cover, settings, &request)
    };
    if revision != 0 {
        CachedNodeSurfaceStatus::Measured(revision)
    } else if is_confirmed_uncovered(&request) {
        CachedNodeSurfaceStatus::ConfirmedUncovered
    } else {
        CachedNodeSurfaceStatus::NeedsPreparation
    }
}

fn cached_blob_surface_revision(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
    settings: &crate::engine::propagation::PropagationSettings,
    request: &PairRequest,
) -> u64 {
    let exact_key = surface_key_for(request);
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return 0;
    };
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();

    let memory_entries: Vec<(String, Arc<PreparedOverlay>)> = {
        let cache = SURFACES.lock().unwrap_or_else(|error| error.into_inner());
        cache
            .entries
            .iter()
            .filter(|(key, entry)| {
                *key == &exact_key
                    || (entry.surface.bounds.intersects(bounds)
                        && entry.surface.dsm_source == Some(request.dsm_source)
                        && entry.surface.catalog_source_id == request.catalog_source_id
                        && entry.surface.catalog_revision == request.catalog_revision
                        && (entry.surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6)
            })
            .map(|(key, entry)| (key.clone(), entry.surface.clone()))
            .collect()
    };

    let descriptors: Vec<SurfaceDescriptor> = {
        let index = INDEX.lock().unwrap_or_else(|error| error.into_inner());
        index
            .entries
            .iter()
            .filter(|entry| {
                entry.key == exact_key
                    || (entry.bounds.intersects(bounds)
                        && entry.dsm_source == Some(request.dsm_source)
                        && entry.catalog_source_id == request.catalog_source_id
                        && entry.catalog_revision == request.catalog_revision
                        && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6)
            })
            .cloned()
            .collect()
    };

    if descriptors.len() > MAX_CONTEXT_OVERLAYS
        || descriptors
            .iter()
            .map(|descriptor| descriptor.disk_bytes)
            .sum::<u64>()
            > decoded_cache_limit() / 6
    {
        return node_surface_revision_with_settings(site, land_cover, settings);
    }

    let mut memory_by_key: HashMap<String, CachedSurfaceMeta> = HashMap::new();
    for (key, surface) in &memory_entries {
        let Some(meta) = CachedSurfaceMeta::from_overlay(key.clone(), surface) else {
            return node_surface_revision_with_settings(site, land_cover, settings);
        };
        memory_by_key.insert(key.clone(), meta);
    }

    let mut descriptor_by_key: HashMap<String, CachedSurfaceMeta> = HashMap::new();
    for descriptor in &descriptors {
        if let Some(meta) = CachedSurfaceMeta::from_descriptor(descriptor) {
            descriptor_by_key.insert(descriptor.key.clone(), meta);
        } else if !memory_by_key.contains_key(&descriptor.key) {
            // Legacy manifest or supplied surface without persisted digest/fingerprint.
            return node_surface_revision_with_settings(site, land_cover, settings);
        }
    }

    let has_exact_indexed_or_memory =
        memory_by_key.contains_key(&exact_key) || descriptor_by_key.contains_key(&exact_key);
    if !has_exact_indexed_or_memory
        && cache::Store::Surfaces
            .path()
            .is_some_and(|root| root.join(&exact_key).join("surface.json").is_file())
    {
        return node_surface_revision_with_settings(site, land_cover, settings);
    }

    let covering_meta =
        if !memory_by_key.contains_key(&exact_key) && !descriptor_by_key.contains_key(&exact_key) {
            let mut covering: Vec<&SurfaceDescriptor> = descriptors
                .iter()
                .filter(|entry| {
                    entry.key != exact_key
                        && descriptor_covers(entry, request, &requested_rings, bounds)
                })
                .collect();
            covering.sort_by(|left, right| {
                geo_bounds_area(left.bounds)
                    .total_cmp(&geo_bounds_area(right.bounds))
                    .then_with(|| left.key.cmp(&right.key))
            });
            covering.first().and_then(|entry| {
                memory_by_key
                    .get(&entry.key)
                    .or_else(|| descriptor_by_key.get(&entry.key))
                    .cloned()
            })
        } else {
            None
        };

    let found_meta = memory_by_key
        .get(&exact_key)
        .or_else(|| descriptor_by_key.get(&exact_key))
        .cloned()
        .or(covering_meta);

    let mut merged: Vec<CachedSurfaceMeta> = Vec::new();
    for meta in memory_by_key.values().chain(
        descriptor_by_key
            .values()
            .filter(|meta| !memory_by_key.contains_key(&meta.key)),
    ) {
        if found_meta
            .as_ref()
            .is_some_and(|found| found.same_area(meta))
        {
            continue;
        }
        merged.push(meta.clone());
    }
    if let Some(found) = found_meta {
        merged.push(found);
    }

    merged.sort_by(CachedSurfaceMeta::cmp_overlay_order);
    let mut deduplicated: Vec<CachedSurfaceMeta> = Vec::with_capacity(merged.len());
    for meta in merged {
        let duplicate = deduplicated.last().is_some_and(|prev| {
            prev.key == meta.key || (prev.arc_ptr.is_some() && prev.arc_ptr == meta.arc_ptr)
        });
        if !duplicate {
            deduplicated.push(meta);
        }
    }

    deduplicated
        .iter()
        .filter(|meta| meta.bounds.intersects(bounds))
        .fold(0_u64, |revision, meta| {
            revision.rotate_left(7) ^ meta.fingerprint
        })
}

/// Builds a whole-corridor request. The terminals are put in a canonical order (southernmost,
/// then westernmost, first) so `a -> b` and `b -> a` share one cache key; heights are zero because the surface is
/// independent of antenna height and frequency.
fn request(
    label: String,
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    request_over_spans(
        label,
        a,
        b,
        half_width_m,
        clutter_footprints,
        settings,
        vec![(0.0, 1.0)],
    )
}

/// [`request`] for a corridor only part of whose ground is wanted.
///
/// `corridor_spans` are fractions along `a` → `b` *as given*. They are flipped
/// with the terminals when those are reordered, so a caller measures them
/// against its own pair and never has to know about the canonical ordering.
#[allow(clippy::too_many_arguments)]
fn request_over_spans(
    label: String,
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
    corridor_spans: Vec<(f64, f64)>,
) -> PairRequest {
    let flipped =
        a.1.total_cmp(&b.1)
            .then_with(|| a.2.total_cmp(&b.2))
            .is_gt();
    let (a, b) = if flipped { (b, a) } else { (a, b) };
    let corridor_spans = if flipped {
        reversed_spans(&corridor_spans)
    } else {
        corridor_spans
    };
    let distance_m = crate::engine::terrain::haversine_distance_m(a.1, a.2, b.1, b.2);
    PairRequest {
        label,
        corridor_spans,
        a: Terminal {
            node_id: a.0,
            name: String::new(),
            lat: a.1,
            lon: a.2,
            height_agl_m: 0.0,
        },
        b: Terminal {
            node_id: b.0,
            name: String::new(),
            lat: b.1,
            lon: b.2,
            height_agl_m: 0.0,
        },
        // Frequency does not affect a DSM/DTM extraction.
        distance_m,
        dsm_source: settings.dsm_source,
        catalog_source_id: settings.catalog_source_id.clone(),
        catalog_revision: crate::engine::lidar::sources::snapshot()
            .catalog
            .request_configuration_id(settings.dsm_source, settings.catalog_source_id.as_deref()),
        corridor_half_width_m: half_width_m,
        // Context belongs to node blobs only. Keeping link corridors at their
        // configured width prevents the node setting from increasing link I/O.
        surface_context_m: if !clutter_footprints.is_empty() {
            settings.surface_context_m
        } else {
            0.0
        },
        dsm_resolution_m: settings.dsm_resolution_m,
        surface_footprints_only: !clutter_footprints.is_empty(),
        clutter_footprints,
    }
}

/// Guards against NaN, non-positive or absurd (over 10,000 km) sizes before they reach geometry
/// or catalog code; `surface_context_m` may be zero.
fn valid_extraction_settings(settings: &crate::engine::propagation::ItmDsmSettings) -> bool {
    [
        settings.dsm_resolution_m,
        settings.link_half_width_m,
        settings.blob_max_range_m,
    ]
    .iter()
    .all(|v| v.is_finite() && *v > 0.0 && *v <= 10_000_000.0)
        && settings.surface_context_m.is_finite()
        && (0.0..=10_000_000.0).contains(&settings.surface_context_m)
}

/// A request with no display label, for tests. Nothing under test reads the
/// label — it only names a request to a user — so this spares every test call
/// site from inventing one.
#[cfg(test)]
fn unlabeled_request(
    a: (String, f64, f64),
    b: (String, f64, f64),
    half_width_m: f64,
    clutter_footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    request(
        String::new(),
        a,
        b,
        half_width_m,
        clutter_footprints,
        settings,
    )
}

/// One node's blob request, given the footprints already polygonized for it.
fn blob_request_for(
    site: &Site,
    footprints: Vec<Vec<(f64, f64)>>,
    settings: &crate::engine::propagation::ItmDsmSettings,
) -> PairRequest {
    // A one-meter center line gives the existing catalog/crop machinery a
    // non-degenerate pair; the connected footprint is the actual query area.
    let (lat, lon) = (site.lat, site.lon);
    let east_m = 1.0 / (111_320.0 * lat.to_radians().cos().abs().max(0.01));
    request(
        format!("clutter around {}", site.name),
        (format!("blob:{lat:.7}:{lon:.7}"), lat, lon),
        (
            format!("blob-edge:{lat:.7}:{lon:.7}"),
            lat,
            geometry::normalize_lon(lon + east_m),
        ),
        1.0,
        footprints,
        settings,
    )
}

/// One node's blob request, or `None` when blobs are off or unavailable here.
///
/// Shares its construction with [`prepare_node_blob`] so a plan describes the
/// same ground the run will ask for. A planner that guessed differently would
/// be worse than none.
fn blob_request(
    site: &Site,
    land_cover: &crate::engine::landcover::LandCoverManager,
) -> Option<PairRequest> {
    if !geometry::valid_coordinate(site.lat, site.lon) {
        return None;
    }
    let settings = crate::engine::propagation::settings();
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.land_cover_blobs
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    land_cover.fetch_tile_for_point(site.lat, site.lon)?;
    let footprints = geometry::terminal_clutter_footprints_radial(
        land_cover,
        &[(site.lat, site.lon)],
        settings.itm_dsm.blob_max_range_m,
    );
    if footprints.is_empty() {
        return None;
    }
    Some(blob_request_for(site, footprints, &settings.itm_dsm))
}

/// Mirrors spans (fractions along a path) for the opposite travel direction, keeping them sorted.
fn reversed_spans(spans: &[(f64, f64)]) -> Vec<(f64, f64)> {
    spans
        .iter()
        .rev()
        .map(|&(from, to)| (1.0 - to, 1.0 - from))
        .collect()
}

/// Compatibility request for a whole corridor. Calculation consumers instead
/// retain a `SurfacePlan`, including its selected spans and settings.
fn link_request(a: &Site, b: &Site) -> Option<PairRequest> {
    link_request_for(
        a,
        b,
        vec![(0.0, 1.0)],
        &crate::engine::propagation::settings(),
    )
}

/// Corridor request for `spans` of a link, or `None` when the coordinates or extraction settings
/// are invalid, the model is not ITM, link corridors are off, or `spans` is empty.
fn link_request_for(
    a: &Site,
    b: &Site,
    spans: Vec<(f64, f64)>,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<PairRequest> {
    if !geometry::valid_coordinate(a.lat, a.lon)
        || !geometry::valid_coordinate(b.lat, b.lon)
        || !valid_extraction_settings(&settings.itm_dsm)
    {
        return None;
    }
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice
        || !settings.itm_dsm.link_corridors
        || spans.is_empty()
    {
        return None;
    }
    Some(request_over_spans(
        format!("link corridor {} <-> {}", a.name, b.name),
        (a.id.to_string(), a.lat, a.lon),
        (b.id.to_string(), b.lat, b.lon),
        settings.itm_dsm.link_half_width_m,
        Vec::new(),
        &settings.itm_dsm,
        spans,
    ))
}

/// A pair whose corridor will be prepared, and how much of it is worth
/// preparing.
#[derive(Clone, Debug)]
pub struct PlannedLink {
    pub a: Site,
    pub b: Site,
    /// Fractions along `a` → `b` whose ground could still obstruct the path,
    /// from [`obstructable_corridor_spans`]. Empty means the path is clear of
    /// everything a surface could find and needs no point cloud at all.
    pub obstructable_spans: Vec<(f64, f64)>,
}

/// A plan together with the nodes each part of it belongs to.
pub struct NetworkPlan {
    pub tiles: crate::engine::lidar::plan::TilePlan,
    /// Nodes owning each request, aligned with `tiles.per_request`.
    pub owners: Vec<Vec<crate::graph::models::NodeId>>,
}

impl NetworkPlan {
    /// How far each node's own ground has arrived, given the tiles fetched so
    /// far. A node owning several requests is only as ready as its least
    /// complete one — a corridor still downloading is not "done" because the
    /// blob beside it finished.
    pub fn node_fractions(
        &self,
        arrived: &std::collections::HashSet<String>,
    ) -> HashMap<crate::graph::models::NodeId, f32> {
        let mut worst: HashMap<crate::graph::models::NodeId, f32> = HashMap::new();
        for (share, nodes) in self.tiles.per_request.iter().zip(&self.owners) {
            let ready = share.fraction_ready(arrived);
            for node in nodes {
                let entry = worst.entry(*node).or_insert(1.0);
                *entry = entry.min(ready);
            }
        }
        worst
    }
}

/// What a whole run will need from the providers, before any of it is fetched.
///
/// `nodes` are the sites whose blobs will be prepared; `links` are the pairs
/// that survived the caller's gates and will get corridors. Reading a plan is
/// cheap — catalogs and octree indexes only, both cached — and it is the only
/// way to answer "how much will this cost" before committing to it.
pub fn plan_network(
    nodes: &[Site],
    links: &[PlannedLink],
    land_cover: &crate::engine::landcover::LandCoverManager,
    cancel: &Arc<AtomicBool>,
) -> Option<NetworkPlan> {
    SurfacePlan::new(
        nodes,
        links,
        land_cover,
        &crate::engine::propagation::settings(),
        cancel,
    )
    .plan(cancel)
}

/// A frozen set of geometry-bound requests. IDs name progress only; positions,
/// orientation, spans, footprints, source and extraction settings own identity.
#[derive(Clone, Debug)]
pub struct SurfacePlan {
    footprint_inputs_complete: bool,
    settings: crate::engine::propagation::PropagationSettings,
    requests: Vec<PairRequest>,
    links: Vec<PlannedLink>,
    owners: Vec<Vec<crate::graph::models::NodeId>>,
    download_generation: u64,
    resolved: Option<Vec<ResolvedSurfaceRequest>>,
    input_error: Option<SurfaceError>,
}

#[derive(Clone, Debug)]
struct ResolvedSurfaceRequest {
    surface: Option<Arc<PreparedOverlay>>,
    cached: Vec<Arc<PreparedOverlay>>,
    resource_limited: bool,
    build: Option<Result<Arc<crate::engine::lidar::plan::RequestPlan>, SurfaceError>>,
}

impl SurfacePlan {
    /// Keep this plan's captured geometry/settings/generation for one coverage
    /// node. Selecting by origin as well as kind avoids reused-ID crossovers.
    pub(crate) fn for_node(&self, site: &Site) -> Self {
        let mut plan = Self {
            settings: self.settings.clone(),
            footprint_inputs_complete: self.footprint_inputs_complete,
            requests: Vec::new(),
            links: Vec::new(),
            owners: Vec::new(),
            download_generation: self.download_generation,
            resolved: self.resolved.as_ref().map(|_| Vec::new()),
            input_error: self.input_error.clone(),
        };
        for (index, (request, owners)) in self.requests.iter().zip(&self.owners).enumerate() {
            if !request.clutter_footprints.is_empty()
                && ((request.a.lat == site.lat && request.a.lon == site.lon)
                    || (request.b.lat == site.lat && request.b.lon == site.lon))
            {
                plan.requests.push(request.clone());
                plan.owners.push(owners.clone());
                if let (Some(out), Some(resolved)) = (&mut plan.resolved, &self.resolved) {
                    out.push(resolved[index].clone());
                }
            }
        }
        plan
    }

    /// Callers may capture Cancel All before earlier terrain/planning work.
    pub fn with_download_generation(mut self, generation: u64) -> Self {
        self.download_generation = generation;
        self
    }
    pub fn new(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
    ) -> Self {
        Self::with_land_cover_policy(nodes, links, land_cover, settings, cancel, true)
    }

    /// Cache-only workers may decode local land cover but never acquire a tile
    /// merely to discover a footprint for a candidate or diagnostic.
    pub fn cached(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
    ) -> Self {
        Self::with_land_cover_policy(nodes, links, land_cover, settings, cancel, false)
    }

    /// Builds the request list: one blob per node (when enabled), then one corridor per link.
    /// Returns an empty plan for non-ITM models and a plan carrying `input_error` for invalid
    /// input. `footprint_inputs_complete` goes false when a node's land-cover tile is not loaded,
    /// so its blob may be missing rather than genuinely empty. Stops early on `cancel`.
    fn with_land_cover_policy(
        nodes: &[Site],
        links: &[PlannedLink],
        land_cover: &crate::engine::landcover::LandCoverManager,
        settings: &crate::engine::propagation::PropagationSettings,
        cancel: &Arc<AtomicBool>,
        acquire_land_cover: bool,
    ) -> Self {
        let mut plan = Self {
            settings: settings.clone(),
            footprint_inputs_complete: true,
            requests: Vec::new(),
            links: links.to_vec(),
            owners: Vec::new(),
            download_generation: crate::engine::download_tracker::current_download_generation(),
            resolved: None,
            input_error: None,
        };
        if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice {
            return plan;
        }
        if nodes
            .iter()
            .chain(links.iter().flat_map(|link| [&link.a, &link.b]))
            .any(|site| !geometry::valid_coordinate(site.lat, site.lon))
            || !valid_extraction_settings(&settings.itm_dsm)
        {
            plan.input_error = Some(geometry::invalid_geometry(
                "invalid LiDAR site or extraction settings",
            ));
            return plan;
        }
        if settings.itm_dsm.land_cover_blobs {
            for site in nodes {
                if cancel.load(Ordering::Relaxed) {
                    break;
                }
                // A snapshot of the footprint is retained along with its settings.
                if acquire_land_cover {
                    land_cover.fetch_tile_for_point(site.lat, site.lon);
                } else {
                    land_cover.load_cached_tile_for_point(site.lat, site.lon);
                }
                plan.footprint_inputs_complete &= land_cover
                    .loaded_tile_for_point(site.lat, site.lon)
                    .is_some_and(|tile| tile.get_pixel(site.lat, site.lon) != 0);
                let footprints = geometry::terminal_clutter_footprints_radial(
                    land_cover,
                    &[(site.lat, site.lon)],
                    settings.itm_dsm.blob_max_range_m,
                );
                if !footprints.is_empty() {
                    plan.requests
                        .push(blob_request_for(site, footprints, &settings.itm_dsm));
                    plan.owners.push(vec![site.id]);
                }
            }
        }
        for link in links {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            if let Some(request) =
                link_request_for(&link.a, &link.b, link.obstructable_spans.clone(), settings)
            {
                plan.requests.push(request);
                plan.owners.push(vec![link.a.id, link.b.id]);
            }
        }
        plan
    }

    /// Freeze cache hits, expanded misses, catalog selection and exact EPT
    /// dependencies once. for_node retains these same entries in coverage jobs.
    /// Worker-only: reads disk and, when `allow_acquisition` and downloads are current, queries
    /// the LiDAR catalog. Idempotent; an already-resolved plan is returned unchanged.
    pub fn resolve(&self, cancel: &Arc<AtomicBool>, allow_acquisition: bool) -> Self {
        self.resolve_with_pin_limit(cancel, allow_acquisition, decoded_cache_limit())
    }

    /// Bounds retained planning rasters on first resolution. An already-frozen
    /// plan preserves its original admission. Construction scratch, metadata
    /// capacity and simultaneous context admission belong to the job allocator.
    pub(crate) fn resolve_with_pin_limit(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        pin_limit: u64,
    ) -> Self {
        if self.resolved.is_some() {
            return self.clone();
        }
        crate::engine::lidar::sources::ensure_loaded_on_worker();
        let mut frozen = self.clone();
        for request in &mut frozen.requests {
            if request.catalog_revision.is_none() {
                request.catalog_revision = crate::engine::lidar::sources::snapshot()
                    .catalog
                    .request_configuration_id(
                        request.dsm_source,
                        request.catalog_source_id.as_deref(),
                    );
            }
        }
        let mut entries = Vec::new();
        let mut shared = HashMap::new();
        let mut pinned = self.resident_graph();
        for request in &frozen.requests {
            if pinned.bytes() > pin_limit {
                entries.push(ResolvedSurfaceRequest {
                    surface: None,
                    cached: Vec::new(),
                    resource_limited: true,
                    build: None,
                });
                continue;
            }
            let validation = request.validate();
            if let Err(error) = validation {
                entries.push(ResolvedSurfaceRequest {
                    surface: None,
                    cached: Vec::new(),
                    resource_limited: false,
                    build: Some(Err(error)),
                });
                continue;
            }
            let expanded = expanded_for_miss(request);
            // Prepared rectangles can be shared while their required-ground
            // catalog queries remain different (for example survey holes).
            let key = (surface_key_for(request), cache::catalog_key(&expanded));
            if let Some(entry) = shared.get(&key) {
                entries.push(ResolvedSurfaceRequest::clone(entry));
                continue;
            }
            let mut held = self.resident_graph();
            held.extend(&pinned);
            let acquire = allow_acquisition
                && self.downloads_current()
                && !cancel.load(Ordering::Relaxed)
                && crate::engine::download_tracker::current_task_active();
            let policy = if acquire {
                ReusePolicy::online()
            } else {
                ReusePolicy::Partial
            };
            let found = surface_extract::memory::with_available(
                pin_limit.saturating_sub(held.bytes()),
                || lookup_with_settings(request, &self.settings, policy),
            );
            let mut resource_limited = false;
            let pin = |pinned: &mut memory::ResidentGraph, surface: &Arc<PreparedOverlay>| {
                let mut next = pinned.clone();
                next.overlay(surface);
                if next.bytes() > pin_limit {
                    false
                } else {
                    *pinned = next;
                    true
                }
            };
            let surface = found
                .as_ref()
                .filter(|surface| {
                    let accepted = pin(&mut pinned, surface);
                    resource_limited |= !accepted;
                    accepted
                })
                .cloned();
            if surface.is_some() {
                clear_uncovered_for_surface_key(&surface_key_for(request));
            }
            // Give the complete exact/containing hit first claim on memory.
            // Optional partial overlaps must not force a usable disk hit into
            // acquisition. Complete acquisition does not imply every raster
            // cell has usable support: retain overlaps to fill such holes.
            held.extend(&pinned);
            let (cached, limited) = surface_extract::memory::with_available(
                pin_limit.saturating_sub(held.bytes()),
                || cached_request_overlays(request),
            );
            resource_limited |= limited;
            let cached = cached
                .into_iter()
                .filter(|surface| {
                    let accepted = pin(&mut pinned, surface);
                    resource_limited |= !accepted;
                    accepted
                })
                .collect();
            let mut build = (found.is_none() && acquire).then(|| {
                crate::engine::download_tracker::with_download_generation(
                    self.download_generation,
                    || {
                        let _settings = crate::engine::propagation::enter_settings_snapshot(
                            self.settings.clone(),
                        );
                        crate::engine::lidar::plan::RequestPlan::resolve(&expanded, cancel)
                            .map(Arc::new)
                    },
                )
            });
            match &build {
                Some(Ok(_)) => {
                    clear_uncovered_for_surface_key(&surface_key_for(request));
                }
                Some(Err(error))
                    if error.code == SurfaceErrorCode::NoAcquisitionCoverage
                        && acquire
                        && self.downloads_current()
                        && !cancel.load(Ordering::Relaxed)
                        && crate::engine::download_tracker::control_state()
                            == crate::engine::download_tracker::DownloadControlState::Running =>
                {
                    record_uncovered_surface(request);
                }
                _ => {}
            }
            if let Some(Ok(selection)) = &build {
                let mut next = pinned.clone();
                next.request_plan(selection);
                if next.bytes() > pin_limit {
                    resource_limited = true;
                    build = Some(Err(SurfaceError::new(
                        SurfaceErrorCode::SurfaceTooLarge,
                        "frozen LiDAR selections exceed the calculation memory allowance",
                    )));
                } else {
                    pinned = next;
                }
            }
            let entry = ResolvedSurfaceRequest {
                surface,
                cached,
                resource_limited,
                build,
            };
            shared.insert(key, entry.clone());
            entries.push(entry);
        }
        frozen.resolved = Some(entries);
        frozen
    }

    /// Summarize frozen dependencies. Compatibility callers may resolve here;
    /// calculation workers retain resolve()'s returned plan before this call.
    pub fn plan(&self, cancel: &Arc<AtomicBool>) -> Option<NetworkPlan> {
        let frozen;
        let plan = if self.resolved.is_none() {
            frozen = self.resolve(cancel, true);
            &frozen
        } else {
            self
        };
        let entries = plan.resolved.as_ref()?;
        if !entries.iter().any(|entry| entry.build.is_some()) {
            return None;
        }
        let (requests, owners): (Vec<_>, Vec<_>) = entries
            .iter()
            .zip(&plan.owners)
            .filter_map(|(entry, owners)| {
                entry
                    .build
                    .as_ref()
                    .map(|build| (build.as_ref().ok().cloned(), owners.clone()))
            })
            .unzip();
        match crate::engine::lidar::plan::plan_resolved(&requests, cancel) {
            Ok(tiles) => Some(NetworkPlan { tiles, owners }),
            Err(error) => {
                set_last_event(format!("Could not plan LiDAR downloads: {error}"));
                None
            }
        }
    }

    fn downloads_current(&self) -> bool {
        crate::engine::download_tracker::is_cancel_generation_current(self.download_generation)
    }

    /// Resolve once on a worker, then keep these exact rasters for the entire
    /// calculation. Unrelated preparation cannot change an existing context.
    pub fn prepare(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents(cancel, allow_acquisition, &memory::ResidentGraph::default())
    }

    /// `prepare` for callers that keep a status line. Cropping a DSM out of
    /// already-cached tiles is the longest step of a run that downloads
    /// nothing, so a caller that says nothing here leaves the last word on
    /// screen — usually the "all tiles cached" line — for minutes at a time.
    pub fn prepare_reporting(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        on_progress: &mut dyn FnMut(PrepareProgress),
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents_reporting(
            cancel,
            allow_acquisition,
            &memory::ResidentGraph::default(),
            on_progress,
        )
    }

    pub(crate) fn resident_graph(&self) -> memory::ResidentGraph {
        let mut graph = memory::ResidentGraph::default();
        graph.plan(self);
        graph
    }

    /// A resolved plan can publish its existing handles without allocating or
    /// decoding raster planes. Such contexts may overtake a constructing node.
    pub(crate) fn uses_only_resident_surfaces(&self, acquire: bool) -> bool {
        self.resolved.as_ref().is_some_and(|entries| {
            !acquire
                || entries
                    .iter()
                    .all(|entry| entry.surface.is_some() || !matches!(entry.build, Some(Ok(_))))
        })
    }

    pub(crate) fn prepare_with_residents(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        residents: &memory::ResidentGraph,
    ) -> Option<SurfaceContext> {
        self.prepare_with_residents_reporting(cancel, allow_acquisition, residents, &mut |_| {})
    }

    /// Worker-only. Resolves the plan if needed, builds missing surfaces in CPU- and
    /// memory-admitted waves, and admits the results
    /// into a frozen [`SurfaceContext`]. Returns `None` only when canceled. Every other
    /// shortfall (memory budget, failed acquisitions, offline) yields a context that records it
    /// and leaves those cells to categorical clutter. `residents` are rasters already held by
    /// other contexts of the same job, counted against the decoded-cache budget.
    pub(crate) fn prepare_with_residents_reporting(
        &self,
        cancel: &Arc<AtomicBool>,
        allow_acquisition: bool,
        residents: &memory::ResidentGraph,
        on_progress: &mut dyn FnMut(PrepareProgress),
    ) -> Option<SurfaceContext> {
        let _settings = crate::engine::propagation::enter_settings_snapshot(self.settings.clone());
        if self.resolved.is_none() {
            return self
                .resolve(cancel, allow_acquisition)
                .prepare_with_residents_reporting(
                    cancel,
                    allow_acquisition,
                    residents,
                    on_progress,
                );
        }
        let mut overlays = Vec::new();
        let mut cache_misses = 0;
        let mut preparation_failures: Vec<PreparationFailure> = self
            .input_error
            .clone()
            .into_iter()
            .map(Into::into)
            .collect();
        let mut resource_limited = false;
        let mut missing_requests = false;
        let mut graph = residents.clone();
        graph.plan(self);
        for entry in SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .values()
        {
            graph.overlay(&entry.surface);
        }
        let mut retained_bytes = graph.bytes();
        let budget = decoded_cache_limit();
        let entries = self.resolved.as_ref()?;
        let surfaces_total = self.requests.len().min(entries.len());
        let mut surfaces_done = 0usize;
        let mut progress = PrepareProgress {
            total: surfaces_total,
            ..Default::default()
        };
        let mut eta = prepare_eta::PreparationEta::default();
        let work_for = |entry: &ResolvedSurfaceRequest| {
            let build = entry.build.as_ref()?.as_ref().ok()?;
            let cells = build
                .geometry
                .crops
                .iter()
                .map(|crop| {
                    let width = ((crop.1 - crop.0) / build.request.dsm_resolution_m).ceil() as u64;
                    let height = ((crop.3 - crop.2) / build.request.dsm_resolution_m).ceil() as u64;
                    width.saturating_mul(height)
                })
                .fold(0u64, u64::saturating_add);
            let nodes = build
                .acquisitions
                .iter()
                .filter_map(|plan| plan.as_ref().ok()?.as_ref())
                .map(|plan| plan.tiles.len() as u64)
                .sum();
            Some(prepare_eta::Work { cells, nodes })
        };
        let mut compiled = std::collections::VecDeque::new();
        let health = surface_extract::runtime::health::BuildRuntimeHealth::new();
        let classes: Vec<_> = entries
            .iter()
            .map(|entry| {
                if entry.surface.is_some() {
                    return None;
                }
                let build = entry.build.as_ref()?.as_ref().ok()?;
                surface_extract::runtime::execution::known_class(build, self.download_generation)
                    .map(|class| (class, build.request.dsm_resolution_m.to_bits()))
            })
            .collect();
        let cohorts = surface_extract::runtime::execution::homogeneous_cohorts(&classes);
        let estimate_pending = |start: usize, slots: usize, eta: &prepare_eta::PreparationEta| {
            let mut range = prepare_eta::CombinedEta::default();
            for (i, entry) in entries
                .iter()
                .enumerate()
                .skip(start)
                .filter(|(_, entry)| entry.surface.is_none())
            {
                let build = entry.build.as_ref()?.as_ref().ok()?;
                if let Some(estimate) = surface_extract::runtime::execution::for_plan(
                    build,
                    self.download_generation,
                    cohorts[i],
                    slots,
                )
                .estimate
                {
                    range.add_calibrated(&estimate);
                } else {
                    range.add_observed(eta.estimate(&[work_for(entry)?])?);
                }
            }
            Some(range.finish())
        };
        on_progress(progress);
        for (index, (request, entry)) in self.requests.iter().zip(entries).enumerate() {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            if compiled.is_empty()
                && entry.surface.is_none()
                && allow_acquisition
                && self.downloads_current()
                && matches!(entry.build, Some(Ok(_)))
            {
                let available = budget
                    .saturating_sub(retained_bytes)
                    .min(surface_extract::memory::available());
                let isolated_gpu = cohorts[index] == 1
                    && entry
                        .build
                        .as_ref()
                        .and_then(|plan| plan.as_ref().ok())
                        .is_some_and(|plan| {
                            surface_extract::runtime::execution::may_use_isolated_gpu(
                                plan,
                                self.download_generation,
                            )
                        });
                let slots = if isolated_gpu {
                    1
                } else {
                    surface_extract::runtime::pipeline_limit()
                };
                let wave_len = surface_extract::runtime::admitted_wave_len(
                    entries[index..surfaces_total].iter().map(|entry| {
                        if entry.surface.is_some() {
                            return None;
                        }
                        entry.build.as_ref()?.as_ref().ok()?.working_peak().ok()
                    }),
                    slots,
                    available,
                );
                progress.pipeline_slots = wave_len;
                let jobs: Vec<_> = (index..index + wave_len)
                    .map(|i| {
                        (
                            cohorts[i],
                            &self.requests[i],
                            entries[i]
                                .build
                                .as_ref()
                                .and_then(|plan| plan.as_ref().ok())
                                .unwrap(),
                        )
                    })
                    .collect();
                let active = Arc::new(Mutex::new(None));
                let observed = active.clone();
                let trace = surface_extract::compiler::capture_trace()
                    .unwrap_or_default()
                    .observing(move |stage| {
                        let backend = if matches!(
                            stage,
                            surface_extract::compiler::BuildStage::Upload
                                | surface_extract::compiler::BuildStage::DispatchReadback
                        ) {
                            surface_extract::runtime::SurfaceBackend::Gpu
                        } else {
                            surface_extract::runtime::SurfaceBackend::Cpu
                        };
                        *observed.lock().unwrap_or_else(|e| e.into_inner()) =
                            Some((stage, backend));
                    });
                let estimate = estimate_pending(index, wave_len, &eta);
                progress.eta_seconds = estimate.map(|(range, _)| range);
                progress.eta_calibrated = estimate.is_some_and(|(_, calibrated)| calibrated);
                let remaining_builds = entries[index..]
                    .iter()
                    .filter(|entry| entry.surface.is_none() && matches!(entry.build, Some(Ok(_))))
                    .count();
                let results = surface_extract::runtime::with_health(health.clone(), || {
                    surface_extract::memory::with_available(available, || {
                        surface_extract::runtime::with_batch(remaining_builds, wave_len, || {
                            trace.run(|| {
                                surface_extract::runtime::compile_cohort_reporting(
                                    &jobs,
                                    cancel,
                                    &|(cohort, request, build)| {
                                        let _settings =
                                            crate::engine::propagation::enter_settings_snapshot(
                                                self.settings.clone(),
                                            );
                                        surface_extract::runtime::reset_compiled();
                                        let started = std::time::Instant::now();
                                        let result = surface_extract::runtime::with_batch(
                                            *cohort,
                                            wave_len,
                                            || {
                                                prepare_planned_result(
                                                    request,
                                                    build,
                                                    cancel,
                                                    self.download_generation,
                                                )
                                            },
                                        );
                                        Ok::<_, SurfaceError>((
                                            result,
                                            started.elapsed().as_secs_f64(),
                                            surface_extract::runtime::was_compiled(),
                                            surface_extract::runtime::had_gpu_fallback(),
                                        ))
                                    },
                                    &mut || {
                                        if let Some((stage, backend)) =
                                            *active.lock().unwrap_or_else(|e| e.into_inner())
                                        {
                                            progress.active_stage = Some(stage);
                                            progress.backend = Some(backend);
                                            on_progress(progress);
                                        }
                                    },
                                )
                            })
                        })
                    })
                });
                match results {
                    Ok(results) => compiled.extend(results),
                    Err(error) if error.code == SurfaceErrorCode::Canceled => return None,
                    Err(error) => compiled.push_back((Err(error.into()), 0.0, false, false)),
                }
            }
            let cached = entry.cached.clone();
            resource_limited |= entry.resource_limited;
            let mut did_compile = false;
            let mut elapsed = 0.0;
            let surface = entry.surface.clone().or_else(|| {
                cache_misses += 1;
                if allow_acquisition && self.downloads_current() {
                    let result = if let Some((result, seconds, built, fallback)) =
                        compiled.pop_front()
                    {
                        progress.gpu_fallback |= fallback;
                        elapsed = seconds;
                        did_compile = built;
                        result
                    } else {
                        match &entry.build {
                            Some(Ok(build)) => surface_extract::memory::with_available(
                                budget.saturating_sub(retained_bytes),
                                || {
                                    surface_extract::runtime::with_batch(cohorts[index], 1, || {
                                        prepare_planned_result(
                                            request,
                                            build,
                                            cancel,
                                            self.download_generation,
                                        )
                                    })
                                },
                            ),
                            Some(Err(error)) => Err(error.clone().into()),
                            None => return None,
                        }
                    };
                    match result {
                        Ok(surface) => Some(surface),
                        Err(mut failure) => {
                            resource_limited |= failure.code == SurfaceErrorCode::SurfaceTooLarge;
                            let bytes = failure
                                .source
                                .as_ref()
                                .map_or(0, |source| source.preparation.decoded_bytes());
                            if retained_bytes.saturating_add(bytes) > budget {
                                resource_limited = true;
                                if let Some(source) = &mut failure.source {
                                    let (prefix, omitted) = source.preparation.diagnostic_prefix(1);
                                    source.preparation = prefix;
                                    source.omitted_failures += omitted;
                                }
                            } else {
                                retained_bytes += bytes;
                            }
                            if preparation_failures.len() < MAX_CONTEXT_OVERLAYS {
                                preparation_failures.push(failure);
                            } else {
                                resource_limited = true;
                            }
                            None
                        }
                    }
                } else {
                    None
                }
            });
            if surface.is_some() {
                if did_compile {
                    progress.completed += 1;
                    if let Some(work) = work_for(entry) {
                        eta.observe(work, elapsed);
                    }
                } else {
                    progress.reused += 1;
                }
            } else if allow_acquisition && entry.build.is_some() {
                progress.failed += 1;
            }
            let cached: Vec<_> = cached
                .into_iter()
                .filter(|old| {
                    !surface
                        .as_ref()
                        .is_some_and(|new| same_prepared_area(old, new))
                })
                .collect();
            missing_requests |= surface.is_none() && cached.is_empty();
            for surface in cached.into_iter().chain(surface) {
                if overlays
                    .iter()
                    .any(|existing| Arc::ptr_eq(existing, &surface))
                {
                    continue;
                }
                let mut candidate = graph.clone();
                candidate.overlay(&surface);
                let bytes = candidate.bytes().saturating_sub(graph.bytes());
                if overlays.len() >= MAX_CONTEXT_OVERLAYS
                    || retained_bytes.saturating_add(bytes) > budget
                {
                    resource_limited = true;
                    continue;
                }
                retained_bytes += bytes;
                graph = candidate;
                overlays.push(surface);
            }
            surfaces_done += 1;
            progress.done = surfaces_done;
            progress.active_stage = None;
            // A wave can finish the next product before ordered publication
            // reporting consumes it. Those retained results need no more work.
            let estimate = estimate_pending(
                index + 1 + compiled.len(),
                progress.pipeline_slots.max(1),
                &eta,
            );
            progress.eta_seconds = estimate.map(|(range, _)| range);
            progress.eta_calibrated = estimate.is_some_and(|(_, calibrated)| calibrated);
            on_progress(progress);
        }
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        order_overlays(&mut overlays);
        if resource_limited {
            set_last_event(
                "Surface memory limit reached; omitted cells retain categorical clutter",
            );
        }
        let mut intent = self.clone();
        intent.resolved = None; // Published contexts retain only admitted final overlays.
        Some(SurfaceContext {
            plan: intent,
            overlays,
            cache_misses,
            preparation_failures,
            acquisition_requested: allow_acquisition,
            offline: crate::engine::download_tracker::control_state()
                == crate::engine::download_tracker::DownloadControlState::Offline,
            downloads_canceled: !self.downloads_current(),
            resource_limited,
            missing_requests,
        })
    }
}

/// How far a `prepare` pass has got through its requests. Counted in requests
/// rather than tiles: one request is one DSM crop, which is the unit that
/// takes the time once the tiles behind it are already on disk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrepareProgress {
    pub done: usize,
    pub total: usize,
    /// Requests answered from an existing surface; `completed` were built this pass.
    pub reused: usize,
    pub completed: usize,
    pub failed: usize,
    pub active_stage: Option<surface_extract::compiler::BuildStage>,
    pub backend: Option<surface_extract::runtime::SurfaceBackend>,
    pub pipeline_slots: usize,
    pub gpu_fallback: bool,
    /// Estimated `(lower, upper)` seconds remaining. An observed range is marked rough; no
    /// unmatched class is calibrated.
    pub eta_seconds: Option<(u64, u64)>,
    pub eta_calibrated: bool,
}
impl PrepareProgress {
    /// One-line status text for the progress display.
    pub fn label(&self) -> String {
        let mut label = format!(
            "Building LiDAR surfaces: {} of {} · {} built, {} reused, {} failed",
            self.done, self.total, self.completed, self.reused, self.failed
        );
        if let Some(stage) = self.active_stage {
            label.push_str(&format!(" · {}", stage.label()));
        }
        if let Some(backend) = self.backend {
            label.push_str(match backend {
                surface_extract::runtime::SurfaceBackend::Cpu => " · CPU",
                surface_extract::runtime::SurfaceBackend::Gpu => " · GPU",
                surface_extract::runtime::SurfaceBackend::Auto => " · Auto",
            });
        }
        if self.pipeline_slots > 1 {
            label.push_str(&format!(" · {} slots", self.pipeline_slots));
        }
        if self.gpu_fallback {
            label.push_str(" · GPU retry on CPU");
        }
        if let Some((lower, upper)) = self.eta_seconds.filter(|(_, upper)| *upper > 0) {
            label.push_str(&format!(
                " · {}{}–{}s remaining",
                if self.eta_calibrated { "" } else { "roughly " },
                lower,
                upper
            ));
        }
        label
    }
}

#[cfg(test)]
mod preparation_progress_labels {
    use super::*;
    #[test]
    fn preparation_status_names_backend_slots_and_eta_scope() {
        let mut progress = PrepareProgress {
            backend: Some(surface_extract::runtime::SurfaceBackend::Gpu),
            pipeline_slots: 2,
            eta_seconds: Some((4, 8)),
            ..Default::default()
        };
        let rough = progress.label();
        assert!(rough.contains("GPU") && rough.contains("2 slots") && rough.contains("roughly"));
        progress.eta_calibrated = true;
        assert!(!progress.label().contains("roughly"));
        progress.gpu_fallback = true;
        assert!(progress.label().contains("GPU retry on CPU"));
    }
}

/// Immutable prepared input for one calculation. Its rasters remain alive even
/// if the shared cache evicts them, and new cache entries never enter this run.
#[derive(Clone, Debug)]
pub struct SurfaceContext {
    plan: SurfacePlan,
    overlays: Vec<Arc<PreparedOverlay>>,
    cache_misses: usize,
    preparation_failures: Vec<PreparationFailure>,
    acquisition_requested: bool,
    offline: bool,
    downloads_canceled: bool,
    resource_limited: bool,
    missing_requests: bool,
}

/// Aggregate retained-payload admission for one coverage job. Identical overlay
/// Arcs count once across node contexts; candidate construction is separate.
pub(crate) struct SurfaceContextBudget {
    limit: u64,
    retained: u64,
    graph: memory::ResidentGraph,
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

/// Keep discarded payloads alive until the caller releases its short ledger
/// lock, so freeing large rasters cannot hold up another context publication.
pub(crate) struct SurfaceContextAdmission {
    bytes: u64,
    added: Vec<memory::Allocation>,
    _overlays: Vec<Arc<PreparedOverlay>>,
    _reports: Vec<PreparationReport>,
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
        }) || (!self.plan.footprint_inputs_complete
            && crate::engine::landcover::LandCoverManager::nlcd_applies(site.lat, site.lon))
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

/// Every stored or decoded surface of the same source and resolution that touches the request's
/// footprint, loading disk-indexed ones into memory. The flag is true when the overlay-count or
/// decoded-memory ceiling truncated the list. Used while freezing a plan, on a worker.
fn cached_request_overlays(request: &PairRequest) -> (Vec<Arc<PreparedOverlay>>, bool) {
    if request.validate().is_err() {
        return (Vec::new(), false);
    }
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let Some(bounds) = bounds_for_rings(&rings, &frame) else {
        return (Vec::new(), false);
    };
    ensure_surface_index();
    let mut descriptors: Vec<_> = INDEX
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .iter()
        .filter(|entry| {
            entry.bounds.intersects(bounds)
                && entry.dsm_source == Some(request.dsm_source)
                && entry.catalog_source_id == request.catalog_source_id
                && entry.catalog_revision == request.catalog_revision
                && (entry.resolution_m - request.dsm_resolution_m).abs() < 1e-6
        })
        .cloned()
        .collect();
    descriptors.sort_by(|a, b| {
        geo_bounds_area(a.bounds)
            .total_cmp(&geo_bounds_area(b.bounds))
            .then_with(|| a.key.cmp(&b.key))
    });
    let mut limited = descriptors.len() > MAX_CONTEXT_OVERLAYS;
    let mut overlays = Vec::new();
    let mut bytes = 0_u64;
    for descriptor in descriptors.iter().take(MAX_CONTEXT_OVERLAYS) {
        if let Some(surface) = surface_extract::memory::with_available(
            surface_extract::memory::available().saturating_sub(bytes),
            || load_descriptor(descriptor),
        ) {
            bytes = bytes.saturating_add(surface.decoded_bytes());
            if bytes > decoded_cache_limit() {
                limited = true;
                break;
            }
            overlays.push(surface);
        }
    }
    overlays.extend(
        SURFACES
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .intersecting(bounds)
            .into_iter()
            .filter(|surface| {
                surface.dsm_source == Some(request.dsm_source)
                    && surface.catalog_source_id == request.catalog_source_id
                    && surface.catalog_revision == request.catalog_revision
                    && (surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6
            }),
    );
    order_overlays(&mut overlays);
    (overlays, limited)
}

/// Whether a pair is worth preparing LiDAR for, judged on bare earth alone.
///
/// The free-space gate that precedes this is very permissive — at 36 dBm into
/// −105 dBm it passes pairs tens of kilometers out. Running the path model over
/// terrain that is already cached costs microseconds and rejects everything
/// that fails on landform regardless of clutter, which is where the corridor
/// count actually falls. Only the survivors are worth a point-cloud download.
///
/// Deliberately optimistic: no clutter, and the terrain-only answer is compared
/// against a threshold with margin. Antenna elevations must already be fixed:
/// callers must retain requests for unresolved surface-relative mounts.
/// This decides what to *fetch*, and refusing to fetch is irreversible
/// within a run, while fetching one corridor too many merely costs time.
pub fn pair_survives_bare_terrain(
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    bare_profile: &[f64],
    budget_db: f64,
    threshold_db: f64,
) -> bool {
    pair_survives_bare_terrain_with_settings(
        &crate::engine::propagation::settings(),
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        bare_profile,
        budget_db,
        threshold_db,
    )
}

/// [`pair_survives_bare_terrain`] with captured settings. `bare_profile` is DEM elevation in
/// meters at `step_m` spacing; `budget_db` is the link budget and `threshold_db` the required
/// margin. Returns true (keep the pair) whenever the model cannot give a trustworthy bare-earth
/// answer: unsupported model, a profile under three points, or a non-finite loss.
#[allow(clippy::too_many_arguments)]
pub fn pair_survives_bare_terrain_with_settings(
    settings: &crate::engine::propagation::PropagationSettings,
    freq_mhz: f64,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    bare_profile: &[f64],
    budget_db: f64,
    threshold_db: f64,
) -> bool {
    // This evaluates the captured ITM environment itself, rather than assuming
    // that free space bounds an arbitrary environment's variability terms.
    if settings.model != crate::engine::propagation::PropagationModel::ItmLongleyRice {
        return true;
    }
    if bare_profile.len() < 3
        || !step_m.is_finite()
        || step_m <= 0.0
        || !budget_db.is_finite()
        || !threshold_db.is_finite()
        || !tx_height_agl_m.is_finite()
        || !rx_height_agl_m.is_finite()
        || bare_profile.iter().any(|height| !height.is_finite())
    {
        // Incomplete or invalid inputs cannot justify refusing a download.
        return true;
    }
    let loss = crate::engine::propagation::calculate_path_loss_with_settings(
        settings,
        freq_mhz,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        bare_profile,
    )
    .path_loss_db;
    if !loss.is_finite() {
        return true;
    }
    budget_db - loss >= threshold_db - BARE_TERRAIN_PRUNE_MARGIN_DB
}

/// Slack allowed when pruning on terrain alone.
///
/// Clutter only ever adds loss, so a pair that fails on bare earth cannot be
/// rescued by it at fixed antenna elevations. A margin keeps borderline pairs
/// in despite terrain sampling and source uncertainty. Surface-relative mounts
/// must bypass the screen until their mounting elevations are known.
const BARE_TERRAIN_PRUNE_MARGIN_DB: f64 = 6.0;

/// How far above bare ground a measured surface is expected to reach.
///
/// This is the height of the tallest thing a DSM is asked to represent —
/// canopy, masts, buildings — not of the tallest thing that exists. The
/// categorical model it supplements tops out at 25 m for evergreen forest and
/// 20 m for dense development, so 120 m is already several times the clutter
/// any of this ground is modeled as carrying.
pub const MAX_SURFACE_CLUTTER_M: f64 = 120.0;

/// The same allowance where NLCD calls the ground densely developed.
///
/// A city center is the one place a building can stand far above anything the
/// categorical model would predict, and the point of measuring the surface
/// there is precisely to catch it. Still bounded: a path three kilometers over
/// a downtown is clear of it, and fetching point clouds for that is waste.
///
/// This is a *planning* ceiling (which paths are worth acquiring LiDAR for), not a limit on
/// stored heights. Measured heights are clamped to 150 m by `class_aware_surface_height`, which
/// the one-byte obstruction storage (`OBSTRUCTION_CEILING_M`) cannot exceed anyway; the planning
/// ceiling is deliberately looser so a tall tower beside a path still triggers the fetch.
pub const MAX_DENSE_URBAN_SURFACE_CLUTTER_M: f64 = 400.0;

/// Effective earth radius at the usual k = 4/3, for the bulge a straight ray
/// has to clear.
const EFFECTIVE_EARTH_RADIUS_M: f64 = 8_500_000.0;

/// One path's clearance over the ground beneath it.
///
/// The profiles are evenly spaced from `a` to `b` and must be the same length
/// when `classes` is populated at all.
pub struct CorridorClearance<'a> {
    /// Bare-earth elevations from `a` to `b`.
    pub bare_profile: &'a [f64],
    /// NLCD class at each profile point. Empty when land cover is unavailable,
    /// in which case nowhere earns the dense-urban allowance.
    pub classes: &'a [u8],
    pub distance_m: f64,
    pub freq_mhz: f64,
    pub a_height_agl_m: f64,
    pub b_height_agl_m: f64,
}

/// Which fractions of a corridor, from `a` to `b`, could still be obstructed by
/// something a measured surface would find.
///
/// A point cloud is the most expensive thing a run downloads — hundreds of
/// megabytes for one long link — and a corridor buys it for the *whole* path
/// even where the path is a thousand meters in the air. Nothing a DSM can
/// represent reaches that high, so those stretches are bought for nothing.
///
/// This is also self-reinforcing in the useful direction: a long link is only
/// possible between two sites that are already high, which is exactly the case
/// where most of the corridor is far above the ground and most of the download
/// is waste.
///
/// The test is deliberately pessimistic — an under-fetch is a silent modeling
/// error, an over-fetch merely costs bytes — so a stretch is kept whenever the
/// ray clears the ground by less than [`MAX_SURFACE_CLUTTER_M`] *plus* the
/// first Fresnel radius, the earth's bulge is charged against the clearance
/// rather than ignored, both terminals are kept unconditionally, and every span
/// is widened by a sample at each end.
///
/// An empty result means no part of the path can be obstructed and no point
/// cloud is needed at all. See "Two gates, before anything is fetched" in
/// docs/concepts/clutter-and-lidar.md.
pub fn obstructable_corridor_spans(clearance: &CorridorClearance<'_>) -> Vec<(f64, f64)> {
    let profile = clearance.bare_profile;
    let count = profile.len();
    // Nothing to judge on: ask for the whole corridor, as if there were no
    // clearance information at all.
    if count < 2
        || !(clearance.distance_m.is_finite() && clearance.distance_m > 0.0)
        || !clearance.freq_mhz.is_finite()
    {
        return vec![(0.0, 1.0)];
    }
    let last = count - 1;
    let a_elevation_m = profile[0] + clearance.a_height_agl_m;
    let b_elevation_m = profile[last] + clearance.b_height_agl_m;
    let wavelength_m = 299.792_458 / clearance.freq_mhz.max(0.001);

    let mut wanted = vec![false; count];
    for (index, &ground_m) in profile.iter().enumerate() {
        // The terminals always count. The ground under an antenna sets its own
        // immersion in clutter, and a mast high enough to clear the test still
        // has to stand on something.
        if index == 0 || index == last {
            wanted[index] = true;
            continue;
        }
        let along = index as f64 / last as f64;
        let near_m = along * clearance.distance_m;
        let far_m = clearance.distance_m - near_m;
        let ray_m = a_elevation_m + (b_elevation_m - a_elevation_m) * along;
        // Curvature lifts the ground relative to a straight ray. Charging the
        // bulge against the clearance keeps a long path from looking higher
        // over its midpoint than it really is.
        let bulge_m = near_m * far_m / (2.0 * EFFECTIVE_EARTH_RADIUS_M);
        // Clutter outside the first Fresnel zone does not obstruct, so the
        // zone's radius is part of the reach that has to be cleared.
        let fresnel_m = (wavelength_m * near_m * far_m / clearance.distance_m).sqrt();
        let reach_m = clutter_ceiling_m(clearance.classes.get(index).copied()) + fresnel_m;
        wanted[index] = ray_m - bulge_m - ground_m <= reach_m;
    }
    obstructable_spans_from(&wanted)
}

/// How high the surface under one profile point could plausibly stand.
///
/// Read through `effective_class` rather than the raw NLCD value so this agrees
/// with the clutter heights the model itself derives: if the rest of the
/// pipeline would treat a cell as dense development, so does this.
fn clutter_ceiling_m(class: Option<u8>) -> f64 {
    let dense = class.is_some_and(|value| {
        crate::engine::landcover::LandCoverConfig::effective_class(value)
            == crate::engine::landcover::LandCoverClass::DevelopedHighIntensity
    });
    if dense {
        MAX_DENSE_URBAN_SURFACE_CLUTTER_M
    } else {
        MAX_SURFACE_CLUTTER_M
    }
}

/// Merges marked samples into fractional spans, widening each by one sample at
/// both ends so a span never stops exactly where the ground starts to matter.
fn obstructable_spans_from(wanted: &[bool]) -> Vec<(f64, f64)> {
    let Some(last) = wanted.len().checked_sub(1).filter(|last| *last > 0) else {
        return vec![(0.0, 1.0)];
    };
    let step = 1.0 / last as f64;
    let mut spans: Vec<(f64, f64)> = Vec::new();
    let mut run_start: Option<usize> = None;
    for (index, &marked) in wanted.iter().enumerate() {
        match (marked, run_start) {
            (true, None) => run_start = Some(index),
            (false, Some(start)) => {
                push_span(&mut spans, start, index - 1, step);
                run_start = None;
            }
            _ => {}
        }
    }
    if let Some(start) = run_start {
        push_span(&mut spans, start, last, step);
    }
    spans
}

fn push_span(spans: &mut Vec<(f64, f64)>, start: usize, end: usize, step: f64) {
    let from = (start as f64 * step - step).max(0.0);
    let to = (end as f64 * step + step).min(1.0);
    // Widening can make two runs touch. One rectangle over the join is cheaper
    // to plan and to crop than two that overlap.
    match spans.last_mut() {
        Some(previous) if from <= previous.1 => previous.1 = previous.1.max(to),
        _ => spans.push((from, to)),
    }
}

/// How much further out a cache miss reaches than it was asked to.
///
/// Nodes in a network sit close together, so their crops overlap heavily. When
/// one has to be built anyway, widening it means the *next* node's request is
/// usually contained by it and `covering_surface` answers without touching the
/// network at all. The extra ground is close to free: whatever the wider crop
/// shares with an earlier one is already in the point-cloud store, so only
/// genuinely new tiles are fetched.
const MISS_CONTEXT_EXPANSION: f64 = 2.0;

/// Ceiling on the widened margin, in meters.
///
/// Area grows with the square of the margin, so this stops a generous configured
/// context from turning one miss into a download of the whole county.
const MAX_EXPANDED_CONTEXT_M: f64 = 1_000.0;

/// The crop actually built when a request misses the cache.
///
/// Only the contextual margin grows. The corridor or footprint the answer
/// depends on is untouched, so the surface still means exactly what the request
/// asked for — it simply covers more ground around it.
fn expanded_for_miss(request: &PairRequest) -> PairRequest {
    let mut expanded = request.clone();
    if !request.clutter_footprints.is_empty() {
        expanded.surface_context_m =
            (request.surface_context_m * MISS_CONTEXT_EXPANSION).min(MAX_EXPANDED_CONTEXT_M);
    }
    expanded
}

/// Cache key for a request, derived from the ground it prepares rather than
/// from the request that asked for it.
///
/// Two requests that cut the same rectangle share an entry — which is the
/// common case, because every node inside one land-cover component outlines the
/// same component and every coverage setting change re-asks for it.
fn surface_key_for(request: &PairRequest) -> String {
    if request.validate().is_err() {
        return "invalid-surface-request".into();
    }
    let frame = geometry::LocalFrame::for_pair(request);
    // Geographic, so two requests that prepare the same rectangle from
    // different frames resolve to one entry.
    let rings: Vec<Vec<(f64, f64)>> = geometry::surface_rings(request, &frame)
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    format!(
        "itm-v{ALGORITHM_VERSION}-{}",
        cache::surface_key(&rings, request)
    )
}

/// Wraps the frozen supplied rasters that intersect the request into a pixel-free overlay, or
/// `None` when none do. Its ordering digest XORs the raster digests (eager identities), so
/// building it never reads pixels. Callers attach the native `public_fallback` afterwards.
fn local_overlay(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
) -> Option<PreparedOverlay> {
    request.validate().ok()?;
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let bounds = bounds_for_rings(&rings, &frame)?;
    let local_surfaces: Vec<_> = frozen_local_surfaces(settings)
        .into_iter()
        .filter(|local| {
            let s = local.height.source.bounds;
            GeoBounds {
                west: s.west,
                east: s.east,
                south: s.south,
                north: s.north,
            }
            .intersects(bounds)
        })
        .collect();
    if local_surfaces.is_empty() {
        return None;
    }
    // The order key is assembled from eager immutable identities, never raster pixels.
    let mut ordering_digest = [0; 32];
    for (index, local) in local_surfaces.iter().enumerate() {
        for (i, byte) in local.height.digest.iter().enumerate() {
            ordering_digest[(i + index) % 32] ^= byte;
        }
        if let Some(ground) = &local.ground {
            for (i, byte) in ground.digest.iter().enumerate() {
                ordering_digest[(i + index + 1) % 32] ^= byte;
            }
        }
    }
    Some(
        PreparedOverlay {
            local_surfaces,
            source_order: Vec::new(),
            public_fallback: None,
            source_details: Vec::new(),
            ordering_digest,
            fingerprint: 0,
            remote_selection: None,
            disk_identity: None,
            frame,
            bounds,
            dsm_source: None,
            catalog_source_id: None,
            catalog_revision: None,
            resolution_m: request.dsm_resolution_m,
            coverage_ring: rings
                .first()
                .map(|r| ring_to_wgs84(r, &frame))
                .unwrap_or_default(),
            coverage_rings: multipart_coverage(&rings, &frame),
            request_kind: None,
            attribution: CoverageAttribution::default(),
            obstruction: Vec::new(),
            ground: Vec::new(),
            density: Vec::new(),
            support: Vec::new(),
            support_summary: SupportSummary::default(),
            acquisition_ids: Vec::new(),
            catalog_complete: true,
            catalog_footprint_fraction: None,
            preparation_report: PreparationReport::default(),
        }
        .with_fingerprint(),
    )
}

/// Memory-only lookup: supplied rasters with any already-decoded native surface as fallback.
fn lookup(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    let settings = crate::engine::propagation::settings();
    let public = lookup_public_memory(request);
    if let Some(mut local) = local_overlay(request, &settings) {
        local.public_fallback = public;
        Some(Arc::new(local.with_fingerprint()))
    } else {
        public
    }
}

/// No disk access or payload hashing on UI compatibility paths.
fn lookup_public_memory(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    let key = surface_key_for(request);
    if let Some(surface) = SURFACES.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return Some(surface);
    }
    let frame = geometry::LocalFrame::for_pair(request);
    let rings = geometry::surface_rings(request, &frame);
    let requested_rings: Vec<_> = rings
        .iter()
        .map(|ring| ring_to_wgs84(ring, &frame))
        .collect();
    let bounds = bounds_for_rings(&rings, &frame)?;
    let candidates = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .intersecting(bounds);
    candidates
        .into_iter()
        .filter(|surface| {
            surface.dsm_source == Some(request.dsm_source)
                && surface.catalog_source_id == request.catalog_source_id
                && surface.catalog_revision == request.catalog_revision
                && (surface.resolution_m - request.dsm_resolution_m).abs() < 1e-6
                && surface.bounds.contains(bounds)
                && coverage_contains(
                    &surface.coverage_ring,
                    &surface.coverage_rings,
                    &requested_rings,
                )
        })
        .min_by(|a, b| overlay_order(a, b))
}

/// Like [`lookup`] but may read the surface from disk (worker threads only) and hashes the
/// wrapper's ordering digest. Never builds or downloads.
fn lookup_with_settings(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    policy: ReusePolicy,
) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    if let Some(mut local) = local_overlay(request, settings) {
        local.public_fallback = lookup_public(request);
        let surface = Arc::new(local.with_ordering_digest());
        memory::track_overlay(&surface);
        Some(surface)
    } else {
        lookup_with_policy(request, policy)
    }
}

/// Blocking prepare with the global settings and no cancellation; may download and build.
/// Worker threads only.
fn prepare(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    prepare_cancellable(
        request,
        &crate::engine::propagation::settings(),
        &Arc::new(AtomicBool::new(false)),
        crate::engine::download_tracker::current_download_generation(),
    )
}

/// A surface error plus, when some data was read before it failed, the partial source report.
#[derive(Clone, Debug)]
struct PreparationFailure {
    error: SurfaceError,
    source: Option<ResultSourceReport>,
}
impl From<SurfaceError> for PreparationFailure {
    fn from(error: SurfaceError) -> Self {
        Self {
            error,
            source: None,
        }
    }
}
impl std::ops::Deref for PreparationFailure {
    type Target = SurfaceError;
    fn deref(&self) -> &SurfaceError {
        &self.error
    }
}
impl std::fmt::Display for PreparationFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.error.fmt(f)
    }
}

fn prepare_cancellable(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Option<Arc<PreparedOverlay>> {
    prepare_cancellable_result(request, settings, cancel, generation).ok()
}

/// Returns a surface for the request from memory, a covering cached surface, disk, or a fresh
/// build, in that order. Same-key callers queue on `PREPARE_GATES`, so after waiting the memory
/// and covering lookups are repeated before building. Builds block for downloads and decoding:
/// worker threads only. Canceled (flag, task, or download generation) maps to a canceled error.
fn prepare_cancellable_result(
    request: &PairRequest,
    settings: &crate::engine::propagation::PropagationSettings,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<Arc<PreparedOverlay>, PreparationFailure> {
    request.validate()?;
    let policy = ReusePolicy::online();
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled().into());
    }
    if let Some(mut local) = local_overlay(request, settings) {
        local.public_fallback = lookup_public(request);
        let surface = Arc::new(local.with_ordering_digest());
        memory::track_overlay(&surface);
        return Ok(surface);
    }
    // Acquisition IDs are intentionally absent here: this is the stable query
    // identity used to locate a manifest which records the resolved IDs.
    let key = surface_key_for(request);
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Ok(surface);
    }
    if let Some(surface) = covering_surface(request, policy) {
        return Ok(surface);
    }
    let _preparation = PREPARE_GATES
        .acquire(&key, &|| {
            cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        })
        .ok_or_else(SurfaceError::canceled)?;
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Ok(surface);
    }
    if let Some(surface) = covering_surface(request, policy) {
        return Ok(surface);
    }

    let result = load_or_build(request, &key, cancel, generation);
    match result {
        Ok(surface) => {
            if cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
            {
                return Err(SurfaceError::canceled().into());
            }
            let surface = Arc::new(surface);
            SURFACES
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, surface.clone());
            Ok(surface)
        }
        Err(error) => {
            eprintln!("[ITM/LiDAR] {}: {error}", request.label);
            set_last_event(format!(
                "LiDAR preparation failed for {}: {error}",
                request.label
            ));
            // Offline mode and explicit cancellation are user choices, not a
            // bad surface.  Memoizing either one made an immediate retry after
            // Resume/Go Online silently retain categorical clutter for a full
            // minute.
            if !crate::engine::lidar::net::is_refusal(error.code) {
                FAILURES.fetch_add(1, Ordering::Relaxed);
            }
            Err(error)
        }
    }
}

/// Native-surface lookup that accepts partial surfaces; reads disk but never builds.
fn lookup_public(request: &PairRequest) -> Option<Arc<PreparedOverlay>> {
    lookup_with_policy(request, ReusePolicy::Partial)
}

fn lookup_with_policy(request: &PairRequest, policy: ReusePolicy) -> Option<Arc<PreparedOverlay>> {
    request.validate().ok()?;
    let key = surface_key_for(request);
    if let Some(surface) = SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|surface| policy.accepts(surface))
    {
        return Some(surface);
    }
    if let Some(surface) = covering_surface(request, policy) {
        return Some(surface);
    }
    let directory = cache::Store::Surfaces.path()?.join(&key);
    let surface = Arc::new(load_surface(&directory)?);
    if !policy.accepts(&surface) {
        return None;
    }
    DISK_HITS.fetch_add(1, Ordering::Relaxed);
    index_surface(&key, &directory, &surface);
    set_last_event(format!("Reused cached LiDAR surface for {}", request.label));
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, surface.clone());
    Some(surface)
}

/// Builds (or reuses) the surface for a request whose catalog selection was already frozen in
/// `build`. A memory-cached surface is reused only if it was made from that same selection, so a
/// context never silently mixes in a surface built from different acquisitions.
fn prepare_planned_result(
    request: &PairRequest,
    build: &crate::engine::lidar::plan::RequestPlan,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<Arc<PreparedOverlay>, PreparationFailure> {
    request.validate()?;
    build.request.validate()?;
    let key = surface_key_for(request);
    let _preparation = PREPARE_GATES
        .acquire(&key, &|| {
            cancel.load(Ordering::Relaxed)
                || !crate::engine::download_tracker::current_task_active()
                || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        })
        .ok_or_else(SurfaceError::canceled)?;
    let cached = {
        SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&key)
            .filter(|surface| {
                ReusePolicy::online().accepts(surface) && matches_selected_plan(surface, build)
            })
    };
    if let Some(surface) = cached {
        remember_plan_class(build, &surface, generation);
        return Ok(surface);
    }
    let execution = surface_extract::runtime::execution::for_current_plan(build, generation);
    let surface = Arc::new(
        execution.run(|| load_or_build_planned(request, &key, cancel, generation, Some(build)))?,
    );
    if cancel.load(Ordering::Relaxed)
        || !crate::engine::download_tracker::current_task_active()
        || !crate::engine::download_tracker::is_cancel_generation_current(generation)
    {
        return Err(SurfaceError::canceled().into());
    }
    remember_plan_class(build, &surface, generation);
    SURFACES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(key, surface.clone());
    Ok(surface)
}

/// Records a fully decoded single-acquisition build with the runtime execution planner, so
/// later estimates and backend choices for similar plans are calibrated. Incomplete or
/// multi-acquisition surfaces teach it nothing.
fn remember_plan_class(
    plan: &crate::engine::lidar::plan::RequestPlan,
    surface: &PreparedOverlay,
    generation: u64,
) {
    if plan.remote.is_none()
        && surface.catalog_complete
        && surface.preparation_report.complete()
        && matches_selected_plan(surface, plan)
        && let [acquisition] = surface.preparation_report.acquisitions.as_slice()
        && let [planned] = plan.coverage.acquisitions.as_slice()
        && acquisition.acquisition_id == planned.id
        && acquisition.nodes.decoded_nodes == acquisition.nodes.selected_nodes
    {
        surface_extract::runtime::execution::remember_complete(
            plan,
            generation,
            acquisition.nodes.accepted_points,
        );
    }
}

fn load_or_build(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
) -> Result<PreparedOverlay, PreparationFailure> {
    load_or_build_planned(request, key, cancel, generation, None)
}

/// True when `surface` was built from exactly the plan's acquisitions, frame, footprint and
/// resolution, i.e. it is interchangeable with a fresh build of that plan.
fn matches_selected_plan(
    surface: &PreparedOverlay,
    plan: &crate::engine::lidar::plan::RequestPlan,
) -> bool {
    surface.remote_selection == plan.remote_selection_identity()
        && surface.source_details == plan.source_details()
        && surface.acquisition_ids == plan.coverage.ids()
        && surface.frame == plan.geometry.frame
        && plan
            .geometry
            .rings
            .first()
            .is_some_and(|ring| surface.coverage_ring == ring_to_wgs84(ring, &plan.geometry.frame))
        // Legacy exact products bind the full geometry through their frozen
        // source selection, but only recorded the first ring explicitly.
        && (surface.coverage_rings.is_empty()
            || surface.coverage_rings == multipart_coverage(&plan.geometry.rings, &plan.geometry.frame))
        && surface.resolution_m == plan.request.dsm_resolution_m
}

/// Wraps [`load_or_build_planned_inner`] in a build reservation and records the job's timing
/// and outcome for the ETA model. Cancellation is not counted as a failure.
fn load_or_build_planned(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
) -> Result<PreparedOverlay, PreparationFailure> {
    surface_extract::runtime::reset_compiled();
    let started = std::time::Instant::now();
    let result = surface_extract::runtime::with_build_reservation(cancel, || {
        load_or_build_planned_inner(request, key, cancel, generation, selected)
    });
    surface_extract::runtime::observe_job(
        started,
        result.is_ok(),
        result
            .as_ref()
            .is_err_and(|failure: &PreparationFailure| failure.code == SurfaceErrorCode::Canceled),
    );
    result
}

/// Reuses the on-disk surface when it is acceptable (and matches `selected`, if given),
/// otherwise extracts DSM/DTM planes from each acquisition into a temporary directory and
/// publishes it atomically. Checks cancellation between every acquisition and tile. An
/// acquisition that fails non-fatally is recorded in the report and skipped, leaving a partial
/// surface. Blocks on I/O and CPU/GPU work: worker threads only.
fn load_or_build_planned_inner(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
) -> Result<PreparedOverlay, PreparationFailure> {
    load_or_build_planned_once(request, key, cancel, generation, selected, true)
}

fn load_or_build_planned_once(
    request: &PairRequest,
    key: &str,
    cancel: &Arc<AtomicBool>,
    generation: u64,
    selected: Option<&crate::engine::lidar::plan::RequestPlan>,
    allow_fallback: bool,
) -> Result<PreparedOverlay, PreparationFailure> {
    request.validate()?;
    let check_cancel = || {
        if cancel.load(Ordering::Relaxed)
            || !crate::engine::download_tracker::current_task_active()
            || !crate::engine::download_tracker::is_cancel_generation_current(generation)
        {
            Err(SurfaceError::canceled())
        } else {
            Ok(())
        }
    };
    check_cancel()?;
    let root = cache::Store::Surfaces.path().ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "the LiDAR surface cache is not configured",
        )
    })?;
    let directory = root.join(key);
    if let Some(surface) = load_surface(&directory).filter(|surface| {
        ReusePolicy::online().accepts(surface)
            && selected.is_none_or(|plan| matches_selected_plan(surface, plan))
    }) {
        DISK_HITS.fetch_add(1, Ordering::Relaxed);
        index_surface(key, &directory, &surface);
        set_last_event(format!("Reused cached LiDAR surface for {}", request.label));
        return Ok(surface);
    }

    let resolved;
    let selected = if let Some(selected) = selected {
        selected
    } else {
        resolved =
            crate::engine::lidar::plan::RequestPlan::resolve(&expanded_for_miss(request), cancel)?;
        &resolved
    };
    check_cancel()?;
    surface_extract::memory::admit_bytes(selected.working_peak()?)?;
    surface_extract::runtime::mark_compiled();
    let build = &selected.request;
    let coverage = &selected.coverage;
    let frame = selected.geometry.frame;
    let rings = &selected.geometry.rings;
    let crops = &selected.geometry.crops;
    let bounds = bounds_for_rings(rings, &frame)
        .ok_or_else(|| geometry::invalid_geometry("empty LiDAR crop"))?;
    let (request_kind, attribution) = surface_attribution(build, rings, &frame);
    let _kind_trigger = crate::engine::download_tracker::set_download_trigger(match request_kind {
        SurfaceRequestKind::Link => {
            crate::engine::download_tracker::DownloadTrigger::LidarLinkCorridor
        }
        SurfaceRequestKind::Blob => {
            crate::engine::download_tracker::DownloadTrigger::LidarProximityBlob
        }
    });
    let temporary = root.join(format!(
        ".{key}.tmp-{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&temporary).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("could not create the ITM surface workspace: {error}"),
        )
    })?;
    let cleanup = TemporaryDirectory(temporary.clone());
    let prefix = format!(
        "g{}-{}",
        std::process::id(),
        NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed)
    );
    let mut planes = WrittenSurfacePlanes::default();
    let mut preparation_report = PreparationReport::default();
    let mut accepted_points = 0u64;
    let mut supplied_surfaces = Vec::new();
    let mut supplied_manifests = Vec::new();
    let mut source_order = Vec::new();
    let mut compile_config = surface_extract::runtime::current_config();
    if compile_config.backend == surface_extract::runtime::SurfaceBackend::Auto
        && (!coverage.catalog_complete || coverage.acquisitions.len() != 1 || crops.len() != 1)
    {
        compile_config.backend = surface_extract::runtime::SurfaceBackend::Cpu;
    }
    let mut executed_acquisitions = 0;
    for (index, acquisition) in coverage.acquisitions.iter().enumerate() {
        check_cancel()?;
        if !allow_fallback
            && index > 0
            && coverage.acquisitions[index - 1]
                .id
                .split_once("::")
                .map(|id| id.0)
                != acquisition.id.split_once("::").map(|id| id.0)
            && (accepted_points != 0 || !supplied_surfaces.is_empty())
            && (StagedCoverage {
                directory: &temporary,
                planes: &planes,
                supplied: &supplied_surfaces,
                order: &source_order,
                selected,
                generation,
            })
            .covers_request(cancel)?
        {
            // Remaining frozen alternatives stay untouched once an earlier
            // provider's actual products cover every requested output cell.
            break;
        }
        executed_acquisitions = index + 1;
        // One decode pass yields both surfaces. Fetching the acquisition once
        // per surface would download and decompress every tile twice.
        let supplied_held_before = memory::local_surfaces_bytes(&supplied_surfaces);
        let extraction_available = surface_extract::memory::available()
            .saturating_sub(selected.working_metadata_bytes()?)
            .saturating_sub(supplied_held_before);
        let extraction = surface_extract::runtime::with_config(compile_config, || {
            surface_extract::memory::with_available(extraction_available, || {
                if let Ok(Some(plan)) = &selected.acquisitions[index] {
                    return surface_extract::build_surfaces_from_plan(plan, cancel, generation);
                }
                if let Some(remote) = selected.remote.as_ref().filter(|remote| {
                    remote
                        .assets
                        .iter()
                        .any(|asset| asset.acquisition_id == acquisition.id)
                }) {
                    let assets: Vec<_> = remote
                        .assets
                        .iter()
                        .filter(|asset| asset.acquisition_id == acquisition.id)
                        .cloned()
                        .collect();
                    let ctx = crate::engine::lidar::remote::ReadContext {
                        cancel: cancel.clone(),
                        generation,
                        bounds: crate::engine::lidar::remote::area_bounds(&selected.geometry),
                    };
                    let point_assets: Vec<_> = assets
                        .iter()
                        .filter(|asset| {
                            matches!(
                                asset.kind,
                                crate::engine::lidar::remote::AssetKind::Ept
                                    | crate::engine::lidar::remote::AssetKind::Copc
                                    | crate::engine::lidar::remote::AssetKind::Las
                                    | crate::engine::lidar::remote::AssetKind::CsvPair
                            )
                        })
                        .cloned()
                        .collect();
                    if let Err(error) = &selected.acquisitions[index] {
                        return Err(error.clone());
                    }
                    if !point_assets.is_empty() {
                        let plan = selected.remote_points[index].as_ref().ok_or_else(|| {
                            SurfaceError::new(
                                SurfaceErrorCode::SurfaceIncomplete,
                                "Remote point dependencies were not frozen during planning",
                            )
                        })?;
                        return surface_extract::remote_points::build_planned(
                            plan,
                            &selected.geometry,
                            build.dsm_resolution_m,
                            &ctx,
                        );
                    }
                    let supplied_count_before = supplied_surfaces.len();
                    let raster_plan = selected.remote_rasters[index].as_ref().ok_or_else(|| {
                        SurfaceError::new(
                            SurfaceErrorCode::SurfaceIncomplete,
                            "Numeric raster dependencies were not frozen during planning",
                        )
                    })?;
                    let mut asset_error = None;
                    for asset in &assets {
                        let additional_held = memory::local_surfaces_bytes(&supplied_surfaces)
                            .saturating_sub(supplied_held_before);
                        let available =
                            surface_extract::memory::available().saturating_sub(additional_held);
                        let supplied = surface_extract::memory::with_available(available, || {
                            remote::build_supplied_planned(
                                raster_plan,
                                asset,
                                &selected.geometry,
                                build.dsm_resolution_m,
                                &ctx,
                            )
                        });
                        let supplied = match supplied {
                            Ok(supplied) => supplied,
                            Err(error) if error.code == SurfaceErrorCode::NoAcquisitionCoverage => {
                                continue;
                            }
                            Err(error) if crate::engine::lidar::report::fatal(&error) => {
                                return Err(error);
                            }
                            Err(error) => {
                                asset_error.get_or_insert(error);
                                continue;
                            }
                        };
                        let start = supplied_surfaces.len();
                        supplied_surfaces.extend(supplied.surfaces);
                        source_order
                            .extend((start..supplied_surfaces.len()).map(SurfaceProduct::Supplied));
                        supplied_manifests.extend(supplied.manifests);
                    }
                    if let Some(error) = asset_error {
                        return Err(error);
                    }
                    if supplied_surfaces.len() == supplied_count_before {
                        return Err(SurfaceError::new(
                            SurfaceErrorCode::NoAcquisitionCoverage,
                            "Acquisition rasters contain no valid height samples in the requested area",
                        ));
                    }
                    return Ok(surface_extract::SurfaceBuild {
                        pairs: Vec::new(),
                        report: Default::default(),
                    });
                }
                match &selected.acquisitions[index] {
                    Ok(Some(plan)) => {
                        surface_extract::build_surfaces_from_plan(plan, cancel, generation)
                    }
                    Ok(None) => surface_extract::build_surfaces_from_laz(
                        Path::new(&acquisition.ept_url),
                        &frame,
                        None,
                        build.dsm_resolution_m,
                        rings,
                        crops,
                        cancel,
                    ),
                    Err(error) => Err(error.clone()),
                }
            })
        });
        check_cancel()?;
        let requested_bounds = crops.iter().fold(
            [
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ],
            |b, c| [b[0].min(c.0), b[1].max(c.1), b[2].min(c.2), b[3].max(c.3)],
        );
        let pairs = match extraction {
            Ok(extraction) => {
                if !extraction.report.failed_nodes.is_empty() {
                    crate::engine::lidar::plan::automatic::record_failure(build, &acquisition.id);
                    set_last_event(format!(
                        "LiDAR source {} has failed tiles; trying available fallback sources",
                        crate::engine::lidar::plan::automatic::source_label(&acquisition.id)
                    ));
                }
                accepted_points = accepted_points.saturating_add(extraction.report.accepted_points);
                preparation_report.push(AcquisitionReport {
                    acquisition_id: acquisition.id.clone(),
                    nodes: extraction.report,
                    failure: None,
                    requested_bounds,
                })?;
                extraction.pairs
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error.into()),
            Err(error) => {
                if error.code != SurfaceErrorCode::NoAcquisitionCoverage {
                    crate::engine::lidar::plan::automatic::record_failure(build, &acquisition.id);
                }
                set_last_event(format!(
                    "LiDAR source {}: {}; trying available fallback sources",
                    crate::engine::lidar::plan::automatic::source_label(&acquisition.id),
                    error.reason()
                ));
                preparation_report.push(AcquisitionReport {
                    acquisition_id: acquisition.id.clone(),
                    nodes: Default::default(),
                    failure: Some(error),
                    requested_bounds,
                })?;
                continue;
            }
        };

        // One pair of rasters per tile per acquisition. The two lists are read
        // back in lockstep, so both must be appended in the same order.
        //
        // The DSM and DTM the pipeline produced are not themselves stored: the
        // difference between them is the only thing anything ever read, and
        // keeping both to answer that cost eight bytes a pixel where one does.
        for (tile, pair) in pairs.iter().enumerate() {
            check_cancel()?;
            let plane_index = planes.obstruction_files.len();
            planes.write_pair(
                PlaneGeneration {
                    directory: &temporary,
                    prefix: &prefix,
                    acquisition: index,
                    tile,
                },
                pair,
                cancel,
            )?;
            source_order.push(SurfaceProduct::Native(plane_index));
        }
    }

    let effective_prefix;
    let selected = if executed_acquisitions < coverage.acquisitions.len() {
        effective_prefix = crate::engine::lidar::plan::automatic::executed_prefix(
            selected,
            executed_acquisitions,
        )?;
        &effective_prefix
    } else {
        selected
    };
    let build = &selected.request;
    let coverage = &selected.coverage;
    let source_details = selected.source_details();
    let mut fallback_discovery_incomplete = false;
    if allow_fallback
        && request.catalog_source_id.as_deref()
            == Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID)
        && (!preparation_report.complete()
            || !coverage.catalog_complete
            || coverage.covered_fraction < 1.0
            || !(StagedCoverage {
                directory: &temporary,
                planes: &planes,
                supplied: &supplied_surfaces,
                order: &source_order,
                selected,
                generation,
            })
            .covers_request(cancel)?
            || (accepted_points == 0 && supplied_surfaces.is_empty()))
    {
        let available = surface_extract::memory::available()
            .saturating_sub(memory::local_surfaces_bytes(&supplied_surfaces))
            .saturating_sub(selected.working_metadata_bytes()?);
        let fallback = surface_extract::memory::with_available(available, || {
            crate::engine::lidar::plan::automatic::fallback(selected, cancel)
        });
        match fallback {
            Ok(fallback) => {
                // Preserve original frozen inputs, release staged products,
                // then compile the extended selection exactly once. All added
                // transfers use the existing generation and normal progress.
                drop(planes);
                drop(supplied_surfaces);
                drop(supplied_manifests);
                drop(source_order);
                drop(preparation_report);
                drop(cleanup);
                return load_or_build_planned_once(
                    request,
                    key,
                    cancel,
                    generation,
                    Some(&fallback),
                    false,
                );
            }
            Err(error) if crate::engine::lidar::report::fatal(&error) => return Err(error.into()),
            Err(error) => {
                fallback_discovery_incomplete =
                    error.code != SurfaceErrorCode::NoAcquisitionCoverage;
            }
        }
    }

    if accepted_points == 0 && supplied_surfaces.is_empty() {
        let error = preparation_report.acquisitions.iter().find_map(|a| {
            a.failure.clone().or_else(|| {
                a.nodes.failed_nodes.first().map(|node| {
                    SurfaceError::new(
                        node.error.code,
                        format!("node {}: {}", node.key, node.error.detail),
                    )
                })
            })
        });
        return Err(PreparationFailure {
            error: error.unwrap_or_else(|| {
                SurfaceError::new(
                    SurfaceErrorCode::NoAcquisitionCoverage,
                    "successfully decoded sources contain no accepted points in the requested area",
                )
            }),
            source: Some(ResultSourceReport {
                origin_lat: frame.origin_lat,
                origin_lon: frame.origin_lon,
                bearing_rad: frame.bearing_rad,
                catalog_complete: coverage.catalog_complete,
                catalog_footprint_fraction: Some(coverage.covered_fraction),
                preparation: preparation_report,
                omitted_failures: 0,
            }),
        });
    }
    if request.catalog_source_id.as_deref()
        != Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID)
    {
        source_order.clear();
    }
    let mut manifest = SurfaceManifest {
        format: SURFACE_FORMAT,
        origin_lat: frame.origin_lat,
        origin_lon: frame.origin_lon,
        bearing_rad: frame.bearing_rad,
        resolution_m: build.dsm_resolution_m,
        product_identity: [0; 32],
        source_details,
        acquisition_ids: coverage.ids(),
        lidar_coverage_fraction: Some(coverage.covered_fraction),
        catalog_complete: coverage.catalog_complete && !fallback_discovery_incomplete,
        preparation_report,
        obstruction_files: planes.obstruction_files,
        ground_files: planes.ground_files,
        density_files: planes.density_files,
        support_files: planes.support_files,
        support_summary: planes.support_summary,
        supplied_surfaces: supplied_manifests,
        source_order,
        remote_selection: selected.remote_selection_identity(),
        dsm_source: Some(request.dsm_source),
        catalog_source_id: request.catalog_source_id.clone(),
        catalog_revision: request.catalog_revision,
        coverage_ring: ring_to_wgs84(&rings[0], &frame),
        coverage_rings: multipart_coverage(rings, &frame),
        request_kind: Some(request_kind),
        attribution,
        bounds: Some(bounds),
        ordering_digest: None,
        fingerprint: None,
        payload_identity: None,
    };
    manifest.product_identity = manifest.selection_identity();
    write_surface_manifest(&temporary, &manifest)?;

    let temporary_automatic_fallback = !manifest.catalog_complete
        && request.catalog_source_id.as_deref()
            == Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID);
    let surface = if allow_fallback && !temporary_automatic_fallback {
        publish_surface(&temporary, &directory, cancel, &check_cancel)?
    } else {
        publish_surface_with_recovery(&temporary, &directory, cancel, &check_cancel, true)?
    };
    drop(cleanup);
    BUILDS.fetch_add(1, Ordering::Relaxed);
    let persisted = surface
        .disk_identity
        .as_ref()
        .is_some_and(|(path, _)| path == &directory);
    if persisted {
        index_surface(key, &directory, &surface);
    }
    set_last_event(format!(
        "Built {}LiDAR surface for {} from {} acquisition(s): {}",
        if persisted {
            "and cached "
        } else {
            "in-memory "
        },
        request.label,
        coverage.acquisitions.len(),
        hybrid_coverage_label(coverage.covered_fraction)
    ));
    Ok(surface)
}

/// Validates the union at output-cell centers inside requested rings only.
/// Masked pixels outside nonrectangular or multipart requests are irrelevant.
struct StagedCoverage<'a> {
    directory: &'a Path,
    planes: &'a WrittenSurfacePlanes,
    supplied: &'a Vec<FrozenLocalSurface>,
    order: &'a [SurfaceProduct],
    selected: &'a crate::engine::lidar::plan::RequestPlan,
    generation: u64,
}

impl StagedCoverage<'_> {
    fn covers_request(&self, cancel: &AtomicBool) -> crate::engine::lidar::SurfaceResult<bool> {
        use rayon::prelude::*;
        let task = crate::engine::download_tracker::current_task_cancellation();
        let active = || {
            if cancel.load(Ordering::Relaxed)
                || task
                    .as_ref()
                    .is_some_and(|flag| flag.load(Ordering::Relaxed) != 1)
                || !crate::engine::download_tracker::is_cancel_generation_current(self.generation)
            {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        };
        let mut remaining = surface_extract::memory::available()
            .saturating_sub(self.selected.working_metadata_bytes()?)
            .saturating_sub(memory::local_surfaces_bytes(self.supplied));
        let mut native = Vec::new();
        for (obstruction_file, support_file) in self
            .planes
            .obstruction_files
            .iter()
            .zip(&self.planes.support_files)
        {
            active()?;
            let obstruction = surface_extract::memory::with_available(remaining, || {
                geometry::read_obstruction_raster(
                    &self.directory.join(obstruction_file),
                    self.selected.request.dsm_resolution_m,
                )
            })?;
            remaining = remaining.saturating_sub(memory::capacity(&obstruction.levels));
            let support = surface_extract::memory::with_available(remaining, || {
                geometry::read_support_raster(&self.directory.join(support_file), &obstruction)
            })?;
            remaining = remaining.saturating_sub(memory::capacity(&support.cells));
            native.push((obstruction, support));
        }
        let policy = crate::engine::propagation::settings().itm_dsm.ground_policy;
        let geometry = &self.selected.geometry;
        let resolution = self.selected.request.dsm_resolution_m;
        let inside = |x: f64, y: f64| -> crate::engine::lidar::SurfaceResult<bool> {
            for ring in &geometry.rings {
                active()?;
                let Some(&last) = ring.last() else {
                    continue;
                };
                let mut previous = last;
                let mut inside = false;
                for (index, &current) in ring.iter().enumerate() {
                    if index.is_multiple_of(1024) {
                        active()?;
                    }
                    if (previous.1 > y) != (current.1 > y) {
                        let crossing = (current.0 - previous.0) * (y - previous.1)
                            / (current.1 - previous.1)
                            + previous.0;
                        if x < crossing {
                            inside = !inside;
                        }
                    }
                    previous = current;
                }
                if inside {
                    return Ok(true);
                }
            }
            Ok(false)
        };
        let gap = AtomicBool::new(false);
        // Raster I/O is complete before entering the shared bounded CPU pool.
        // Independent rows share its configured worker budget with other jobs.
        surface_extract::runtime::cpu_stage(cancel, || {
            let _validation = surface_extract::compiler::span(
                surface_extract::compiler::BuildStage::ValidatePublish,
                0,
                1,
            );
            let checked = geometry
                .crops
                .par_iter()
                .map(|&(min_x, max_x, min_y, max_y)| {
                    let width = ((max_x - min_x) / resolution).ceil() as usize;
                    let height = ((max_y - min_y) / resolution).ceil() as usize;
                    (0..height)
                        .into_par_iter()
                        .map(|row| -> crate::engine::lidar::SurfaceResult<u64> {
                            active()?;
                            let mut checked = 0;
                            for col in 0..width {
                                if col.is_multiple_of(32) {
                                    active()?;
                                    if gap.load(Ordering::Relaxed) {
                                        return Ok(checked);
                                    }
                                }
                                let x = min_x + (col as f64 + 0.5) * resolution;
                                let y = max_y - (row as f64 + 0.5) * resolution;
                                if !inside(x, y)? {
                                    continue;
                                }
                                checked += 1;
                                let location = (!self.supplied.is_empty())
                                    .then(|| geometry.frame.inverse(x, y));
                                let covered = self.order.iter().any(|product| match *product {
                                    SurfaceProduct::Supplied(index) => {
                                        self.supplied.get(index).is_some_and(|surface| {
                                            location.is_some_and(|(lat, lon)| {
                                                surface.height.nearest(lat, lon).is_some()
                                            })
                                        })
                                    }
                                    SurfaceProduct::Native(index) => {
                                        native.get(index).is_some_and(|(obstruction, support)| {
                                            obstruction.cell_at(x, y).is_some_and(|(c, r)| {
                                                obstruction.get(c, r).is_some()
                                                    && support.get(c, r).is_some_and(|cell| {
                                                        support::rejection(
                                                            cell,
                                                            obstruction.resolution_m,
                                                            policy,
                                                        )
                                                        .is_none()
                                                    })
                                            })
                                        })
                                    }
                                });
                                if !covered {
                                    gap.store(true, Ordering::Relaxed);
                                    return Ok(checked);
                                }
                            }
                            Ok(checked)
                        })
                        .try_reduce(|| 0, |a, b| Ok(a + b))
                })
                .try_reduce(|| 0, |a, b| Ok(a + b))?;
            active()?;
            Ok(checked > 0 && !gap.load(Ordering::Relaxed))
        })
    }
}

#[derive(Default)]
struct WrittenSurfacePlanes {
    obstruction_files: Vec<String>,
    ground_files: Vec<String>,
    density_files: Vec<String>,
    support_files: Vec<String>,
    support_summary: SupportSummary,
}
/// Where one tile's planes go in a staging directory. `prefix` is unique per build so generation
/// names never collide with planes a reader still holds.
struct PlaneGeneration<'a> {
    directory: &'a Path,
    prefix: &'a str,
    acquisition: usize,
    tile: usize,
}
impl WrittenSurfacePlanes {
    /// Writes one tile's obstruction, decimated ground, density and support planes and records
    /// their names. The four lists stay index-aligned, as the loader reads them positionally.
    /// Runs as a CPU stage so it counts against the build's CPU concurrency.
    fn write_pair(
        &mut self,
        generation: PlaneGeneration<'_>,
        pair: &surface_extract::SurfacePair,
        cancel: &AtomicBool,
    ) -> crate::engine::lidar::SurfaceResult<()> {
        surface_extract::runtime::cpu_stage(cancel, || {
            self.write_pair_inner(generation, pair, cancel)
        })
    }
    fn write_pair_inner(
        &mut self,
        generation: PlaneGeneration<'_>,
        pair: &surface_extract::SurfacePair,
        cancel: &AtomicBool,
    ) -> crate::engine::lidar::SurfaceResult<()> {
        let prefix = generation.prefix;
        let index = generation.acquisition;
        let tile = generation.tile;
        let obstruction_file = format!("{prefix}-obs-{index}-{tile}.tif");
        let obstruction = pair.try_obstruction_cancellable(cancel)?;
        surface_extract::write_obstruction_geotiff(
            &generation.directory.join(&obstruction_file),
            &obstruction,
        )?;
        self.obstruction_files.push(obstruction_file);

        let ground_file = format!("{prefix}-gnd-{index}-{tile}.tif");
        surface_extract::write_geotiff(
            &generation.directory.join(&ground_file),
            &pair.dtm.try_decimated_cancellable(cancel)?,
        )?;
        self.ground_files.push(ground_file);

        // Diagnostic non-bare return share. Return counts are not pulse
        // penetration and do not directly drive RF attenuation.
        let density_file = format!("{prefix}-den-{index}-{tile}.tif");
        surface_extract::write_density_geotiff(
            &generation.directory.join(&density_file),
            &pair.try_density()?,
        )?;
        self.density_files.push(density_file);
        // This is a private staged generation. The blob writer is not an
        // atomic replacement API for already-published files.
        let support_file = format!("{prefix}-sup-{index}-{tile}.bin");
        geometry::write_support_raster(&generation.directory.join(&support_file), pair.support())?;
        self.support_summary
            .add_raster(pair.support(), &obstruction);
        self.support_files.push(support_file);
        Ok(())
    }
}
/// Serializes the manifest into the staging directory. Last file written, but not yet the
/// publication: [`publish_surface`] moves it into place. Bounded to 64 MiB of JSON.
fn write_surface_manifest(
    temporary: &Path,
    manifest: &SurfaceManifest,
) -> crate::engine::lidar::SurfaceResult<()> {
    if !manifest.preparation_report.valid() {
        return Err(SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "invalid source report",
        ));
    }
    let _encoding = surface_extract::compiler::span(
        surface_extract::compiler::BuildStage::EncodeCompress,
        0,
        1,
    );
    let mut manifest_bytes = surface_extract::encoding::MetadataBuffer::new(64 * 1024 * 1024);
    serde_json::to_writer_pretty(&mut manifest_bytes, manifest).map_err(|error| {
        SurfaceError::new(
            if error.is_io() {
                SurfaceErrorCode::SurfaceTooLarge
            } else {
                SurfaceErrorCode::CacheSerializationFailed
            },
            format!("could not serialize the ITM surface manifest: {error}"),
        )
    })?;
    let bytes = manifest_bytes.into_inner();
    drop(_encoding);
    let _write = surface_extract::compiler::span(
        surface_extract::compiler::BuildStage::Write,
        bytes.len() as u64,
        1,
    );
    std::fs::write(temporary.join("surface.json"), bytes).map_err(|error| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            format!("could not write the ITM surface manifest: {error}"),
        )
    })?;

    Ok(())
}

/// Status-line wording for how much of a request fell inside LiDAR catalog footprints.
fn hybrid_coverage_label(covered_fraction: f64) -> String {
    let lidar_percent = (covered_fraction.clamp(0.0, 1.0) * 100.0).round() as u8;
    if lidar_percent >= 100 {
        "catalog footprints cover approximately 100% of request probes".to_string()
    } else {
        format!(
            "catalog footprints cover approximately {lidar_percent}% of request probes; {}% outside catalog footprints",
            100 - lidar_percent
        )
    }
}

impl SurfaceManifest {
    /// Sanity-checks everything read from disk (frame, resolution, size caps, coordinates, and
    /// that `product_identity` matches the recorded selection) so a corrupt or tampered manifest
    /// is a cache miss rather than a panic or an unbounded allocation.
    fn valid_selection(&self) -> bool {
        geometry::LocalFrame::aligned(self.origin_lat, self.origin_lon, self.bearing_rad)
            .validate()
            .is_ok()
            && self.resolution_m.is_finite()
            && self.resolution_m > 0.0
            && self.resolution_m <= 10_000_000.0
            && self.source_details.len() <= 4096
            && (self.source_order.is_empty() || {
                let expected = self
                    .obstruction_files
                    .len()
                    .saturating_add(self.supplied_surfaces.len());
                self.source_order.len() == expected
                    && self.source_order.iter().all(|product| match *product {
                        SurfaceProduct::Native(index) => index < self.obstruction_files.len(),
                        SurfaceProduct::Supplied(index) => index < self.supplied_surfaces.len(),
                    })
                    && self.source_order.iter().collect::<HashSet<_>>().len() == expected
            })
            && self.source_details.iter().all(|detail| {
                detail.valid() && detail.requested_grid_spacing_m == self.resolution_m
            })
            && self.product_identity == self.selection_identity()
            && self.coverage_ring.len() <= 1_000_000
            && self
                .coverage_ring
                .iter()
                .all(|&(lon, lat)| geometry::valid_coordinate(lat, lon))
            && self.coverage_rings.len() <= 4096
            && self
                .coverage_rings
                .iter()
                .try_fold(0_usize, |total, ring| total.checked_add(ring.len()))
                .is_some_and(|total| total <= 1_000_000)
            && (self.coverage_rings.is_empty()
                || (self.coverage_rings.first() == Some(&self.coverage_ring)
                    && self.coverage_rings.iter().all(|ring| {
                        ring.len() >= 4
                            && ring.first() == ring.last()
                            && ring
                                .iter()
                                .all(|&(lon, lat)| geometry::valid_coordinate(lat, lon))
                    })))
            && self.bounds.is_none_or(|b| {
                geometry::valid_coordinate(b.south, b.west)
                    && geometry::valid_coordinate(b.north, b.east)
                    && b.south <= b.north
            })
    }

    /// Digest of what the surface was built from (algorithm version, resolution, catalog
    /// selection, frame, footprint), not of its pixels.
    fn selection_identity(&self) -> [u8; 32] {
        let legacy = crate::engine::coverage_cache::stable_digest(&(
            ALGORITHM_VERSION,
            self.resolution_m,
            &self.source_details,
            &self.acquisition_ids,
            self.origin_lat,
            self.origin_lon,
            self.bearing_rad,
            &self.coverage_ring,
        ));
        let identity = if self.supplied_surfaces.is_empty()
            && self.catalog_source_id.is_none()
            && self.catalog_revision.is_none()
            && self.remote_selection.is_none()
        {
            legacy
        } else {
            crate::engine::coverage_cache::stable_digest(&(
                legacy,
                &self.catalog_source_id,
                self.catalog_revision,
                self.remote_selection,
                &self.supplied_surfaces,
            ))
        };
        let identity = if self.source_order.is_empty() {
            identity
        } else {
            crate::engine::coverage_cache::stable_digest(&(identity, &self.source_order))
        };
        if self.coverage_rings.is_empty() {
            identity
        } else {
            crate::engine::coverage_cache::stable_digest(&(identity, &self.coverage_rings))
        }
    }

    /// Publication receipt for just the staged raster planes. Renaming within
    /// the cache root preserves these file sizes and modification times.
    fn payload_file_identity(&self, directory: &Path) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for name in self.files() {
            if !valid_surface_filename(name) {
                return None;
            }
            let metadata = std::fs::symlink_metadata(directory.join(name)).ok()?;
            if !metadata.is_file() {
                return None;
            }
            let time = metadata
                .modified()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?;
            digest.update((name.len() as u64).to_le_bytes());
            digest.update(name.as_bytes());
            digest.update(metadata.len().to_le_bytes());
            digest.update(time.as_nanos().to_le_bytes());
        }
        Some(digest.finalize().into())
    }

    fn files(&self) -> impl Iterator<Item = &str> {
        self.obstruction_files
            .iter()
            .chain(&self.ground_files)
            .chain(&self.density_files)
            .chain(&self.support_files)
            .map(String::as_str)
    }
}

/// Manifest file names come from disk, so only plain short names are allowed; this keeps a
/// crafted manifest from reading or deleting files outside the surface directory.
fn valid_surface_filename(file: &str) -> bool {
    !file.is_empty()
        && file.len() < 200
        && file
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        && file != "."
        && file != ".."
}

/// A whole manifest becomes visible only after every uniquely named plane has
/// arrived. The previous manifest and its files survive any earlier failure.
/// An incomplete refresh cannot replace a useful prior generation: successful
/// points alone cannot prove that incomplete discovery preserved its support.
fn publish_surface(
    temporary: &Path,
    directory: &Path,
    cancel: &AtomicBool,
    check_cancel: &(impl Fn() -> Result<(), SurfaceError> + Sync),
) -> Result<PreparedOverlay, PreparationFailure> {
    publish_surface_with_recovery(temporary, directory, cancel, check_cancel, false)
}

fn publish_surface_with_recovery(
    temporary: &Path,
    directory: &Path,
    cancel: &AtomicBool,
    check_cancel: &(impl Fn() -> Result<(), SurfaceError> + Sync),
    allow_memory_recovery: bool,
) -> Result<PreparedOverlay, PreparationFailure> {
    surface_extract::runtime::cpu_stage(cancel, || {
        Ok(publish_surface_inner(
            temporary,
            directory,
            check_cancel,
            allow_memory_recovery,
        ))
    })?
}
/// Holds `PUBLICATION_LOCK` for writing while it moves planes into place, switches the manifest
/// (the commit point) and only then deletes planes the old manifest alone referenced. Readers
/// hold the read side, so none sees a half-published generation.
fn publish_surface_inner(
    temporary: &Path,
    directory: &Path,
    check_cancel: &impl Fn() -> Result<(), SurfaceError>,
    allow_memory_recovery: bool,
) -> Result<PreparedOverlay, PreparationFailure> {
    let _validation = surface_extract::compiler::span(
        surface_extract::compiler::BuildStage::ValidatePublish,
        0,
        1,
    );
    let mut surface = load_surface(temporary).ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::SurfaceIncomplete,
            "staged surface did not validate",
        )
    })?;
    let manifest_bytes = read_manifest_bytes(&temporary.join("surface.json")).ok_or_else(|| {
        SurfaceError::new(
            SurfaceErrorCode::CacheSerializationFailed,
            "staged manifest exceeded its bounded input allowance",
        )
    })?;
    let mut manifest: SurfaceManifest = serde_json::from_slice(&manifest_bytes).map_err(|e| {
        SurfaceError::new(SurfaceErrorCode::CacheSerializationFailed, e.to_string())
    })?;
    manifest.ordering_digest = Some(surface.ordering_digest);
    manifest.fingerprint = Some(surface.cache_fingerprint());
    manifest.payload_identity = manifest.payload_file_identity(temporary);
    let mut updated_manifest = surface_extract::encoding::MetadataBuffer::new(64 * 1024 * 1024);
    serde_json::to_writer_pretty(&mut updated_manifest, &manifest).map_err(|error| {
        SurfaceError::new(
            if error.is_io() {
                SurfaceErrorCode::SurfaceTooLarge
            } else {
                SurfaceErrorCode::CacheSerializationFailed
            },
            format!("could not serialize the ITM surface manifest: {error}"),
        )
    })?;
    let manifest_bytes = updated_manifest.into_inner();
    check_cancel()?;
    let _publication = PUBLICATION_LOCK.write().unwrap_or_else(|e| e.into_inner());
    if !surface.catalog_complete || !surface.preparation_report.complete() {
        // Validate disk fallback even when no warm Arc exists. The publication
        // lock keeps this decision and the following commit in one generation.
        let remaining = surface_extract::memory::available()
            .saturating_sub(surface.decoded_bytes())
            .saturating_sub(128 * 1024 * 1024);
        let previous_useful =
            surface_extract::memory::with_available(remaining, || load_surface_unlocked(directory))
                .filter(|old| {
                    old.support_summary.conservative_usable_cells > 0
                        || old.support_summary.legacy_usable_cells > 0
                        || old.local_surfaces.iter().any(|surface| {
                            surface
                                .height
                                .tile
                                .dense_pixels()
                                .is_some_and(|pixels| pixels.iter().any(|value| value.is_finite()))
                        })
                });
        check_cancel()?;
        if let Some(old) = previous_useful {
            if old.ordering_digest == surface.ordering_digest
                && old.cache_fingerprint() == surface.cache_fingerprint()
            {
                return Ok(old);
            }
            if allow_memory_recovery
                && surface.catalog_source_id.as_deref()
                    == Some(crate::engine::lidar::sources::AUTOMATIC_SOURCE_ID)
                && !surface.source_order.is_empty()
            {
                // Serve newly recovered coverage without replacing the prior
                // useful disk receipt. The staging planes are fully decoded;
                // this result is deliberately excluded from the disk index.
                surface.disk_identity = None;
                return Ok(surface);
            }
            return Err(PreparationFailure {
                error: SurfaceError::new(
                    SurfaceErrorCode::SurfaceIncomplete,
                    "refresh is incomplete; retained the previous useful cached surface",
                ),
                source: Some(ResultSourceReport {
                    origin_lat: surface.frame.origin_lat,
                    origin_lon: surface.frame.origin_lon,
                    bearing_rad: surface.frame.bearing_rad,
                    catalog_complete: surface.catalog_complete,
                    catalog_footprint_fraction: surface.catalog_footprint_fraction,
                    preparation: surface.preparation_report,
                    omitted_failures: 0,
                }),
            });
        }
    }
    let previous: Option<SurfaceManifest> = read_manifest_bytes(&directory.join("surface.json"))
        .and_then(|b| serde_json::from_slice(&b).ok());
    struct StagedFiles(Vec<PathBuf>);
    impl Drop for StagedFiles {
        fn drop(&mut self) {
            for path in &self.0 {
                let _mutation = crate::engine::disk_cache::mutation_guard(path);
                if std::fs::remove_file(path).is_ok() {
                    crate::engine::disk_cache::note_file_removed(path);
                }
            }
        }
    }
    let mut staged = StagedFiles(Vec::new());
    std::fs::create_dir_all(directory).map_err(|e| {
        SurfaceError::new(SurfaceErrorCode::CacheSerializationFailed, e.to_string())
    })?;
    for file in manifest.files() {
        check_cancel()?;
        let target = directory.join(file);
        let _mutation = crate::engine::disk_cache::mutation_guard(&target);
        // Generation names must never replace a plane still referenced by a reader.
        if target.exists() {
            return Err(SurfaceError::new(
                SurfaceErrorCode::CacheSerializationFailed,
                "surface generation filename collision",
            )
            .into());
        }
        std::fs::rename(temporary.join(file), &target).map_err(|e| {
            SurfaceError::new(SurfaceErrorCode::CacheSerializationFailed, e.to_string())
        })?;
        if let Ok(metadata) = std::fs::metadata(&target) {
            crate::engine::disk_cache::note_file_written(&target, metadata.len());
        }
        staged.0.push(target);
    }
    cache::publish_manifest(
        &directory.join("surface.json"),
        &manifest_bytes,
        check_cancel,
    )?;
    staged.0.clear();
    // All decoding readers hold the publication read lock. Published Arcs own
    // their bytes, so obsolete disk planes can now be retired safely.
    if let Some(previous) = previous {
        for file in previous.files().filter(|file| valid_surface_filename(file)) {
            if !manifest.files().any(|new| new == file) {
                let path = directory.join(file);
                let _mutation = crate::engine::disk_cache::mutation_guard(&path);
                if std::fs::remove_file(&path).is_ok() {
                    crate::engine::disk_cache::note_file_removed(&path);
                }
            }
        }
    }
    surface.disk_identity = crate::engine::link_cache::metadata_inventory(directory, &|| true)
        .map(|identity| (directory.to_path_buf(), identity));
    Ok(surface)
}

/// Decodes a surface directory under the publication read lock. `None` for anything missing,
/// corrupt, over the memory allowance or from an older format.
fn load_surface(directory: &Path) -> Option<PreparedOverlay> {
    let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
    load_surface_unlocked(directory)
}

/// Reads a manifest of at most 64 MiB, refusing it when parsing could exceed the memory
/// allowance. The file must not grow while being read.
fn read_manifest_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = std::fs::File::open(path).ok()?;
    let length = usize::try_from(file.metadata().ok()?.len()).ok()?;
    // JSON strings/vectors can occupy much more than their encoded size. The
    // factor covers spare collection capacity and our fixed typed records.
    let peak = (length as u64).checked_mul(32)?.checked_add(1024 * 1024)?;
    if length > 64 * 1024 * 1024 || peak > surface_extract::memory::available() {
        return None;
    }
    let mut bytes = Vec::new();
    bytes.try_reserve_exact(length).ok()?;
    bytes.resize(length, 0);
    file.read_exact(&mut bytes).ok()?;
    if file.read(&mut [0u8; 1]).ok()? != 0 {
        return None;
    }
    Some(bytes)
}

/// [`load_surface`] without taking the lock; the caller already holds it for writing (publish) or
/// reading. Validates the manifest, then reads each plane against a shrinking memory allowance.
/// A bad density plane only drops density; any other failure rejects the whole surface.
fn load_surface_unlocked(directory: &Path) -> Option<PreparedOverlay> {
    let disk_identity = crate::engine::link_cache::metadata_inventory(directory, &|| true);
    let manifest_path = directory.join("surface.json");
    // Includes the JSON byte buffer and bounded deserialized metadata. Raster
    // loaders spend the remaining allowance as each plane becomes resident.
    let allowance = surface_extract::memory::available();
    let encoded = read_manifest_bytes(&manifest_path)?;
    let mut remaining = allowance.checked_sub(
        (encoded.capacity() as u64)
            .checked_mul(32)?
            .checked_add(1024 * 1024)?,
    )?;
    let manifest: SurfaceManifest = serde_json::from_slice(&encoded).ok()?;
    drop(encoded);
    let frame = geometry::LocalFrame::aligned(
        manifest.origin_lat,
        manifest.origin_lon,
        manifest.bearing_rad,
    );
    frame.validate().ok()?;
    if !manifest.valid_selection() {
        return None;
    }
    let mut reported_ids: Vec<_> = manifest
        .preparation_report
        .acquisitions
        .iter()
        .map(|a| a.acquisition_id.clone())
        .collect();
    reported_ids.sort();
    if reported_ids != manifest.acquisition_ids {
        return None;
    }
    if !manifest.preparation_report.valid()
        || !manifest.files().all(valid_surface_filename)
        || manifest.format != SURFACE_FORMAT
        || (manifest.supplied_surfaces.is_empty()
            && (manifest.obstruction_files.is_empty() || manifest.ground_files.is_empty()))
    {
        return None;
    }
    if manifest.obstruction_files.len() != manifest.ground_files.len()
        || manifest.support_files.len() != manifest.obstruction_files.len()
    {
        return None;
    }
    // Density is optional, but a partial list is a corrupt directory rather
    // than an older one: the planes are read back positionally.
    if !manifest.density_files.is_empty()
        && manifest.density_files.len() != manifest.obstruction_files.len()
    {
        return None;
    }
    crate::engine::disk_cache::touch(&directory.join("surface.json"));
    let ctx = crate::engine::lidar::remote::ReadContext {
        cancel: Arc::new(AtomicBool::new(false)),
        generation: crate::engine::download_tracker::current_download_generation(),
        bounds: crate::engine::lidar::net::world_bounds(),
    };
    let supplied_surfaces = surface_extract::memory::with_available(remaining, || {
        remote::load_supplied(&manifest.supplied_surfaces, &ctx)
    })
    .ok()?;
    remaining = remaining.checked_sub(memory::local_surfaces_bytes(&supplied_surfaces))?;
    let obstruction = surface_extract::memory::with_available(remaining, || {
        load_obstruction_rasters(
            directory,
            &manifest.obstruction_files,
            manifest.resolution_m,
        )
    })?;
    remaining = remaining.checked_sub(
        memory::capacity(&obstruction)
            + obstruction
                .iter()
                .map(|r| memory::capacity(&r.levels))
                .sum::<u64>(),
    )?;
    let ground = surface_extract::memory::with_available(remaining, || {
        load_rasters(
            directory,
            &manifest.ground_files,
            manifest.resolution_m * geometry::GROUND_DECIMATION as f64,
        )
    })?;
    remaining = remaining.checked_sub(
        memory::capacity(&ground)
            + ground
                .iter()
                .map(|r| memory::capacity(&r.values))
                .sum::<u64>(),
    )?;
    let mut support = Vec::new();
    support.try_reserve_exact(obstruction.len()).ok()?;
    remaining = remaining.checked_sub(memory::capacity(&support))?;
    for (file, raster) in manifest.support_files.iter().zip(&obstruction) {
        let plane = surface_extract::memory::with_available(remaining, || {
            geometry::read_support_raster(&directory.join(file), raster)
        })
        .ok()?;
        remaining = remaining.checked_sub(memory::capacity(&plane.cells))?;
        support.push(plane);
    }
    let mut support_summary = SupportSummary::default();
    for (support, obstruction) in support.iter().zip(&obstruction) {
        support_summary.add_raster(support, obstruction);
    }
    if support_summary != manifest.support_summary {
        return None;
    }
    let density = surface_extract::memory::with_available(remaining, || {
        load_density_rasters(directory, &manifest.density_files, manifest.resolution_m)
    })
    // A density plane that fails to decode is not a reason to lose the surface:
    // the obstruction heights are still good, and every sample simply falls
    // back to its categorical density.
    .unwrap_or_default();
    let frame = geometry::LocalFrame::aligned(
        manifest.origin_lat,
        manifest.origin_lon,
        manifest.bearing_rad,
    );
    let bounds = manifest
        .bounds
        .or_else(|| bounds_for_rasters(&obstruction, &frame))?;
    Some(
        PreparedOverlay {
            local_surfaces: supplied_surfaces,
            source_order: manifest.source_order,
            public_fallback: None,
            source_details: manifest.source_details,
            ordering_digest: [0; 32],
            fingerprint: 0,
            remote_selection: manifest.remote_selection,
            disk_identity: disk_identity
                .filter(|identity| {
                    crate::engine::link_cache::metadata_inventory(directory, &|| true)
                        == Some(*identity)
                })
                .map(|identity| (directory.to_path_buf(), identity)),
            frame,
            bounds,
            dsm_source: manifest.dsm_source,
            catalog_source_id: manifest.catalog_source_id.clone(),
            catalog_revision: manifest.catalog_revision,
            resolution_m: manifest.resolution_m,
            coverage_ring: manifest.coverage_ring,
            coverage_rings: manifest.coverage_rings,
            request_kind: manifest.request_kind,
            attribution: manifest.attribution,
            obstruction,
            ground,
            density,
            support,
            support_summary,
            acquisition_ids: manifest.acquisition_ids,
            catalog_complete: manifest.catalog_complete,
            catalog_footprint_fraction: manifest.lidar_coverage_fraction,
            preparation_report: manifest.preparation_report,
        }
        .with_ordering_digest(),
    )
}

/// Classifies a request as link or blob and splits its footprint area into the part the answer
/// depends on and the surrounding context margin (link corridor or blob vs. the rest).
fn surface_attribution(
    request: &PairRequest,
    surface_rings: &[Vec<(f64, f64)>],
    frame: &geometry::LocalFrame,
) -> (SurfaceRequestKind, CoverageAttribution) {
    let surface_area = surface_rings
        .iter()
        .map(|ring| ring_area_m2(ring))
        .sum::<f64>();
    if request.clutter_footprints.is_empty() {
        let link_area = geometry::corridor_rings(request, frame)
            .iter()
            .map(|ring| ring_area_m2(ring))
            .sum::<f64>()
            .min(surface_area);
        (
            SurfaceRequestKind::Link,
            CoverageAttribution {
                link_area_m2: link_area,
                context_area_m2: (surface_area - link_area).max(0.0),
                ..CoverageAttribution::default()
            },
        )
    } else {
        let blob_area = request
            .clutter_footprints
            .iter()
            .map(|ring| {
                let local: Vec<_> = ring
                    .iter()
                    .map(|(lon, lat)| frame.forward(*lat, *lon))
                    .collect();
                ring_area_m2(&local)
            })
            .sum::<f64>()
            .min(surface_area);
        (
            SurfaceRequestKind::Blob,
            CoverageAttribution {
                blob_area_m2: blob_area,
                context_area_m2: (surface_area - blob_area).max(0.0),
                ..CoverageAttribution::default()
            },
        )
    }
}

/// Shoelace area of a ring in local-frame meters (not lon/lat).
fn ring_area_m2(ring: &[(f64, f64)]) -> f64 {
    ring.windows(2)
        .map(|edge| edge[0].0 * edge[1].1 - edge[1].0 * edge[0].1)
        .sum::<f64>()
        .abs()
        * 0.5
}

/// Reads `files` in order, charging each plane against the remaining memory allowance and
/// refreshing its access time for cache eviction. All-or-nothing.
fn load_planes<T>(
    directory: &Path,
    files: &[String],
    read: impl Fn(&Path) -> crate::engine::lidar::SurfaceResult<T>,
    bytes: impl Fn(&T) -> u64,
) -> Option<Vec<T>> {
    let mut planes = Vec::new();
    planes.try_reserve_exact(files.len()).ok()?;
    let mut remaining =
        surface_extract::memory::available().checked_sub(memory::capacity(&planes))?;
    for file in files {
        let path = directory.join(file);
        let plane = surface_extract::memory::with_available(remaining, || read(&path)).ok()?;
        remaining = remaining.checked_sub(bytes(&plane))?;
        crate::engine::disk_cache::touch(&path);
        planes.push(plane);
    }
    Some(planes)
}

fn load_rasters(
    directory: &Path,
    files: &[String],
    resolution_m: f64,
) -> Option<Vec<geometry::Raster>> {
    load_planes(
        directory,
        files,
        |path| geometry::read_raster(path, resolution_m),
        |r| memory::capacity(&r.values),
    )
}
fn load_obstruction_rasters(
    directory: &Path,
    files: &[String],
    resolution_m: f64,
) -> Option<Vec<geometry::ObstructionRaster>> {
    load_planes(
        directory,
        files,
        |path| geometry::read_obstruction_raster(path, resolution_m),
        |r| memory::capacity(&r.levels),
    )
}
fn load_density_rasters(
    directory: &Path,
    files: &[String],
    resolution_m: f64,
) -> Option<Vec<geometry::DensityRaster>> {
    load_planes(
        directory,
        files,
        |path| geometry::read_density_raster(path, resolution_m),
        |r| memory::capacity(&r.percent),
    )
}

fn bounds_for_rings(rings: &[Vec<(f64, f64)>], frame: &geometry::LocalFrame) -> Option<GeoBounds> {
    frame.validate().ok()?;
    if rings.iter().all(Vec::is_empty) {
        return None;
    }
    let b = geometry::geographic_bounds(frame, rings.iter().flatten().copied());
    Some(GeoBounds {
        west: b.west,
        east: b.east,
        south: b.south,
        north: b.north,
    })
}

/// Fallback bounds for manifests that did not store them, from the raster corner cells.
fn bounds_for_rasters(
    rasters: &[geometry::ObstructionRaster],
    frame: &geometry::LocalFrame,
) -> Option<GeoBounds> {
    let mut rings = Vec::new();
    for raster in rasters {
        if raster.width == 0 || raster.height == 0 {
            continue;
        }
        let (west, north) = raster.position(0, 0);
        let (east, south) = raster.position(raster.width - 1, raster.height - 1);
        rings.push(vec![
            (west, north),
            (east, north),
            (east, south),
            (west, south),
        ]);
    }
    bounds_for_rings(&rings, frame)
}

/// Total bytes of the files directly in `directory` (a surface directory is flat).
fn directory_size(directory: &Path) -> u64 {
    std::fs::read_dir(directory)
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.metadata().ok())
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
        .sum()
}

/// Diagnostic LiDAR return density along a profile.
///
/// A newtype rather than a bare `&[u8]` because the model's other per-vertex
/// byte slice is the land-cover class. The two mean entirely different things
/// and are otherwise interchangeable to the compiler, so passing one where the
/// other belongs would compile and quietly produce a wrong answer.
///
/// An empty slice means no diagnostic return-density measurement.
#[derive(Clone, Copy, Debug)]
pub struct CanopyDensity<'a>(&'a [u8]);

impl<'a> CanopyDensity<'a> {
    /// Nothing was measured anywhere along this profile.
    pub const UNMEASURED: Self = Self(&[]);

    /// `percent` holds one quantized density per profile vertex.
    pub fn new(percent: &'a [u8]) -> Self {
        Self(percent)
    }

    /// Density at one vertex as a fraction in `0.0..=1.0`, or `None` where
    /// nothing was measured there — including past the end of a short profile.
    #[allow(dead_code)]
    pub fn at(self, index: usize) -> Option<f64> {
        self.0
            .get(index)
            .copied()
            .and_then(geometry::dequantize_density)
    }

    /// The first `end + 1` vertices, matching how callers slice the terrain and
    /// clutter profiles beside this one.
    pub fn upto(self, end: usize) -> Self {
        Self(&self.0[..(end + 1).min(self.0.len())])
    }
}

/// Previous interval's right half, in the original step/lane order. Reuse is
/// conditional on identical floating-point positions: independently evaluated
/// neighbouring windows can round differently, especially at raster edges.
struct HalfIntervalSamples<T: Copy> {
    previous_index: Option<usize>,
    positions: [f64; 64],
    samples: [[Option<T>; PROFILE_STRIP_LANES.len()]; 64],
}

impl<T: Copy> HalfIntervalSamples<T> {
    fn new() -> Self {
        Self {
            previous_index: None,
            positions: [0.0; 64],
            samples: [[None; PROFILE_STRIP_LANES.len()]; 64],
        }
    }

    fn sample(
        &mut self,
        index: usize,
        denominator: f64,
        substeps: usize,
        mut measured_at: impl FnMut(f64, f64) -> Option<T>,
        mut push: impl FnMut(T),
    ) {
        debug_assert!((1..=64).contains(&substeps));
        let start_t = (index - 1) as f64 / denominator;
        let end_t = (index + 1) as f64 / denominator;
        for step in 1..=substeps * 2 {
            let fraction = step as f64 / (substeps * 2) as f64;
            let t = start_t + (end_t - start_t) * fraction;
            let slot = (step - 1) % substeps;
            let reuse = step <= substeps
                && self.previous_index == Some(index - 1)
                && self.positions[slot].to_bits() == t.to_bits();
            for (lane, offset) in PROFILE_STRIP_LANES.into_iter().enumerate() {
                let sample = if reuse {
                    self.samples[slot][lane]
                } else {
                    measured_at(t, offset)
                };
                if step > substeps {
                    self.samples[slot][lane] = sample;
                }
                if let Some(sample) = sample {
                    push(sample);
                }
            }
            if step > substeps {
                self.positions[slot] = t;
            }
        }
        self.previous_index = Some(index);
    }
}

/// Diagnostic return density for each profile vertex, aligned with
/// [`compose_clutter_profile`]'s output.
///
/// A vertex is [`geometry::DENSITY_NODATA`] where nothing was measured — no
/// LiDAR here, or an acquisition that never classified its ground. The same
/// sentinel is retained from cache to profile. These values are diagnostic and
/// do not currently alter the categorical RF attenuation density.
///
/// Each vertex is the *mean* of the ratios across its interval, not the 75th
/// percentile the height uses. Height asks "how tall is the tallest thing enough
/// of this interval agrees on", which is a question about the worst obstruction.
/// The ratio is averaged only to summarize the survey metadata; it is not an RF
/// material-density estimate.
pub fn compose_clutter_density(
    categorical_clutter_m: &[f64],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
) -> Vec<u8> {
    let ordered = ordered_overlays(overlays);
    let overlays = ordered.as_ref();
    let points = categorical_clutter_m.len();
    if points == 0 || overlays.is_empty() {
        return vec![geometry::DENSITY_NODATA; points];
    }
    let denominator = points.saturating_sub(1).max(1) as f64;
    let distance_m = crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
    let interval_m = distance_m / denominator;
    let finest_resolution_m = overlays
        .iter()
        .flat_map(|overlay| overlay.density.iter())
        .map(|raster| raster.resolution_m)
        .fold(5.0_f64, f64::min);
    let raster_spacing_m = (finest_resolution_m * 2.0).clamp(1.0, 5.0);
    let substeps = ((interval_m / raster_spacing_m).ceil() as usize).clamp(1, 64);

    let mid_lat = (start.0 + end.0) * 0.5;
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * mid_lat.to_radians().cos().abs().max(0.01));
    let (path_lat, path_lon) = (end.0 - start.0, geometry::normalize_lon(end.1 - start.1));
    let (path_x, path_y) = (path_lon / lon_per_m, path_lat / lat_per_m);
    let path_len = path_x.hypot(path_y).max(1e-6);
    let (normal_x, normal_y) = (-path_y / path_len, path_x / path_len);

    let measured_at = |t: f64, offset_m: f64| {
        let lat = start.0 + path_lat * t + normal_y * offset_m * lat_per_m;
        let lon = geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
        overlays
            .iter()
            .find_map(|overlay| overlay.sample_density(lat, lon))
    };

    let mut intervals = HalfIntervalSamples::new();
    (0..points)
        .map(|index| {
            let mut total = 0_u32;
            let mut count = 0_u32;
            let mut add = |percent| {
                total += u32::from(percent);
                count += 1;
            };
            if index == 0 || index + 1 == points {
                // A single lane triplet at each endpoint, as before (including
                // the one-point profile, whose sole endpoint is the start).
                let t = if index == 0 { 0.0 } else { 1.0 };
                for offset in PROFILE_STRIP_LANES {
                    if let Some(percent) = measured_at(t, offset) {
                        add(percent);
                    }
                }
            } else {
                intervals.sample(index, denominator, substeps, measured_at, add);
            }
            // Rounded rather than truncated. No measured samples retain NODATA.
            match (total + count / 2).checked_div(count) {
                Some(mean) => mean as u8,
                None => geometry::DENSITY_NODATA,
            }
        })
        .collect()
}

/// Replaces categorical clutter heights wherever one of the prepared LiDAR
/// overlays has both a DSM and a DTM sample. Every consumer uses the same
/// deterministic crop precedence and searches past missing cells.
///
/// The result is the top of the clutter layer above bare earth. It is *not*
/// added to the terrain profile — see [`foliage_loss_db`] for why, and for what
/// happens to it instead. Uses the default ground policy; see
/// [`compose_clutter_profile_with_policy`] for calculations that captured their own.
pub fn compose_clutter_profile(
    categorical_clutter_m: &[f64],
    land_cover_classes: &[u8],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
) -> Vec<f64> {
    compose_clutter_profile_with_policy(
        categorical_clutter_m,
        land_cover_classes,
        start,
        end,
        overlays,
        GroundPolicy::default(),
    )
}

/// Compose using the policy captured for this calculation, never global state.
///
/// Returns one clutter height in meters per input vertex: the categorical value is kept where
/// no overlay covers the vertex or the cell is NODATA. Interior vertices summarise the strip
/// spanning their neighbours (see `interval_obstruction_height`); terminals use the
/// terminal sampler instead.
pub fn compose_clutter_profile_with_policy(
    categorical_clutter_m: &[f64],
    land_cover_classes: &[u8],
    start: (f64, f64),
    end: (f64, f64),
    overlays: &[Arc<PreparedOverlay>],
    policy: GroundPolicy,
) -> Vec<f64> {
    let ordered = ordered_overlays(overlays);
    let overlays = ordered.as_ref();
    let points = categorical_clutter_m.len();
    if points == 0 || overlays.is_empty() {
        return categorical_clutter_m.to_vec();
    }
    let denominator = points.saturating_sub(1).max(1) as f64;
    let distance_m = crate::engine::terrain::haversine_distance_m(start.0, start.1, end.0, end.1);
    let interval_m = distance_m / denominator;
    // ITM profiles are normally spaced around 30 m. Sampling the cached DSM
    // only at those vertices would miss a house-sized obstruction even though
    // the raster has it, so each vertex summarises the raster across its own
    // interval instead — see `interval_obstruction_height`.
    let finest_resolution_m = overlays
        .iter()
        .flat_map(|overlay| overlay.obstruction.iter())
        .map(|raster| raster.resolution_m)
        .fold(5.0_f64, f64::min);
    let raster_spacing_m = (finest_resolution_m * 2.0).clamp(1.0, 5.0);
    let substeps = ((interval_m / raster_spacing_m).ceil() as usize).clamp(1, 64);
    // Offsets perpendicular to the path, in degrees, so each vertex summarises
    // a strip rather than a line. A percentile taken along the center line
    // alone still reads high wherever one crown overhangs it; widening the
    // sample to the corridor is what turns the statistic into a measure of how
    // much of the corridor is actually occupied.
    let mid_lat = (start.0 + end.0) * 0.5;
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * mid_lat.to_radians().cos().abs().max(0.01));
    let (path_lat, path_lon) = (end.0 - start.0, geometry::normalize_lon(end.1 - start.1));
    let (path_x, path_y) = (path_lon / lon_per_m, path_lat / lat_per_m);
    let path_len = path_x.hypot(path_y).max(1e-6);
    let (normal_x, normal_y) = (-path_y / path_len, path_x / path_len);

    let measured_at = |t: f64, offset_m: f64| {
        let lat = start.0 + path_lat * t + normal_y * offset_m * lat_per_m;
        let lon = geometry::normalize_lon(start.1 + path_lon * t + normal_x * offset_m * lon_per_m);
        let profile_index = (t * denominator).round() as usize;
        let class = land_cover_classes.get(profile_index).copied().unwrap_or(0);
        let fallback = categorical_clutter_m
            .get(profile_index)
            .copied()
            .unwrap_or(0.0);
        match sample_overlays_with_policy(overlays, lat, lon, policy) {
            SurfaceSample::Measured(height) => {
                Some(class_aware_surface_height(class, height, fallback))
            }
            SurfaceSample::MissingData => Some(fallback),
            SurfaceSample::OutsideFootprint => None,
        }
    };
    let mut samples = Vec::with_capacity(substeps * 2 * PROFILE_STRIP_LANES.len());
    let mut result = Vec::with_capacity(points);
    let mut intervals = HalfIntervalSamples::new();
    for (index, fallback) in categorical_clutter_m.iter().enumerate() {
        if index == 0 || index + 1 == points {
            let t = index as f64 / denominator;
            let class = land_cover_classes.get(index).copied().unwrap_or(0);
            let lat = start.0 + (end.0 - start.0) * t;
            let lon = geometry::interpolate_lon(start.1, end.1, t);
            result.push(
                terminal_surface_height_with_policy(overlays, lat, lon, policy)
                    .map(|height| class_aware_surface_height(class, height, *fallback))
                    .unwrap_or(*fallback),
            );
            continue;
        }
        samples.clear();
        intervals.sample(index, denominator, substeps, measured_at, |sample| {
            samples.push(sample);
        });
        result.push(interval_obstruction_height_slice(&mut samples).unwrap_or(*fallback));
    }
    result
}

/// Inputs have already been ordered at the composition/context boundary.
#[cfg(test)]
fn sample_overlays(overlays: &[Arc<PreparedOverlay>], lat: f64, lon: f64) -> SurfaceSample {
    sample_overlays_with_policy(overlays, lat, lon, GroundPolicy::default())
}

fn sample_overlays_with_policy(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> SurfaceSample {
    let mut any_missing = false;
    for surface in overlays {
        match surface.sample_obstruction_height_with_policy(lat, lon, policy) {
            SurfaceSample::Measured(height) => return SurfaceSample::Measured(height),
            SurfaceSample::MissingData => any_missing = true,
            SurfaceSample::OutsideFootprint => {}
        }
    }
    if any_missing {
        SurfaceSample::MissingData
    } else {
        SurfaceSample::OutsideFootprint
    }
}

/// Excess loss from a ray passing *through* measured clutter, in dB.
///
/// # Why clutter is not terrain
///
/// A path model treats its elevation profile as opaque ground and diffracts
/// over it. Adding measured clutter to that profile therefore asserts that a
/// suburb is a solid ridge at canopy height — and at UHF it plainly is not. A
/// tree crown and a house are both mostly air with scatterers in it; what they
/// do to a 900 MHz signal is attenuate it roughly in proportion to how much of
/// them the ray actually crosses, not eclipse it.
///
/// The measured cost of getting this wrong, on a 911 MHz transect
/// over 600 m with 10 m and 8 m antennas: clutter as terrain gave 148.4 dB
/// against a free-space 87.2 dB — 61 dB of excess for a link that measures as
/// usable. Bare earth plus this traversal term lands where an Okumura-Hata
/// suburban estimate does.
///
/// This also brings the ITM path in line with how P.1812 has always worked
/// here: a bare-earth profile plus clutter *loss*, never clutter as ground.
///
/// # Model
///
/// The ray is the straight line between the two antennas in profile space. For
/// each step, the fraction of that step where the ray sits below the top of the
/// clutter layer counts as distance travelled through it. Total depth is
/// converted with the same saturating curve used for a terminal standing in its
/// own clutter, because it is the same physics: loss grows quickly at first and
/// then levels off as scattered energy takes over from the direct ray.
///
/// Earth curvature is ignored: over the few kilometers where measured clutter
/// exists at all, the bulge is under a meter and the clutter layer is tens.
///
/// Returns 0 for mismatched or too-short profiles. `terrain_m` is bare earth and `clutter_m` the
/// height above it, both per vertex at `step_m` spacing. The measured-density argument is
/// accepted but deliberately ignored; attenuation stays on the land-cover rates.
#[allow(clippy::too_many_arguments)]
pub fn foliage_loss_db(
    terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    _measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let points = terrain_m.len();
    if points < 2 || clutter_m.len() != points || step_m <= 0.0 {
        return 0.0;
    }
    let tx_absolute = terrain_m[0] + tx_height_agl_m;
    let rx_absolute = terrain_m[points - 1] + rx_height_agl_m;

    let ray_at = |index: usize| {
        let t = index as f64 / (points - 1) as f64;
        tx_absolute + (rx_absolute - tx_absolute) * t
    };

    // Charge each traversed segment at its own class rate. Linearity avoids
    // grouping depths in a heap-allocated vector; only addition order changes.
    let mut linear = 0.0;
    for index in 0..points - 1 {
        let class = land_cover_classes.get(index).copied().unwrap_or(0);
        // LiDAR return ratios are retained as diagnostic surface metadata, but
        // they are not pulse-penetration measurements and therefore cannot
        // safely replace the calibrated categorical density. Multi-return
        // pulses would otherwise make dense acquisitions look artificially
        // lossy. Keep attenuation on the land-cover model until a pulse-aware
        // estimator is available.
        let rate = HORIZONTAL_ATTENUATION_SCALE * config.clutter_attenuation_rate(class);
        if rate <= 0.0 {
            continue;
        }
        // Clearance of the ray above the clutter top at each end of the step.
        let near = ray_at(index) - (terrain_m[index] + clutter_m[index].max(0.0));
        let far = ray_at(index + 1) - (terrain_m[index + 1] + clutter_m[index + 1].max(0.0));

        let inside = if near <= 0.0 && far <= 0.0 {
            1.0
        } else if near > 0.0 && far > 0.0 {
            0.0
        } else {
            // The ray crosses the canopy top somewhere inside this step; take
            // the fraction on the buried side of the crossing.
            let span = (near - far).abs().max(f64::EPSILON);
            if near <= 0.0 {
                near.abs() / span
            } else {
                far.abs() / span
            }
        };
        if inside <= 0.0 {
            continue;
        }
        let depth = inside * step_m;
        linear += rate * depth;
    }

    // Saturating in the *total* rather than per class, so splitting a path
    // across two similar classes cannot cost more than crossing one of them.
    if linear <= 0.0 {
        return 0.0;
    }
    MAX_PATH_FOLIAGE_DB * (1.0 - (-linear / MAX_PATH_FOLIAGE_DB).exp())
}

/// Converts the per-class clutter rate into an along-path specific attenuation.
///
/// The configured rates describe a terminal climbing *vertically* out of the
/// stuff it stands in, over a few meters of genuinely solid canopy. A ray
/// crossing a suburb horizontally is a different problem: most of the distance
/// below canopy height is air between trunks, over roofs and along streets, and
/// charging the vertical rate for hundreds of meters of it saturates any
/// ceiling instantly — which makes the term a flat penalty rather than a model
/// that responds to antenna height.
///
/// A tenth of the vertical rate puts the result where ITU-R P.833 measures
/// specific attenuation through woodland at 1 GHz, roughly 0.08-0.12 dB/m:
/// Developed Medium Intensity lands at 0.105 dB/m and Evergreen Forest at
/// 0.085 dB/m.
const HORIZONTAL_ATTENUATION_SCALE: f64 = 0.1;

/// Ceiling on the excess loss a ray can pick up crossing clutter, in dB.
///
/// Higher than the per-terminal ceiling because a path can cross far more
/// vegetation than a terminal stands in, but still bounded: beyond a few tens
/// of dB the signal arriving through a canopy is dominated by scatter and
/// diffraction around it rather than by the attenuated direct ray, and a linear
/// extrapolation stops describing anything real.
pub const MAX_PATH_FOLIAGE_DB: f64 = 30.0;

/// Total excess loss from measured clutter, in dB, to add to a bare-earth
/// result.
///
/// # Two ways past a tree
///
/// A signal meeting vegetation has two routes and takes both: it can push
/// *through*, arriving attenuated, or diffract *over* the canopy top. Modeling
/// only the first makes tall continuous forest nearly free, because the through
/// term is deliberately bounded. Modeling only the second is the mistake this
/// module started with — it turns scattered suburban conifers into a solid
/// ridge and costs 60 dB that no measured link exhibits.
///
/// So both are evaluated and combined as powers. Whichever route loses less
/// dominates, which is what the physics does:
///
/// - Scattered trees over open ground: pushing through costs a few dB and wins,
///   and the canopy never behaves like terrain.
/// - Continuous 60 m fir with antennas beneath it: pushing through saturates,
///   and going over the top is what actually carries the signal — so the
///   diffraction geometry decides the answer, as it should.
///
/// The saturation ceiling on the through term is what makes this consistent
/// rather than arbitrary. ITU-R P.833 caps in-woodland excess loss for exactly
/// this reason: past a few tens of dB the energy arriving has diffracted over
/// the canopy rather than penetrated it. Capping one route and then explicitly
/// computing the other is the same statement, made twice.
///
/// See "Two ways past a tree" in docs/concepts/clutter-and-lidar.md.
#[allow(clippy::too_many_arguments)]
pub fn clutter_excess_db(
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_with_settings(
        &crate::engine::propagation::settings(),
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

/// [`clutter_excess_db`] with the propagation settings captured by the calculation, which the
/// over-the-canopy route is evaluated under. `bare_loss_db` is the bare-earth path loss; the
/// result is the non-negative extra loss in dB, or 0 for bad input or a ray clear of the canopy.
#[allow(clippy::too_many_arguments)]
pub fn clutter_excess_db_with_settings(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_impl(
        settings,
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        None,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

/// Evaluate clutter excess with a reusable canopy profile. Each canopy vertex
/// must equal `bare_terrain_m[i] + clutter_m[i].max(0.0)`, with all three
/// profiles sliced to the same prefix. Mismatched profile lengths return zero.
#[allow(clippy::too_many_arguments)]
pub fn clutter_excess_db_with_canopy(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    canopy_m: &[f64],
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    clutter_excess_db_impl(
        settings,
        bare_loss_db,
        bare_terrain_m,
        clutter_m,
        Some(canopy_m),
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        freq_mhz,
        config,
    )
}

#[allow(clippy::too_many_arguments)]
fn clutter_excess_db_impl(
    settings: &crate::engine::propagation::PropagationSettings,
    bare_loss_db: f64,
    bare_terrain_m: &[f64],
    clutter_m: &[f64],
    canopy_m: Option<&[f64]>,
    land_cover_classes: &[u8],
    measured_density: CanopyDensity<'_>,
    tx_height_agl_m: f64,
    rx_height_agl_m: f64,
    step_m: f64,
    freq_mhz: f64,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let points = bare_terrain_m.len();
    if points < 2
        || clutter_m.len() != points
        || canopy_m.is_some_and(|canopy| canopy.len() != points)
        || !bare_loss_db.is_finite()
    {
        return 0.0;
    }

    let through_excess = foliage_loss_db(
        bare_terrain_m,
        clutter_m,
        land_cover_classes,
        measured_density,
        tx_height_agl_m,
        rx_height_agl_m,
        step_m,
        config,
    );
    // A ray clear of the canopy for the whole path is not obstructed by it at
    // all, so there is no over-the-top route to evaluate and nothing to add.
    if through_excess <= 0.0 {
        return 0.0;
    }

    // The over-the-top route: the canopy is the diffracting surface, and each
    // terminal sits at its height above that surface rather than above ground.
    let canopy = match canopy_m {
        Some(canopy) => Cow::Borrowed(canopy),
        None => Cow::Owned(
            bare_terrain_m
                .iter()
                .zip(clutter_m)
                .map(|(ground, clutter)| ground + clutter.max(0.0))
                .collect::<Vec<f64>>(),
        ),
    };
    let over_tx = (tx_height_agl_m - clutter_m[0].max(0.0)).max(1.0);
    let over_rx = (rx_height_agl_m - clutter_m[points - 1].max(0.0)).max(1.0);
    // Reaching the over-the-top route costs whatever it takes to climb out of
    // the canopy at each end. Without this a terminal buried under continuous
    // forest would get the over-the-top answer for free, which is how a radio
    // under sixty meters of fir ends up looking the same as one on a mast.
    let immersion = terminal_immersion_db(
        tx_height_agl_m,
        clutter_m[0],
        land_cover_classes.first().copied().unwrap_or(0),
        config,
    ) + terminal_immersion_db(
        rx_height_agl_m,
        clutter_m[points - 1],
        land_cover_classes.last().copied().unwrap_or(0),
        config,
    );
    let over_loss = crate::engine::propagation::calculate_path_loss_with_settings(
        settings, freq_mhz, over_tx, over_rx, step_m, &canopy,
    )
    .path_loss_db
        + immersion;

    let through_loss = bare_loss_db + through_excess;
    let combined = if over_loss.is_finite() {
        combine_paths_db(through_loss, over_loss)
    } else {
        through_loss
    };
    // Clutter can only ever cost signal, never create it.
    (combined - bare_loss_db).max(0.0)
}

/// Loss for a terminal climbing vertically out of the clutter it stands in.
///
/// This is charged only against the over-the-top route, which is unreachable
/// until the signal is above the canopy. It is a genuinely vertical traversal
/// through a few tens of meters of the real thing, so it uses the class rate
/// directly rather than the reduced along-path figure.
fn terminal_immersion_db(
    height_agl_m: f64,
    clutter_m: f64,
    class_value: u8,
    config: &crate::engine::landcover::LandCoverConfig,
) -> f64 {
    let depth = (clutter_m.max(0.0) - height_agl_m).max(0.0);
    let rate = config.clutter_attenuation_rate(class_value);
    if depth <= 0.0 || rate <= 0.0 {
        return 0.0;
    }
    MAX_TERMINAL_IMMERSION_DB * (1.0 - (-rate * depth / MAX_TERMINAL_IMMERSION_DB).exp())
}

/// Ceiling on what climbing out of local clutter can cost one terminal, in dB.
const MAX_TERMINAL_IMMERSION_DB: f64 = 18.0;

/// Combines two independent propagation routes by summing their powers.
///
/// Two equal routes arrive 3 dB stronger than either alone; a route 10 dB weaker
/// than the other contributes about 0.4 dB. Taking the smaller loss outright
/// would be the cruder version of this and would step discontinuously as the
/// two cross over.
fn combine_paths_db(a_db: f64, b_db: f64) -> f64 {
    let (stronger, weaker) = if a_db <= b_db {
        (a_db, b_db)
    } else {
        (b_db, a_db)
    };
    stronger - 10.0 * (1.0 + 10.0_f64.powf(-(weaker - stronger) / 10.0)).log10()
}

/// Cross-path offsets sampled for every profile vertex, in meters.
///
/// A six-meter strip across the corridor, which is the width the link geometry
/// already cares about. Three lanes over ~30 along-path steps give roughly 90
/// samples per vertex — ample for a stable percentile without multiplying the
/// projection work by more than three.
const PROFILE_STRIP_LANES: [f64; 3] = [-3.0, 0.0, 3.0];

/// Which point of an interval's surface distribution becomes its profile height.
///
/// A path model treats each profile vertex as terrain that extends across the
/// path, so whatever goes here is effectively an opaque wall for the length of
/// the interval. The tallest single return is the wrong choice for that: one
/// conifer overhanging the line turns sixty meters of open street into a
/// thirty-meter ridge.
///
/// A measured transect makes the size of that error concrete. Taking the
/// maximum produced a mean profile height of 16.4 m and put 14 of 21 vertices
/// above a 10 m antenna; the same transect at this percentile averages 8.0 m
/// with 9 above. Through ITM at 911 MHz over 600 m that is 148.4 dB against
/// 122.1 dB — a 26 dB difference on a link that measures as usable, and the
/// difference between a red link and a green one.
const PROFILE_OBSTRUCTION_PERCENTILE: f64 = 0.75;

/// Representative obstruction height for one profile interval.
///
/// Returns `None` when the interval has no measured surface at all, so the
/// caller keeps its categorical clutter rather than inventing open ground.
#[cfg(test)]
fn interval_obstruction_height(mut samples: Vec<f64>) -> Option<f64> {
    interval_obstruction_height_slice(&mut samples)
}

/// In-place version of [`interval_obstruction_height`]: partially reorders `samples` (selection,
/// not a full sort), so the caller must not rely on their order afterwards.
fn interval_obstruction_height_slice(samples: &mut [f64]) -> Option<f64> {
    if samples.is_empty() {
        return None;
    }
    let rank = ((samples.len() - 1) as f64 * PROFILE_OBSTRUCTION_PERCENTILE).round() as usize;
    let (_, val, _) = samples.select_nth_unstable_by(rank, f64::total_cmp);
    Some(*val)
}

/// Radius searched around a terminal for the surface it actually stands on.
const TERMINAL_SEARCH_RADIUS_M: f64 = 5.0;
/// Which point of the local surface distribution represents a terminal.
const TERMINAL_PERCENTILE: f64 = 0.25;

/// Representative surface height at a terminal.
///
/// An interior profile point takes the strip's upper percentile. A terminal is
/// the opposite problem: the question is not "what is the tallest thing here"
/// but "what is the antenna standing in". The tallest return inside a single
/// one-meter cell is often a tree the radio is beside rather than under, and
/// taking it makes the terminal pay for clutter it is not actually inside.
///
/// A low percentile of the surface within a few meters answers the real
/// question, and it is far steadier: adjacent sample points stop swinging
/// between a canopy top and open ground.
#[cfg(test)]
fn terminal_surface_height(overlays: &[Arc<PreparedOverlay>], lat: f64, lon: f64) -> Option<f64> {
    terminal_surface_height_with_policy(overlays, lat, lon, GroundPolicy::default())
}

/// Low-percentile surface height over a 1 m grid inside a 5 m circle around the terminal, or
/// the exact cell's height when nothing nearby is measured. `None` when no overlay has a policy-
/// usable height there, so the caller keeps its categorical clutter.
fn terminal_surface_height_with_policy(
    overlays: &[Arc<PreparedOverlay>],
    lat: f64,
    lon: f64,
    policy: GroundPolicy,
) -> Option<f64> {
    let lat_per_m = 1.0 / 111_320.0;
    let lon_per_m = 1.0 / (111_320.0 * lat.to_radians().cos().abs().max(0.01));
    let radius = TERMINAL_SEARCH_RADIUS_M;
    let step = 1.0_f64;

    let mut samples = Vec::new();
    let mut offset = -radius;
    while offset <= radius + f64::EPSILON {
        let mut across = -radius;
        while across <= radius + f64::EPSILON {
            if offset * offset + across * across <= radius * radius + f64::EPSILON {
                let sample_lat = lat + offset * lat_per_m;
                let sample_lon = geometry::normalize_lon(lon + across * lon_per_m);
                if let SurfaceSample::Measured(height) =
                    sample_overlays_with_policy(overlays, sample_lat, sample_lon, policy)
                {
                    samples.push(height);
                }
            }
            across += step;
        }
        offset += step;
    }

    if samples.is_empty() {
        // Nothing measured nearby at all: fall back to the exact cell so a
        // terminal just inside a surface edge still uses LiDAR when it has it.
        return match sample_overlays_with_policy(overlays, lat, lon, policy) {
            SurfaceSample::Measured(height) => Some(height),
            _ => None,
        };
    }
    let rank = ((samples.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
    let (_, val, _) = samples.select_nth_unstable_by(rank, f64::total_cmp);
    Some(*val)
}

/// Applies the categorical semantics without throwing away the measured
/// height. Open water and permanent ice are the exceptions: maximum-return
/// LiDAR there is commonly transient water/ice noise rather than durable RF
/// clutter, so those classes retain their configured categorical fallback.
/// Otherwise the measured height is clamped to 0..=150 m (non-finite input uses the fallback).
/// The 150 m storage-side clamp is intentionally lower than the planning ceilings
/// `MAX_SURFACE_CLUTTER_M` / `MAX_DENSE_URBAN_SURFACE_CLUTTER_M`; see the latter.
fn class_aware_surface_height(class_value: u8, measured_m: f64, fallback_m: f64) -> f64 {
    use crate::engine::landcover::LandCoverClass;

    if !measured_m.is_finite() {
        return fallback_m;
    }
    match crate::engine::landcover::LandCoverConfig::effective_class(class_value) {
        LandCoverClass::OpenWater | LandCoverClass::PerennialIceSnow => fallback_m,
        // Reject impossible single-return spikes while retaining tall trees and
        // high-rise structures. PDAL has already removed classified noise.
        _ => measured_m.clamp(0.0, 150.0),
    }
}

/// Removes a build's staging directory on drop, including on early error and cancellation.
struct TemporaryDirectory(PathBuf);

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(test)]
mod tests {
    include!("itm_dsm/kernel_tests.rs");

    #[test]
    fn regional_product_order_controls_point_raster_overlap_and_diagnostics() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, RasterRole, RasterSnapshot,
        };
        let mut overlay = (*grid_overlay(3, 3, vec![12.0; 9])).clone();
        let bounds = crate::engine::terrain::RasterBounds {
            west: -0.01,
            south: -0.01,
            east: 0.01,
            north: 0.01,
        };
        let raster = |value, role| {
            RasterSnapshot::new(LocalRaster {
                source: LocalRasterSource {
                    sha256: format!("ordered-{value}"),
                    name: "ordered fixture".into(),
                    original_path: PathBuf::new(),
                    cached_path: PathBuf::new(),
                    role,
                    bounds,
                    width: 1,
                    height: 1,
                    vertical_units: "metres".into(),
                    vertical_datum: "fixture".into(),
                    vertical_offset_m: 0.0,
                    enabled: true,
                },
                tile: Arc::new(crate::engine::terrain::TerrainTile::from_dense(
                    bounds,
                    1,
                    1,
                    vec![value],
                )),
            })
        };
        overlay.local_surfaces.push(FrozenLocalSurface {
            priority: 0,
            pair: None,
            height: raster(30.0, RasterRole::ObstructionHeight),
            ground: Some(raster(100.0, RasterRole::SurfaceDtm)),
            leases: Vec::new(),
        });
        overlay.source_order = vec![SurfaceProduct::Native(0), SurfaceProduct::Supplied(0)];
        let regional_points = overlay.clone().with_ordering_digest();
        assert_eq!(regional_points.obstruction_height_m(0.0, 0.0), Some(12.0));
        assert_eq!(regional_points.dsm_elevation_m(0.0, 0.0), Some(12.0));
        assert_eq!(
            regional_points.dsm_and_clutter_m(0.0, 0.0),
            Some((12.0, Some(12.0)))
        );
        assert!(regional_points.local_dsm_and_clutter_m(0.0, 0.0).is_none());
        assert_eq!(
            regional_points.broad_native_dsm_and_clutter_m(0.0, 0.0, 0.1),
            Some((12.0, Some(12.0)))
        );
        assert_eq!(
            regional_points
                .diagnostic_at(0.0, 0.0, GroundPolicy::default(), true)
                .unwrap()
                .origin,
            SurfaceOrigin::NativeLidar
        );
        assert!(
            regional_points
                .support_at(0.0, 0.0, GroundPolicy::default())
                .is_some()
        );

        overlay.source_order.reverse();
        let regional_raster = overlay.clone().with_ordering_digest();
        assert_eq!(regional_raster.obstruction_height_m(0.0, 0.0), Some(30.0));
        assert_eq!(regional_raster.dsm_elevation_m(0.0, 0.0), Some(130.0));
        assert_eq!(
            regional_raster.dsm_and_clutter_m(0.0, 0.0),
            Some((130.0, Some(30.0)))
        );
        assert_eq!(
            regional_raster.local_dsm_and_clutter_m(0.0, 0.0),
            Some((130.0, Some(30.0)))
        );
        assert!(
            regional_raster
                .broad_native_dsm_and_clutter_m(0.0, 0.0, 0.1)
                .is_none()
        );
        assert_eq!(
            regional_raster
                .diagnostic_at(0.0, 0.0, GroundPolicy::default(), true)
                .unwrap()
                .origin,
            SurfaceOrigin::SuppliedRaster
        );
        assert!(
            regional_raster
                .support_at(0.0, 0.0, GroundPolicy::default())
                .is_none()
        );
        assert!(regional_raster.sample_density(0.0, 0.0).is_none());
        assert_ne!(
            regional_points.cache_fingerprint(),
            regional_raster.cache_fingerprint()
        );

        overlay.source_order = vec![SurfaceProduct::Native(0), SurfaceProduct::Supplied(0)];
        overlay.obstruction[0]
            .levels
            .fill(geometry::OBSTRUCTION_NODATA);
        assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(30.0));
        assert!(
            overlay
                .support_at(0.0, 0.0, GroundPolicy::default())
                .is_none()
        );
    }

    #[test]
    fn automatic_two_regional_decode_failures_use_cached_national_las_and_retain_receipts() {
        use crate::engine::lidar::{plan::RequestPlan, sources};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        catalog
            .sources
            .retain(|source| source.id == "usgs-3dep-ept");
        let mut second = catalog.sources[0].clone();
        second.id = "second-regional".into();
        second.name = "Second regional fixture".into();
        second.tier = Some(sources::SourceTier::Regional);
        second.integration.status = "adapter_required".into();
        second.integration.adapter = None;
        second.discovery.r#type = "http_directory".into();
        second.discovery.url = "http://127.0.0.1:9/second-regional/ept.json".into();
        second.discovery.parameters.clear();
        second.delivery.mirrors.clear();
        second.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
        second.quality.horizontal_crs = "EPSG:4326".into();
        second.quality.vertical_units = "meter".into();
        catalog.sources.insert(0, second);
        let base = "http://127.0.0.1:9/second-regional/";
        let header_path = cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(header_path.parent().unwrap()).unwrap();
        std::fs::write(header_path,br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#).unwrap();
        std::fs::write(
            cache::dataset_document_path(base, "0-0-0-0").unwrap(),
            br#"{"0-0-0-0":2}"#,
        )
        .unwrap();
        assert!(cache::store_tile(base, "0-0-0-0", b"corrupt cached LAZ"));
        catalog.states.clear();
        let _sources = sources::TestCatalogRestore::replace(catalog);
        let native_request = expanded_for_miss(&fixture.plan.requests[0]);
        let mut selected = RequestPlan::resolve(&native_request, &fixture.cancel).unwrap();
        let mut automatic_request = fixture.plan.requests[0].clone();
        automatic_request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
        automatic_request.catalog_revision = sources::snapshot().catalog.request_configuration_id(
            automatic_request.dsm_source,
            automatic_request.catalog_source_id.as_deref(),
        );
        selected.request = expanded_for_miss(&automatic_request);
        let mut prior_selected = selected.clone();
        prior_selected.coverage.catalog_complete = false;
        prior_selected.coverage.acquisitions[0].id = "prior-regional::usable".into();
        selected.coverage.acquisitions[0].id = "broken-regional::missing-survey".into();
        selected.coverage.acquisitions[0].ept_url = fixture
            .scratch
            .path()
            .join("absent.las")
            .to_string_lossy()
            .into_owned();
        let key = surface_key_for(&automatic_request);
        let generation = crate::engine::download_tracker::cancel_all_generation();
        let prior = load_or_build_planned_once(
            &automatic_request,
            &key,
            &fixture.cancel,
            generation,
            Some(&prior_selected),
            false,
        )
        .unwrap();
        assert!(prior.disk_identity.is_some());
        let manifest_path = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(&key)
            .join("surface.json");
        let prior_manifest = std::fs::read(&manifest_path).unwrap();
        let overlay = load_or_build_planned(
            &automatic_request,
            &key,
            &fixture.cancel,
            generation,
            Some(&selected),
        )
        .unwrap();
        assert_eq!(
            overlay.obstruction_height_m(fixture.source.lat, fixture.source.lon),
            Some(6.0)
        );
        assert!(
            overlay.preparation_report.failed_acquisitions()
                + overlay.preparation_report.failed_nodes()
                >= 2
        );
        assert!(
            overlay
                .acquisition_ids
                .iter()
                .any(|id| id.starts_with("usgs-3dep-ept::"))
        );
        assert_eq!(
            overlay.catalog_source_id.as_deref(),
            Some(sources::AUTOMATIC_SOURCE_ID)
        );
        assert_eq!(overlay.catalog_revision, automatic_request.catalog_revision);
        assert!(!overlay.source_order.is_empty());
        assert!(
            overlay.disk_identity.is_none(),
            "recovered partial result remains in memory"
        );
        assert_eq!(
            std::fs::read(&manifest_path).unwrap(),
            prior_manifest,
            "recovery must preserve the previous useful disk receipt"
        );
        let restored = load_surface(&cache::Store::Surfaces.path().unwrap().join(&key)).unwrap();
        assert!(!restored.source_order.is_empty());
        assert_eq!(restored.acquisition_ids, vec!["prior-regional::usable"]);
        assert_eq!(
            restored.obstruction_height_m(fixture.source.lat, fixture.source.lon),
            Some(6.0)
        );
        let next =
            RequestPlan::resolve(&expanded_for_miss(&automatic_request), &fixture.cancel).unwrap();
        assert!(!next.coverage.catalog_complete);
        assert!(
            next.coverage
                .acquisitions
                .iter()
                .all(|a| a.id.starts_with("usgs-3dep-ept::"))
        );
        let repeated = load_or_build_planned(
            &automatic_request,
            &key,
            &fixture.cancel,
            generation,
            Some(&next),
        )
        .unwrap();
        assert_eq!(repeated.preparation_report.failed_acquisitions(), 0);
        assert!(repeated.disk_identity.is_none());
        assert_eq!(std::fs::read(&manifest_path).unwrap(), prior_manifest);
        assert_eq!(
            repeated.obstruction_height_m(fixture.source.lat, fixture.source.lon),
            Some(6.0)
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn automatic_healthy_nonrectangular_region_does_not_acquire_national_fallback() {
        use crate::engine::lidar::{plan::RequestPlan, sources};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let native = RequestPlan::resolve(
            &expanded_for_miss(&fixture.plan.requests[0]),
            &fixture.cancel,
        )
        .unwrap();
        let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        let mut national = catalog
            .sources
            .iter()
            .find(|source| source.id == "usgs-3dep-ept")
            .unwrap()
            .clone();
        national.id = "unwanted-national".into();
        national.tier = Some(sources::SourceTier::National);
        national.integration.status = "adapter_required".into();
        national.integration.adapter = None;
        national.discovery.r#type = "http_directory".into();
        national.discovery.parameters.clear();
        national.discovery.url = "http://127.0.0.1:9/unwanted-national/ept.json".into();
        national.delivery.mirrors.clear();
        national.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
        national.quality.horizontal_crs = "EPSG:4326".into();
        national.quality.vertical_units = "meter".into();
        catalog.sources = vec![national];
        catalog.states.clear();
        let _sources = sources::TestCatalogRestore::replace(catalog);
        let base = "http://127.0.0.1:9/unwanted-national/";
        let path = cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path,br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#).unwrap();
        std::fs::write(
            cache::dataset_document_path(base, "0-0-0-0").unwrap(),
            br#"{"0-0-0-0":2}"#,
        )
        .unwrap();
        let mut request = fixture.plan.requests[0].clone();
        request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
        request.catalog_revision = sources::snapshot()
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        request.surface_context_m = 0.0;
        request.surface_footprints_only = true;
        let frame = native.geometry.frame;
        request.clutter_footprints = vec![
            vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
                .into_iter()
                .map(|(x, y)| {
                    let (lat, lon) = frame.inverse(x, y);
                    (lon, lat)
                })
                .collect(),
        ];
        let geometry = geometry::RequestGeometry::from_request(&request).unwrap();
        let mut selected = native;
        selected.request = request.clone();
        selected.geometry = geometry;
        selected.coverage.acquisitions[0].id = "healthy-regional::local".into();
        let key = surface_key_for(&request);
        let overlay = load_or_build_planned(
            &request,
            &key,
            &fixture.cancel,
            crate::engine::download_tracker::cancel_all_generation(),
            Some(&selected),
        )
        .unwrap();
        assert!(
            overlay.support_summary.conservative_usable_cells < overlay.support_summary.cells,
            "fixture must contain intentionally masked exterior pixels"
        );
        assert_eq!(overlay.acquisition_ids, vec!["healthy-regional::local"]);
        assert_eq!(overlay.preparation_report.failed_acquisitions(), 0);
    }

    #[test]
    fn automatic_ground_fallback_uses_captured_conservative_policy_on_cohort_workers() {
        use crate::engine::lidar::{plan::RequestPlan, sources};
        use crate::engine::propagation;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let national_path = fixture.scratch.path().join("classified-national.las");
        std::fs::copy(&fixture.path, &national_path).unwrap();
        let mut selected = RequestPlan::resolve(
            &expanded_for_miss(&fixture.plan.requests[0]),
            &fixture.cancel,
        )
        .unwrap();
        replace_fixture_with_roof_only(&fixture);
        let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        catalog
            .sources
            .retain(|source| source.id == "usgs-3dep-ept");
        catalog.states.clear();
        let _sources = sources::TestCatalogRestore::replace(catalog);
        let mut request = fixture.plan.requests[0].clone();
        request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
        request.catalog_revision = sources::snapshot()
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        request.surface_context_m = 0.0;
        request.surface_footprints_only = true;
        let frame = selected.geometry.frame;
        request.clutter_footprints = vec![
            vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
                .into_iter()
                .map(|(x, y)| {
                    let (lat, lon) = frame.inverse(x, y);
                    (lon, lat)
                })
                .collect(),
        ];
        let mut national_request = request.clone();
        national_request.catalog_source_id = None;
        national_request.catalog_revision = None;
        let mut national = selected.coverage.acquisitions[0].clone();
        national.id = "classified-national".into();
        national.ept_url = national_path.to_string_lossy().into_owned();
        cache::store_catalog(
            &cache::catalog_key(&national_request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: vec![national],
            },
        );
        selected.request = request.clone();
        selected.geometry = geometry::RequestGeometry::from_request(&request).unwrap();
        selected.coverage.acquisitions[0].id = "estimated-regional::roof-only".into();
        let _restore = RestorePropagation(propagation::settings());
        let mut live = fixture.settings.clone();
        live.itm_dsm.ground_policy = GroundPolicy::LegacyMinimumReturnV1;
        propagation::configure(live);
        let mut plan = fixture.plan.clone();
        plan.requests = vec![request];
        plan.settings.itm_dsm.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
        plan.settings.itm_dsm.ground_policy = GroundPolicy::ConservativeV1;
        plan.resolved = Some(vec![ResolvedSurfaceRequest {
            surface: None,
            cached: Vec::new(),
            resource_limited: false,
            build: Some(Ok(Arc::new(selected))),
        }]);
        let context = plan.prepare(&fixture.cancel, true).unwrap();
        assert!(
            context.overlays.iter().any(|overlay| overlay
                .acquisition_ids
                .iter()
                .any(|id| id.starts_with("usgs-3dep-ept::"))),
            "captured conservative policy must reject regional estimated ground and acquire classified national fallback"
        );
        assert_eq!(
            sample_overlays_with_policy(
                context.overlays(),
                frame.origin_lat,
                frame.origin_lon,
                GroundPolicy::ConservativeV1
            ),
            SurfaceSample::Measured(6.0)
        );
        assert_eq!(
            propagation::settings().itm_dsm.ground_policy,
            GroundPolicy::LegacyMinimumReturnV1
        );
    }

    #[test]
    fn automatic_recovery_stops_before_national_bytes_when_another_region_covers() {
        use crate::engine::lidar::{plan::RequestPlan, sources};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let mut selected = RequestPlan::resolve(
            &expanded_for_miss(&fixture.plan.requests[0]),
            &fixture.cancel,
        )
        .unwrap();
        let mut catalog = sources::SourceCatalog::parse(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/resources/sources/lidar_sources.json"
        )))
        .unwrap();
        catalog
            .sources
            .retain(|source| source.id == "usgs-3dep-ept");
        catalog.states.clear();
        catalog.sources[0].tier = Some(sources::SourceTier::Regional);
        let mut national = catalog.sources[0].clone();
        national.id = "numerical-national-trap".into();
        national.name = "Unused national trap".into();
        national.tier = Some(sources::SourceTier::National);
        national.integration.status = "adapter_required".into();
        national.integration.adapter = None;
        national.discovery.r#type = "http_directory".into();
        national.discovery.parameters.clear();
        national.discovery.url = "http://127.0.0.1:9/numerical-national-trap/ept.json".into();
        national.delivery.mirrors.clear();
        national.coverage.bbox = Some([-79.0, 43.0, -78.0, 44.0]);
        national.quality.horizontal_crs = "EPSG:4326".into();
        national.quality.vertical_units = "meter".into();
        catalog.sources.push(national);
        let _sources = sources::TestCatalogRestore::replace(catalog);
        let base = "http://127.0.0.1:9/numerical-national-trap/";
        let path = cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path,br#"{"bounds":[-79,43,0,-78,44,100],"span":128,"points":2,"srs":{"horizontal":"4326"}}"#).unwrap();
        std::fs::write(
            cache::dataset_document_path(base, "0-0-0-0").unwrap(),
            br#"{"0-0-0-0":2}"#,
        )
        .unwrap();
        assert!(cache::store_tile(
            base,
            "0-0-0-0",
            b"do not decode national bytes"
        ));
        let mut request = fixture.plan.requests[0].clone();
        request.catalog_source_id = Some(sources::AUTOMATIC_SOURCE_ID.into());
        request.catalog_revision = sources::snapshot()
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        request.surface_context_m = 0.0;
        request.surface_footprints_only = true;
        let frame = selected.geometry.frame;
        request.clutter_footprints = vec![
            vec![(-4.0, -4.0), (4.0, -4.0), (0.0, 4.0), (-4.0, -4.0)]
                .into_iter()
                .map(|(x, y)| {
                    let (lat, lon) = frame.inverse(x, y);
                    (lon, lat)
                })
                .collect(),
        ];
        let mut regional_request = request.clone();
        regional_request.catalog_source_id = None;
        regional_request.catalog_revision = None;
        let mut regional = selected.coverage.acquisitions[0].clone();
        regional.id = "healthy-second-region".into();
        cache::store_catalog(
            &cache::catalog_key(&regional_request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: vec![regional],
            },
        );
        selected.request = request.clone();
        selected.geometry = geometry::RequestGeometry::from_request(&request).unwrap();
        selected.coverage.acquisitions[0].id = "failed-first-region::missing".into();
        selected.coverage.acquisitions[0].ept_url = fixture
            .scratch
            .path()
            .join("missing-first.las")
            .to_string_lossy()
            .into_owned();
        let overlay = load_or_build_planned(
            &request,
            &surface_key_for(&request),
            &fixture.cancel,
            crate::engine::download_tracker::cancel_all_generation(),
            Some(&selected),
        )
        .unwrap();
        assert_eq!(
            overlay.acquisition_ids,
            vec![
                "failed-first-region::missing",
                "usgs-3dep-ept::healthy-second-region"
            ]
        );
        assert_eq!(overlay.preparation_report.failed_acquisitions(), 1);
        assert_eq!(
            cache::read_tile(base, "0-0-0-0").unwrap().unwrap().bytes,
            b"do not decode national bytes"
        );
        assert_eq!(
            overlay.obstruction_height_m(frame.origin_lat, frame.origin_lon),
            Some(6.0)
        );
    }
    #[test]
    fn raster_memory_shared_fallback_is_charged_once_but_distinct_content_is_not() {
        let shared = Arc::new(overlay_of(obstruction_raster(1, 1, 0.5, 0.5, &[4.0])));
        let mut first = (*shared).clone();
        first.public_fallback = Some(shared.clone());
        let first = Arc::new(first.with_ordering_digest());
        let mut second = (*shared).clone();
        second.public_fallback = Some(shared.clone());
        let second = Arc::new(second.with_ordering_digest());
        let mut graph = memory::ResidentGraph::default();
        graph.overlay(&first);
        graph.overlay(&second);
        assert_eq!(
            graph.bytes(),
            first.decoded_bytes() + second.decoded_bytes() - shared.decoded_bytes()
        );
        let before = graph.bytes();
        graph.overlay(&shared);
        assert_eq!(graph.bytes(), before);
        let equal_but_distinct = Arc::new((*shared).clone());
        graph.overlay(&equal_but_distinct);
        assert_eq!(graph.bytes() - before, equal_but_distinct.decoded_bytes());
    }
    #[test]
    fn raster_memory_retained_capacity_includes_unused_plane_storage() {
        let mut surface = overlay_of(obstruction_raster(1, 1, 0.5, 0.5, &[4.0]));
        let before = surface.decoded_bytes();
        let capacity = surface.obstruction[0].levels.capacity();
        surface.obstruction[0].levels.reserve_exact(8192);
        let growth = surface.obstruction[0].levels.capacity() - capacity;
        assert_eq!(surface.decoded_bytes() - before, growth as u64);
    }
    use super::unlabeled_request as request;
    use super::*;

    #[test]
    fn pa08_known_descriptor_restore_and_eviction_advance_only_display_revision() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct Restore(Option<SurfaceMemoryCache>);
        impl Drop for Restore {
            fn drop(&mut self) {
                *SURFACES.lock().unwrap() = self.0.take().unwrap();
            }
        }
        let previous = std::mem::replace(
            &mut *SURFACES.lock().unwrap(),
            SurfaceMemoryCache {
                display_revision: Some(&DECODED_DISPLAY_REVISION),
                ..Default::default()
            },
        );
        let _restore = Restore(Some(previous));
        let fixture = native_profile_fixture();
        let initial = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!initial.overlays().is_empty());
        let key = surface_key_for(&fixture.plan.requests[0]);
        let descriptor = INDEX
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|e| e.key == key)
            .unwrap()
            .clone();
        let native_revision = data_revision();
        let resident = decoded_display_revision();
        let tiny = Arc::new(overlay_of(obstruction_raster(1, 1, 0., 0., &[2.])));
        let bytes = tiny.decoded_bytes();
        SURFACES
            .lock()
            .unwrap()
            .insert_with_limit("pa08-eviction".into(), tiny.clone(), bytes);
        assert!(!SURFACES.lock().unwrap().entries.contains_key(&key));
        assert!(decoded_display_revision() > resident);
        assert_eq!(data_revision(), native_revision);
        let before_restore = decoded_display_revision();
        let restored = load_descriptor(&descriptor).unwrap();
        assert!(decoded_display_revision() > before_restore);
        assert_eq!(data_revision(), native_revision);
        let warm = decoded_display_revision();
        assert!(Arc::ptr_eq(
            &restored,
            &load_descriptor(&descriptor).unwrap()
        ));
        assert_eq!(decoded_display_revision(), warm);
        SURFACES
            .lock()
            .unwrap()
            .insert(key.clone(), restored.clone());
        assert_eq!(
            decoded_display_revision(),
            warm,
            "same resident handle is not a replacement"
        );
        SURFACES.lock().unwrap().insert(key, tiny);
        assert!(decoded_display_revision() > warm);
        assert_eq!(data_revision(), native_revision);
    }

    #[test]
    fn coverage_node_plan_preserves_frozen_geometry_settings_and_generation() {
        let settings = crate::engine::propagation::PropagationSettings::default();
        let a = Site {
            id: 1,
            name: "A".into(),
            lat: 43.25,
            lon: -78.75,
        };
        let b = Site {
            id: 1,
            name: "Moved A".into(),
            lat: 43.26,
            lon: -78.74,
        };
        let ring = |site: &Site| {
            vec![vec![
                (site.lat, site.lon),
                (site.lat + 0.001, site.lon),
                (site.lat + 0.001, site.lon + 0.001),
                (site.lat, site.lon),
            ]]
        };
        let plan = SurfacePlan {
            settings: settings.clone(),
            footprint_inputs_complete: true,
            requests: vec![
                blob_request_for(&a, ring(&a), &settings.itm_dsm),
                blob_request_for(&b, ring(&b), &settings.itm_dsm),
            ],
            links: Vec::new(),
            owners: vec![vec![a.id], vec![b.id]],
            download_generation: 77,
            resolved: None,
            input_error: None,
        };
        let node = plan.for_node(&b);
        assert_eq!(node.requests.len(), 1);
        assert_eq!(node.requests[0].a.lat, b.lat);
        assert_eq!(node.requests[0].a.lon, b.lon);
        assert_eq!(
            node.requests[0].clutter_footprints,
            plan.requests[1].clutter_footprints
        );
        assert_eq!(node.settings, settings);
        assert_eq!(node.download_generation, 77);
        assert_eq!(plan.requests.len(), 2);
    }

    #[test]
    fn planned_corridor_survives_unrelated_planning_and_rejects_moved_ids() {
        let a = Site {
            id: 81001,
            name: "A".into(),
            lat: 0.0,
            lon: 0.0,
        };
        let b = Site {
            id: 81002,
            name: "B".into(),
            lat: 0.0,
            lon: 0.001,
        };
        let settings = crate::engine::propagation::PropagationSettings {
            itm_dsm: crate::engine::propagation::ItmDsmSettings {
                catalog_source_id: None,
                link_corridors: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let land_cover =
            crate::engine::landcover::LandCoverManager::new(Some(std::env::temp_dir()));
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = SurfacePlan::new(
            &[],
            &[PlannedLink {
                a: a.clone(),
                b: b.clone(),
                obstructable_spans: vec![(0.0, 0.2)],
            }],
            &land_cover,
            &settings,
            &cancel,
        );
        let original_key = surface_key_for(&plan.requests[0]);
        let mut moved = b.clone();
        moved.lon = 1.0;
        let moved_request = link_request_for(&a, &moved, vec![(0.0, 0.2)], &settings).unwrap();
        assert_ne!(
            surface_key_for(&moved_request),
            original_key,
            "moved IDs must not inherit another corridor"
        );
        let reverse = link_request_for(&b, &a, vec![(0.8, 1.0)], &settings).unwrap();
        assert_eq!(surface_key_for(&reverse), original_key);
        let coverage = SurfacePlan::new(&[], &[], &land_cover, &settings, &cancel);
        assert!(coverage.plan(&cancel).is_none());
        assert_eq!(
            surface_key_for(&plan.requests[0]),
            original_key,
            "coverage planning must not hide a narrow corridor"
        );
        assert_eq!(plan.requests[0].corridor_spans, vec![(0.0, 0.2)]);
    }

    #[test]
    fn overlapping_crops_have_one_precedence_for_profile_and_terminal() {
        let mut link = (*grid_overlay(41, 41, vec![6.0; 41 * 41])).clone();
        link.request_kind = Some(SurfaceRequestKind::Link);
        let mut blob = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
        blob.request_kind = Some(SurfaceRequestKind::Blob);
        let link = Arc::new(link);
        let blob = Arc::new(blob);
        for mut overlays in [vec![link.clone(), blob.clone()], vec![blob, link]] {
            order_overlays(&mut overlays);
            assert_eq!(
                sample_overlays(&overlays, 0.0, 0.0),
                SurfaceSample::Measured(6.0)
            );
            assert_eq!(terminal_surface_height(&overlays, 0.0, 0.0), Some(6.0));
            assert_eq!(
                compose_clutter_profile(
                    &[20.0; 3],
                    &[41; 3],
                    (0.0, -0.00005),
                    (0.0, 0.00005),
                    &overlays
                ),
                vec![6.0; 3]
            );
        }
    }

    #[test]
    fn missing_cells_search_the_next_crop_in_every_consumer() {
        let mut missing = (*grid_overlay(41, 41, vec![geometry::NODATA; 41 * 41])).clone();
        missing.request_kind = Some(SurfaceRequestKind::Link);
        let mut measured = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
        measured.request_kind = Some(SurfaceRequestKind::Blob);
        let overlays = vec![Arc::new(missing), Arc::new(measured)];
        assert_eq!(
            sample_overlays(&overlays, 0.0, 0.0),
            SurfaceSample::Measured(12.0)
        );
        assert_eq!(terminal_surface_height(&overlays, 0.0, 0.0), Some(12.0));
        assert_eq!(
            compose_clutter_profile(
                &[20.0; 3],
                &[41; 3],
                (0.0, -0.00005),
                (0.0, 0.00005),
                &overlays
            ),
            vec![12.0; 3]
        );
    }

    #[test]
    fn display_blobs_cover_catalog_links_but_preserve_registered_pair_priority() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, LocalRasterStore, LocalSurfacePair, RasterRole,
        };
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let bounds = crate::engine::terrain::RasterBounds {
            west: -0.01,
            south: -0.01,
            east: 0.01,
            north: 0.01,
        };
        let source = LocalRasterSource {
            sha256: "display-priority".into(),
            name: "Display priority fixture".into(),
            original_path: PathBuf::new(),
            cached_path: PathBuf::new(),
            role: RasterRole::ObstructionHeight,
            bounds,
            width: 1,
            height: 1,
            vertical_units: "metres".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let store = LocalRasterStore::default();
        store
            .insert(LocalRaster {
                source: source.clone(),
                tile: Arc::new(crate::engine::terrain::TerrainTile {
                    bounds,
                    width: 1,
                    height: 1,
                    storage: crate::engine::terrain::TerrainStorage::Dense(vec![9.0]),
                }),
            })
            .unwrap();
        let mut link = (*grid_overlay(1, 1, vec![6.0])).clone();
        link.request_kind = Some(SurfaceRequestKind::Link);
        link.local_surfaces = vec![FrozenLocalSurface {
            priority: 0,
            pair: None,
            height: store.snapshot(&source).unwrap(),
            ground: store.snapshot(&source),
            leases: Vec::new(),
        }];
        let mut blob = (*grid_overlay(1, 1, vec![30.0])).clone();
        blob.request_kind = Some(SurfaceRequestKind::Blob);
        let _link = TestSurfaceCleanup("display-catalog-link".into());
        let _blob = TestSurfaceCleanup("display-native-blob".into());
        SURFACES
            .lock()
            .unwrap()
            .insert(_blob.0.clone(), Arc::new(blob.with_ordering_digest()));
        for registered in [false, true] {
            link.local_surfaces[0].pair = registered.then(|| LocalSurfacePair {
                dsm: source.clone(),
                dtm: source.clone(),
                derived: Some(source.clone()),
                enabled: true,
            });
            SURFACES.lock().unwrap().insert(
                _link.0.clone(),
                Arc::new(link.clone().with_ordering_digest()),
            );
            let overlays = cached_display_overlays_for_bounds_with_settings(
                GeoBounds::default(),
                &Default::default(),
            );
            assert_eq!(
                overlays
                    .iter()
                    .find_map(|surface| surface.dsm_elevation_m(0.0, 0.0)),
                Some(if registered { 18.0 } else { 30.0 }),
                "only an explicitly registered pair may take priority over a blob"
            );
        }
    }

    #[test]
    fn narrow_cached_corridor_is_discoverable_after_coverage_and_context_stays_frozen() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        cache::configure(scratch.path());
        let a = Site {
            id: 81011,
            name: "A".into(),
            lat: 18.123,
            lon: 12.345,
        };
        let b = Site {
            id: 81012,
            name: "B".into(),
            lat: 18.123,
            lon: 12.346,
        };
        let settings = crate::engine::propagation::PropagationSettings {
            itm_dsm: crate::engine::propagation::ItmDsmSettings {
                catalog_source_id: None,
                link_corridors: true,
                ..Default::default()
            },
            ..Default::default()
        };
        let land_cover = crate::engine::landcover::LandCoverManager::new(Some(
            scratch.path().join("land-cover"),
        ));
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = SurfacePlan::new(
            &[],
            &[PlannedLink {
                a: a.clone(),
                b: b.clone(),
                obstructable_spans: vec![(0.0, 0.2)],
            }],
            &land_cover,
            &settings,
            &cancel,
        );
        let request = &plan.requests[0];
        let key = surface_key_for(request);
        let mut overlay = (*grid_overlay(41, 41, vec![6.0; 41 * 41])).clone();
        overlay.frame = geometry::LocalFrame::centered(a.lat, a.lon);
        overlay.dsm_source = Some(settings.itm_dsm.dsm_source);
        overlay.bounds = GeoBounds {
            west: a.lon - 0.0002,
            east: a.lon + 0.0002,
            south: a.lat - 0.0002,
            north: a.lat + 0.0002,
        };
        overlay.request_kind = Some(SurfaceRequestKind::Link);
        SURFACES
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::new(overlay.clone()));
        let frozen = plan.prepare(&cancel, false).unwrap();
        assert_eq!(
            sample_overlays(frozen.overlays(), a.lat, a.lon),
            SurfaceSample::Measured(6.0)
        );

        let coverage = SurfacePlan::new(&[], &[], &land_cover, &settings, &cancel);
        assert!(coverage.plan(&cancel).is_none());
        let individual = SurfacePlan::new(
            &[],
            &[PlannedLink {
                a: b.clone(),
                b: a.clone(),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &land_cover,
            &settings,
            &cancel,
        )
        .prepare(&cancel, false)
        .unwrap();
        assert_eq!(
            sample_overlays(individual.overlays(), a.lat, a.lon),
            SurfaceSample::Measured(6.0)
        );
        assert_eq!(
            individual
                .status((a.lat, a.lon), (b.lat, b.lon), 10)
                .use_kind,
            SurfaceUse::Partial
        );

        overlay.obstruction[0]
            .levels
            .fill(geometry::quantize_obstruction(12.0));
        SURFACES
            .lock()
            .unwrap()
            .insert(key.clone(), Arc::new(overlay));
        assert_eq!(
            sample_overlays(frozen.overlays(), a.lat, a.lon),
            SurfaceSample::Measured(6.0),
            "cache refresh mutated a running job"
        );
        assert!(!frozen.accepts_link((a.lat, a.lon), (b.lat, b.lon + 0.01)));
        assert!(frozen.accepts_link((b.lat, b.lon), (a.lat, a.lon)));
        remove_test_surface(&key);
    }

    struct NativeProfileFixture {
        scratch: tempfile::TempDir,
        _root: cache::TestRootRestore,
        _catalog: catalog::TestCatalogRestore,
        source: crate::graph::models::ResolvedNodeProfile,
        target: crate::graph::models::ResolvedNodeProfile,
        settings: crate::engine::propagation::PropagationSettings,
        land_cover: Arc<crate::engine::landcover::LandCoverManager>,
        terrain: Arc<crate::engine::terrain::TerrainManager>,
        land_cover_config: crate::engine::landcover::LandCoverConfig,
        cancel: Arc<AtomicBool>,
        plan: SurfacePlan,
        path: PathBuf,
        _surface: TestSurfaceCleanup,
        _offline: RestoreOffline,
    }

    pub(super) struct TestSurfaceCleanup(pub(super) String);

    struct TestSurfaceResidencyRestore(SurfaceMemoryCache);
    impl TestSurfaceResidencyRestore {
        fn isolate() -> Self {
            Self(std::mem::replace(
                &mut *SURFACES.lock().unwrap(),
                SurfaceMemoryCache {
                    display_revision: Some(&DECODED_DISPLAY_REVISION),
                    ..Default::default()
                },
            ))
        }
    }
    impl Drop for TestSurfaceResidencyRestore {
        fn drop(&mut self) {
            std::mem::swap(&mut *SURFACES.lock().unwrap(), &mut self.0);
        }
    }
    impl Drop for TestSurfaceCleanup {
        fn drop(&mut self) {
            remove_test_surface(&self.0);
        }
    }

    fn fixture_rectangle(
        source: &crate::graph::models::ResolvedNodeProfile,
        target: &crate::graph::models::ResolvedNodeProfile,
        western_half: bool,
    ) -> Vec<(f64, f64)> {
        let west = source.lon.min(target.lon) - 0.01;
        let east = if western_half {
            (source.lon + target.lon) / 2.0
        } else {
            source.lon.max(target.lon) + 0.01
        };
        let south = source.lat.min(target.lat) - 0.01;
        let north = source.lat.max(target.lat) + 0.01;
        vec![
            (west, south),
            (east, south),
            (east, north),
            (west, north),
            (west, south),
        ]
    }

    fn native_profile_fixture() -> NativeProfileFixture {
        native_profile_fixture_with_span(0.0001)
    }

    #[test]
    fn metric_plan_retains_catalog_decision_and_warm_hit_after_eviction() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let request = &fixture.plan.requests[0];
        // Changing the catalog after preflight cannot change this execution.
        cache::store_catalog(
            &cache::catalog_key(request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: Vec::new(),
            },
        );
        let cold = frozen.prepare(&fixture.cancel, true).unwrap();
        assert!(!cold.overlays().is_empty());
        assert!(
            cold.plan.resolved.is_none(),
            "published context must retain only admitted final rasters"
        );
        let warm = fixture.plan.resolve(&fixture.cancel, true);
        let expected = warm.resolved.as_ref().unwrap()[0]
            .surface
            .as_ref()
            .unwrap()
            .clone();
        remove_test_surface(&surface_key_for(request));
        INDEX
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entries
            .clear();
        std::fs::remove_file(&fixture.path).unwrap();
        let restored = warm.prepare(&fixture.cancel, true).unwrap();
        assert!(
            restored
                .overlays()
                .iter()
                .any(|overlay| Arc::ptr_eq(overlay, &expected))
        );
        assert_eq!(restored.cache_misses, 0);
    }

    #[test]
    fn metric_plan_invalid_request_is_structured_and_dateline_bounds_are_local() {
        let mut request = unlabeled_request(
            ("a".into(), 0.0, 0.0),
            ("b".into(), 0.0, 0.001),
            3.0,
            Vec::new(),
            &Default::default(),
        );
        request.a.lon = f64::INFINITY;
        assert_eq!(
            catalog::resolve(&request, &Arc::new(AtomicBool::new(false)))
                .unwrap_err()
                .code,
            SurfaceErrorCode::SurfaceIncomplete
        );
        assert_eq!(cache::catalog_key(&request), "invalid-catalog-request");
        assert!(geometry::RequestGeometry::from_request(&request).is_err());
        let crossing = GeoBounds {
            west: 179.9,
            east: -179.9,
            south: -1.0,
            north: 1.0,
        };
        assert!(crossing.contains(GeoBounds {
            west: -179.99,
            east: -179.98,
            south: 0.0,
            north: 0.1
        }));
        assert!(crossing.intersects(GeoBounds {
            west: 179.95,
            east: 180.0,
            south: 0.0,
            north: 0.1
        }));
        assert!(!crossing.intersects(GeoBounds {
            west: -1.0,
            east: 1.0,
            south: 0.0,
            north: 0.1
        }));
        assert!(geo_bounds_area(crossing) < 1.0);
    }

    #[test]
    fn metric_plan_expanded_miss_persists_exact_ept_selection_and_rejects_tampering() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture();
        let site = Site::new(&fixture.source);
        let frame = geometry::LocalFrame::centered(site.lat, site.lon);
        let ring = ring_to_wgs84(
            &[
                (-5.0, -5.0),
                (5.0, -5.0),
                (5.0, 5.0),
                (-5.0, 5.0),
                (-5.0, -5.0),
            ],
            &frame,
        );
        fixture.plan.requests = vec![blob_request_for(
            &site,
            vec![ring],
            &fixture.settings.itm_dsm,
        )];
        fixture.plan.owners = vec![vec![site.id]];
        let asked = &fixture.plan.requests[0];
        let expanded = expanded_for_miss(asked);
        let asked_geometry = geometry::RequestGeometry::from_request(asked).unwrap();
        let expanded_geometry = geometry::RequestGeometry::from_request(&expanded).unwrap();
        assert_ne!(asked_geometry.rings, expanded_geometry.rings);
        let base = "http://127.0.0.1:9/frozen-expanded/";
        let header_path = cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(header_path.parent().unwrap()).unwrap();
        let header = serde_json::json!({"bounds":[site.lon-0.02,site.lat-0.02,0.0,site.lon+0.02,site.lat+0.02,0.04],"points":3362,"span":1,"srs":{"horizontal":"4326"}});
        std::fs::write(&header_path, serde_json::to_vec(&header).unwrap()).unwrap();
        let hierarchy = cache::dataset_document_path(base, "0-0-0-0").unwrap();
        // These equally sized cells cover both the authored and expanded crop.
        // The independent requested-geometry plan must contain fewer of them.
        let mut nodes = std::collections::BTreeMap::new();
        nodes.insert("0-0-0-0".to_owned(), 3362u64);
        for x in 8..24 {
            for y in 8..24 {
                nodes.insert(format!("5-{x}-{y}-0"), 0);
            }
        }
        // Only the outside cell is populated; its coordinates are found from
        // actual geometry so the assertion does not depend on a snap-grid phase.
        let mut outside = None;
        for x in 8..24 {
            for y in 8..24 {
                let lon = site.lon - 0.02 + (x as f64 + 0.5) * 0.04 / 32.0;
                let lat = site.lat - 0.02 + (y as f64 + 0.5) * 0.04 / 32.0;
                let a = asked_geometry.frame.forward(lat, lon);
                let e = expanded_geometry.frame.forward(lat, lon);
                if !geometry::point_in_ring(&asked_geometry.rings[0], a)
                    && geometry::point_in_ring(&expanded_geometry.rings[0], e)
                {
                    outside = Some(format!("5-{x}-{y}-0"));
                }
            }
        }
        let outside = outside.expect("expanded crop includes a distinct EPT cell");
        nodes.insert(outside.clone(), 3362);
        for z in 0..5000 {
            nodes.insert(format!("13-4096-4096-{z}"), 1);
        }
        std::fs::write(&hierarchy, serde_json::to_vec(&nodes).unwrap()).unwrap();
        let body = std::fs::read(&fixture.path).unwrap();
        for key in ["0-0-0-0", &outside] {
            std::fs::write(cache::tile_path(base, key).unwrap(), &body).unwrap();
        }
        let acquisition = catalog::Acquisition {
            id: "frozen-ept-2026".into(),
            year: 2026,
            ept_url: format!("{base}ept.json"),
            source: asked.dsm_source,
            point_count: None,
            polygons: Vec::new(),
            rings: vec![fixture_rectangle(&fixture.source, &fixture.target, false)],
        };
        for request in [asked, &expanded] {
            cache::store_catalog(
                &cache::catalog_key(request),
                &cache::CatalogEntry {
                    complete: true,
                    acquisitions: vec![acquisition.clone()],
                },
            );
        }
        let direct = surface_extract::plan_tiles(
            &acquisition.ept_url,
            &asked_geometry.frame,
            &asked_geometry.rings,
            &asked_geometry.crops,
            asked.dsm_resolution_m,
            &fixture.cancel,
        )
        .unwrap();
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let build = frozen.resolved.as_ref().unwrap()[0]
            .build
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(build.geometry, expanded_geometry);
        let selected = build.acquisitions[0].as_ref().unwrap().as_ref().unwrap();
        assert!(selected.tiles.iter().any(|node| node.key == outside));
        assert!(
            selected.tiles.len() > direct.tiles.len(),
            "prefetch must include expanded-only dependencies"
        );
        let network = frozen.plan(&fixture.cancel).unwrap();
        assert_eq!(network.tiles.total_tiles(), selected.tiles.len());
        let partition = frozen.for_node(&site);
        assert!(Arc::ptr_eq(
            partition.resolved.as_ref().unwrap()[0]
                .build
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap(),
            build
        ));
        std::fs::write(&header_path, b"changed header").unwrap();
        std::fs::write(&hierarchy, b"changed hierarchy").unwrap();
        cache::store_catalog(
            &cache::catalog_key(&expanded),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: Vec::new(),
            },
        );
        let cold = partition.prepare(&fixture.cancel, true).unwrap();
        let surface = cold
            .overlays()
            .first()
            .expect("frozen source must prepare after metadata changes");
        assert_eq!(surface.source_details, vec![selected.detail.clone()]);
        assert!(
            selected.detail.budget_fallback.is_some(),
            "coarser input choice must survive publication"
        );
        assert_eq!(
            surface.preparation_report.acquisitions[0]
                .nodes
                .selected_nodes,
            selected.tiles.len() as u64
        );
        let text = cold
            .status((site.lat, site.lon), (site.lat, site.lon), 5)
            .to_string();
        assert!(
            text.contains("grid") && text.contains("finest populated"),
            "{text}"
        );
        let key = surface_key_for(asked);
        let _cleanup = TestSurfaceCleanup(key.clone());
        let directory = cache::Store::Surfaces.path().unwrap().join(&key);
        let loaded = load_surface(&directory).unwrap();
        assert_eq!(loaded.source_details, surface.source_details);
        assert_eq!(loaded.ordering_digest, surface.ordering_digest);
        let manifest_path = directory.join("surface.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest["source_details"][0]["selected_source_spacing_m"] = serde_json::json!(12345.0);
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(
            load_surface(&directory).is_none(),
            "changed provenance cannot reuse old product identity"
        );
    }

    #[test]
    fn metric_plan_invalid_inputs_never_reuse_or_write_a_sentinel_cache_entry() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let sentinel = "invalid-surface-request";
        let _cleanup = TestSurfaceCleanup(sentinel.into());
        SURFACES.lock().unwrap_or_else(|e| e.into_inner()).insert(
            sentinel.into(),
            Arc::new(overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[6.0; 9]))),
        );
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, 1e300] {
            for field in 0..5 {
                let mut request = fixture.plan.requests[0].clone();
                match field {
                    0 => request.a.lon = value,
                    1 => request.b.lat = value,
                    2 => request.corridor_half_width_m = value,
                    3 => request.surface_context_m = value,
                    _ => request.dsm_resolution_m = value,
                }
                assert!(lookup_public_memory(&request).is_none());
                assert!(lookup_public(&request).is_none());
                let error = prepare_cancellable_result(
                    &request,
                    &fixture.settings,
                    &fixture.cancel,
                    crate::engine::download_tracker::current_download_generation(),
                )
                .unwrap_err();
                assert_eq!(error.code, SurfaceErrorCode::SurfaceIncomplete);
                assert!(catalog::resolve(&request, &fixture.cancel).is_err());
                assert_eq!(surface_key_for(&request), sentinel);
                assert!(
                    !cache::Store::Surfaces
                        .path()
                        .unwrap()
                        .join(sentinel)
                        .exists()
                );
            }
        }
        cache::store_catalog(
            "invalid-catalog-request",
            &cache::CatalogEntry {
                complete: true,
                acquisitions: Vec::new(),
            },
        );
        assert!(cache::load_catalog("invalid-catalog-request").is_none());
        let mut site = Site::new(&fixture.source);
        site.lon = f64::INFINITY;
        assert!(prepare_node_blob(&site, &fixture.land_cover).is_none());
        assert!(restore_cached_node_blob(&site, &fixture.land_cover).is_none());
        assert!(cached_node_blob(&site, &fixture.land_cover).is_none());
    }

    #[test]
    fn metric_plan_dateline_cached_context_samples_short_path_and_node_partition() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture();
        let asked = unlabeled_request(
            ("west".into(), 0.0, 179.9996),
            ("east".into(), 0.0, -179.9996),
            3.0,
            Vec::new(),
            &fixture.settings.itm_dsm,
        );
        let geometry = geometry::RequestGeometry::from_request(&asked).unwrap();
        let bounds = bounds_for_rings(&geometry.rings, &geometry.frame).unwrap();
        assert!(bounds.west > bounds.east);
        assert!(bounds.longitude_width() < 0.002);
        let mut surface = overlay_of(obstruction_raster(5, 101, -2.0, 50.0, &[6.0; 505]));
        surface.frame = geometry.frame;
        surface.bounds = bounds;
        surface.coverage_ring = ring_to_wgs84(&geometry.rings[0], &geometry.frame);
        let key = surface_key_for(&asked);
        let _cleanup = TestSurfaceCleanup(key.clone());
        SURFACES
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(key, Arc::new(surface));
        fixture.plan.requests = vec![asked.clone()];
        let frozen = fixture.plan.resolve(&fixture.cancel, false);
        let context = frozen.prepare(&fixture.cancel, false).unwrap();
        let status = context.status((asked.a.lat, asked.a.lon), (asked.b.lat, asked.b.lon), 9);
        assert_eq!(status.policy_usable_probes, status.total_probes, "{status}");
        assert!(
            context
                .overlays_for_path((0.0, 179.9996), (0.0, -179.9996))
                .len()
                == 1
        );
        let site = Site {
            id: 57,
            name: "dateline".into(),
            lat: 0.0,
            lon: 179.999999,
        };
        let ring = vec![
            (179.9999, -0.0001),
            (-179.9999, -0.0001),
            (-179.9999, 0.0001),
            (179.9999, 0.0001),
            (179.9999, -0.0001),
        ];
        fixture.plan.requests = vec![blob_request_for(
            &site,
            vec![ring],
            &fixture.settings.itm_dsm,
        )];
        fixture.plan.owners = vec![vec![site.id]];
        assert!(fixture.plan.requests[0].validate().is_ok());
        assert_eq!(
            fixture.plan.for_node(&site).requests.len(),
            1,
            "normalized synthetic endpoint must not lose its owner"
        );
    }

    #[test]
    fn metric_cache_multispan_rejects_missing_polygon() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture_with_span(0.001);
        let catalog = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
        fixture.plan.requests[0].corridor_spans = vec![(0.0, 0.2), (0.8, 1.0)];
        cache::store_catalog(&cache::catalog_key(&fixture.plan.requests[0]), &catalog);
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let _segmented = TestSurfaceCleanup(surface_key_for(&frozen.requests[0]));
        let context = frozen.prepare(&fixture.cancel, true).unwrap();
        assert!(!context.overlays().is_empty());
        let mut missing = frozen.requests[0].clone();
        missing.corridor_spans = vec![(0.02, 0.18), (0.4, 0.6)];
        // A bounding box may be slightly larger than the polygons it indexes.
        // It must not stand in for checking the later requested polygons.
        let mut surface = (*context.overlays()[0]).clone();
        surface.bounds.north += 0.00001;
        surface.bounds.south -= 0.00001;
        let surface = Arc::new(surface);
        let key = surface_key_for(&frozen.requests[0]);
        index_surface(
            &key,
            &cache::Store::Surfaces.path().unwrap().join(&key),
            &surface,
        );
        SURFACES.lock().unwrap().insert(key, surface);
        assert!(
            lookup_public_memory(&missing).is_none(),
            "accepted an unprepared second polygon"
        );
        assert!(covering_surface(&missing, ReusePolicy::Complete).is_none());
    }

    #[test]
    fn metric_cache_multispan_reuses_later_polygon_after_restart() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture_with_span(0.001);
        let catalog = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
        fixture.plan.requests[0].corridor_spans = vec![(0.0, 0.2), (0.8, 1.0)];
        cache::store_catalog(&cache::catalog_key(&fixture.plan.requests[0]), &catalog);
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let _segmented = TestSurfaceCleanup(surface_key_for(&frozen.requests[0]));
        let context = frozen.prepare(&fixture.cancel, true).unwrap();
        assert!(!context.overlays().is_empty());
        let mut later = frozen.requests[0].clone();
        later.corridor_spans = vec![(0.82, 0.98)];
        assert!(
            lookup_public_memory(&later).is_some(),
            "lost the prepared second polygon"
        );
        drop(context);
        remove_test_surface(&surface_key_for(&frozen.requests[0]));
        *INDEX.lock().unwrap_or_else(|e| e.into_inner()) = SurfaceIndex::default();
        std::fs::remove_file(&fixture.path).unwrap();
        assert!(
            covering_surface(&later, ReusePolicy::Complete).is_some(),
            "restart lost the second polygon"
        );
        let mut changed = fixture.plan.clone();
        changed.requests = vec![later];
        let reused = changed.resolve(&fixture.cancel, true);
        let entry = &reused.resolved.as_ref().unwrap()[0];
        assert!(entry.surface.is_some() && entry.build.is_none());
    }

    #[test]
    fn metric_cache_primary_hit_precedes_optional_fragments() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let context = frozen.prepare(&fixture.cancel, true).unwrap();
        let primary = context.overlays()[0].clone();
        assert!(primary.decoded_bytes() < 1024 * 1024);
        const PIN_LIMIT: u64 = 144 * 1024 * 1024;
        let key = surface_key_for(&frozen.requests[0]);
        let directory = cache::Store::Surfaces.path().unwrap().join(&key);
        assert!(
            surface_extract::memory::with_available(PIN_LIMIT, || load_surface(&directory))
                .is_some(),
            "primary must fit by itself, including codec workspace"
        );
        let mut fragment = overlay_of(obstruction_raster(
            1024,
            1024,
            0.0,
            1.0,
            &vec![6.0; 1024 * 1024],
        ));
        fragment.bounds = primary.bounds;
        fragment.bounds.north = (fragment.bounds.north + fragment.bounds.south) * 0.5;
        fragment.bounds.east = (fragment.bounds.east + fragment.bounds.west) * 0.5;
        fragment.dsm_source = primary.dsm_source;
        fragment.catalog_source_id = primary.catalog_source_id.clone();
        fragment.catalog_revision = primary.catalog_revision;
        fragment.resolution_m = primary.resolution_m;
        let _cleanup = TestSurfaceCleanup("optional-fragment".into());
        index_surface(
            "optional-fragment",
            &fixture.scratch.path().join("fragment"),
            &fragment,
        );
        SURFACES
            .lock()
            .unwrap()
            .insert("optional-fragment".into(), Arc::new(fragment));
        drop(primary);
        drop(context);
        remove_test_surface(&surface_key_for(&frozen.requests[0]));
        let reused = fixture
            .plan
            .resolve_with_pin_limit(&fixture.cancel, true, PIN_LIMIT);
        let entry = &reused.resolved.as_ref().unwrap()[0];
        assert!(
            entry.surface.is_some(),
            "optional fragments crowded out the complete disk hit"
        );
        assert!(entry.build.is_none());
    }

    #[test]
    fn metric_cache_primary_hit_retains_hole_filling_overlap() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let context = frozen.prepare(&fixture.cancel, true).unwrap();
        let mut primary = (*context.overlays()[0]).clone();
        let mut fragment = primary.clone();
        fragment.coverage_ring.clear(); // A legacy overlap, not a containing hit.
        for raster in &mut primary.obstruction {
            raster.levels.fill(geometry::OBSTRUCTION_NODATA);
        }
        let lat = (fixture.source.lat + fixture.target.lat) * 0.5;
        let lon = (fixture.source.lon + fixture.target.lon) * 0.5;
        assert_eq!(
            primary.sample_obstruction_height(lat, lon),
            SurfaceSample::MissingData
        );
        assert_eq!(
            fragment.sample_obstruction_height(lat, lon),
            SurfaceSample::Measured(6.0)
        );
        let _cleanup = TestSurfaceCleanup("hole-filling-fragment".into());
        let key = surface_key_for(&frozen.requests[0]);
        {
            let mut surfaces = SURFACES.lock().unwrap();
            surfaces.insert(key, Arc::new(primary.with_ordering_digest()));
            surfaces.insert(
                "hole-filling-fragment".into(),
                Arc::new(fragment.with_ordering_digest()),
            );
        }
        let reused = fixture.plan.resolve(&fixture.cancel, true);
        let entry = &reused.resolved.as_ref().unwrap()[0];
        assert!(entry.surface.is_some() && entry.build.is_none());
        let prepared = reused.prepare(&fixture.cancel, true).unwrap();
        assert_eq!(
            sample_overlays(prepared.overlays(), lat, lon),
            SurfaceSample::Measured(6.0)
        );
    }

    #[test]
    fn metric_cache_polygon_boundary_tolerance_is_a_distance() {
        let triangle = vec![(0., 0.), (0.001, 0.001), (0.001, 0.), (0., 0.)];
        let outside = vec![
            (0.00045, 0.0004505),
            (0.00055, 0.0005505),
            (0.00055, 0.0005508),
            (0.00045, 0.0004508),
            (0.00045, 0.0004505),
        ];
        assert!(
            !coverage_contains(&triangle, &[], &[outside]),
            "a 5e-7 degree gap exceeds the 1e-9 degree boundary tolerance"
        );
    }

    #[test]
    fn metric_cache_polygon_proof_checks_concavity_dateline_and_gaps() {
        let concave = vec![
            (0., 0.),
            (4., 0.),
            (4., 4.),
            (3., 4.),
            (3., 1.),
            (2., 1.),
            (2., 4.),
            (0., 4.),
            (0., 0.),
        ];
        let crossing = vec![(1., 2.), (3.5, 2.), (3.5, 3.), (1., 3.), (1., 2.)];
        assert!(
            crossing
                .iter()
                .all(|&p| point_in_ring_inclusive(&concave, p))
        );
        assert!(!coverage_contains(&concave, &[], &[crossing]));
        let rectangle = |west, east| {
            vec![
                (west, -1.),
                (east, -1.),
                (east, 1.),
                (west, 1.),
                (west, -1.),
            ]
        };
        assert!(!coverage_contains(
            &[],
            &[rectangle(0., 1.), rectangle(2., 3.)],
            &[rectangle(0.2, 2.8)]
        ));
        assert!(coverage_contains(
            &rectangle(179.98, -179.98),
            &[],
            &[rectangle(179.99, -179.99)]
        ));
        let mut subdivided = vec![(0., 0.)];
        subdivided.extend((1..2_000).map(|i| (f64::from(i) / 2_000., 0.)));
        subdivided.extend([(1., 0.), (1., 1.), (0., 1.), (0., 0.)]);
        let along_edge = vec![(0.1, 0.), (0.9, 0.), (0.9, 0.9), (0.1, 0.9), (0.1, 0.)];
        assert!(
            along_edge
                .iter()
                .all(|&p| point_in_ring_inclusive(&subdivided, p))
        );
        assert!(
            !coverage_contains(&subdivided, &[], &[along_edge]),
            "complex proofs must fail closed within their work allowance"
        );
    }

    #[test]
    fn metric_cache_manifest_keeps_legacy_identity_and_binds_all_polygons() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let context = frozen.prepare(&fixture.cancel, true).unwrap();
        let path = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(&frozen.requests[0]))
            .join("surface.json");
        let bytes = std::fs::read(path).unwrap();
        let legacy: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert!(legacy.get("coverage_rings").is_none());
        let mut manifest: SurfaceManifest = serde_json::from_slice(&bytes).unwrap();
        assert!(manifest.valid_selection());
        let identity = manifest.product_identity;
        let ring = manifest.coverage_ring.clone();
        manifest.coverage_rings = vec![ring.clone(), ring];
        assert_ne!(manifest.selection_identity(), identity);
        manifest.product_identity = manifest.selection_identity();
        assert!(manifest.valid_selection());
        manifest.coverage_rings[1][1].0 += 0.00001;
        assert!(
            !manifest.valid_selection(),
            "later polygon must be bound by the product identity"
        );
        drop(context);
    }

    #[test]
    fn metric_plan_pin_refusal_preserves_frozen_cache_hit_decision() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let ready = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!ready.overlays().is_empty());
        let refused = fixture
            .plan
            .resolve_with_pin_limit(&fixture.cancel, true, 0);
        let entry = &refused.resolved.as_ref().unwrap()[0];
        assert!(
            entry.resource_limited
                && entry.surface.is_none()
                && entry.cached.is_empty()
                && entry.build.is_none()
        );
        // A subsequent tiny/new cache candidate cannot change that frozen refusal.
        let key = surface_key_for(&fixture.plan.requests[0]);
        SURFACES.lock().unwrap_or_else(|e| e.into_inner()).insert(
            key,
            Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 1.0, &[6.0]))),
        );
        let context = refused.prepare(&fixture.cancel, true).unwrap();
        assert!(context.overlays().is_empty());
        assert!(context.resource_limited && context.plan.resolved.is_none());
        assert!(
            context
                .status(
                    (fixture.source.lat, fixture.source.lon),
                    (fixture.target.lat, fixture.target.lon),
                    3
                )
                .to_string()
                .contains("memory limit")
        );
    }

    #[test]
    fn metric_plan_same_rectangle_keeps_distinct_required_catalog_selections() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture();
        let site = Site::new(&fixture.source);
        let frame = geometry::LocalFrame::centered(site.lat, site.lon);
        let mut requests = Vec::new();
        for (id, x) in [("required-west", -5.0), ("required-east", 5.0)] {
            let ring = ring_to_wgs84(
                &[
                    (x - 1.0, -1.0),
                    (x + 1.0, -1.0),
                    (x + 1.0, 1.0),
                    (x - 1.0, 1.0),
                    (x - 1.0, -1.0),
                ],
                &frame,
            );
            let request = blob_request_for(&site, vec![ring], &fixture.settings.itm_dsm);
            cache::store_catalog(
                &cache::catalog_key(&expanded_for_miss(&request)),
                &cache::CatalogEntry {
                    complete: true,
                    acquisitions: vec![catalog::Acquisition {
                        id: id.into(),
                        year: 2026,
                        ept_url: fixture.path.to_string_lossy().into_owned(),
                        source: request.dsm_source,
                        point_count: None,
                        polygons: Vec::new(),
                        rings: vec![fixture_rectangle(&fixture.source, &fixture.target, false)],
                    }],
                },
            );
            requests.push(request);
        }
        assert_eq!(
            surface_key_for(&requests[0]),
            surface_key_for(&requests[1]),
            "fixture shares the snapped preparation rectangle"
        );
        assert_ne!(
            cache::catalog_key(&requests[0]),
            cache::catalog_key(&requests[1])
        );
        fixture.plan.requests = requests;
        fixture.plan.owners = vec![vec![site.id], vec![site.id]];
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        let builds: Vec<_> = frozen
            .resolved
            .as_ref()
            .unwrap()
            .iter()
            .map(|entry| entry.build.as_ref().unwrap().as_ref().unwrap())
            .collect();
        assert_eq!(builds[0].coverage.ids(), vec!["required-west"]);
        assert_eq!(
            builds[1].coverage.ids(),
            vec!["required-east"],
            "same prepared crop must not merge different required/catalog geometry"
        );
        assert!(!Arc::ptr_eq(builds[0], builds[1]));
        let mut graph = ResidentGraph::default();
        graph.request_plan(builds[0]);
        let first_bytes = graph.bytes();
        graph.request_plan(builds[1]);
        assert!(
            graph.bytes() >= first_bytes + builds[1].retained_bytes(),
            "distinct frozen catalog selections own distinct memory"
        );
        let peak = builds[0].working_peak().unwrap();
        let mut retained = ResidentGraph::default();
        retained.opaque(1, decoded_cache_limit() - peak + 1);
        let refused = frozen
            .prepare_with_residents(&fixture.cancel, true, &retained)
            .unwrap();
        assert!(refused.overlays.is_empty());
        assert!(refused.resource_limited);
        assert!(
            refused
                .preparation_failures
                .iter()
                .any(|f| f.code == SurfaceErrorCode::SurfaceTooLarge)
        );
    }

    #[test]
    fn metric_plan_cached_hits_are_not_reported_as_uncovered_requests() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut fixture = native_profile_fixture();
        assert!(
            !fixture
                .plan
                .prepare(&fixture.cancel, true)
                .unwrap()
                .overlays()
                .is_empty()
        );
        let mut miss = fixture.plan.requests[0].clone();
        miss.a.lon += 0.001;
        miss.b.lon += 0.001;
        let entry = cache::load_catalog(&cache::catalog_key(&fixture.plan.requests[0])).unwrap();
        cache::store_catalog(&cache::catalog_key(&miss), &entry);
        fixture.plan.requests.push(miss);
        fixture.plan.owners.push(vec![99999]);
        let frozen = fixture.plan.resolve(&fixture.cancel, true);
        assert!(frozen.resolved.as_ref().unwrap()[0].surface.is_some());
        assert!(frozen.resolved.as_ref().unwrap()[1].build.is_some());
        let network = frozen.plan(&fixture.cancel).unwrap();
        assert_eq!(
            network.tiles.uncovered_requests, 0,
            "an admitted cache hit has measured input"
        );
        assert_eq!(network.owners, vec![vec![99999]]);
        assert_eq!(network.tiles.per_request.len(), 1);
    }

    #[test]
    fn raster_memory_small_native_product_builds_and_reloads_under_512_mib() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0001);
        let prepared = surface_extract::memory::with_available(512 * 1024 * 1024, || {
            fixture.plan.prepare(&fixture.cancel, true)
        })
        .unwrap();
        assert!(
            !prepared.overlays().is_empty(),
            "{:?}",
            prepared.preparation_failures
        );
        assert!(!prepared.resource_limited);
        assert!(prepared.preparation_failures.is_empty());
        let reloaded = surface_extract::memory::with_available(512 * 1024 * 1024, || {
            let request = &fixture.plan.requests[0];
            let directory = cache::Store::Surfaces
                .path()
                .unwrap()
                .join(surface_key_for(request));
            load_surface(&directory)
        });
        assert!(reloaded.is_some());
    }

    #[test]
    fn first_build_has_stage_progress() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0001);
        let mut progress = Vec::new();
        let prepared = fixture
            .plan
            .prepare_reporting(&fixture.cancel, true, &mut |event| progress.push(event))
            .unwrap();
        assert!(!prepared.overlays().is_empty());
        assert!(
            progress
                .iter()
                .any(|p| p.done == 0 && p.active_stage.is_some()),
            "first crop must show its active stage before completion"
        );
        let finished = progress.last().unwrap();
        assert_eq!(finished.completed, 1);
        assert_eq!(finished.failed, 0);
        let mut reused = Vec::new();
        fixture
            .plan
            .prepare_reporting(&fixture.cancel, true, &mut |event| reused.push(event))
            .unwrap();
        assert_eq!(reused.last().unwrap().reused, 1);
        assert_eq!(reused.last().unwrap().completed, 0);
    }

    fn batch_fixture_plan(
        fixture: &NativeProfileFixture,
        count: usize,
    ) -> (SurfacePlan, Vec<TestSurfaceCleanup>) {
        let mut plan = fixture.plan.clone();
        let catalog = cache::load_catalog(&cache::catalog_key(&plan.requests[0])).unwrap();
        let request = plan.requests[0].clone();
        plan.resolved = None;
        plan.requests = (0..count)
            .map(|i| {
                let mut request = request.clone();
                request.dsm_resolution_m = 0.9 + i as f64 * 0.025;
                cache::store_catalog(&cache::catalog_key(&expanded_for_miss(&request)), &catalog);
                request
            })
            .collect();
        plan.owners = vec![vec![fixture.source.id]; count];
        let cleanup = plan
            .requests
            .iter()
            .map(|request| TestSurfaceCleanup(surface_key_for(request)))
            .collect();
        (plan, cleanup)
    }

    #[test]
    fn cpu_scaling_preparation_uses_more_than_two_memory_admitted_jobs() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0001);
        let (plan, _cleanup) = batch_fixture_plan(&fixture, 4);
        let mut events = Vec::new();
        let prepared = surface_extract::runtime::with_pipeline_limit(4, || {
            plan.prepare_reporting(&fixture.cancel, true, &mut |event| events.push(event))
        })
        .unwrap();
        assert_eq!(
            prepared.overlays.len(),
            4,
            "{:?}",
            prepared.preparation_failures
        );
        assert!(events.iter().any(|event| event.pipeline_slots == 4));
    }

    #[test]
    fn memory_limit_runs_sequentially_and_completed_surfaces_survive_later_cancel() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0001);
        let (plan, _cleanup) = batch_fixture_plan(&fixture, 6);
        let mut events = Vec::new();
        // Publication admits native codec plus a 128 MiB reload allowance:
        // one tiny product fits 512 MiB, but two cannot each fit its half.
        let prepared = surface_extract::memory::with_available(512 * 1024 * 1024, || {
            plan.prepare_reporting(&fixture.cancel, true, &mut |event| {
                events.push(event);
                if event.completed >= 1 {
                    fixture.cancel.store(true, Ordering::Relaxed);
                }
            })
        });
        assert!(prepared.is_none());
        assert!(events.iter().all(|event| event.pipeline_slots <= 1));
        fixture.cancel.store(false, Ordering::Relaxed);
        let mut reused = Vec::new();
        let prepared = plan
            .prepare_reporting(&fixture.cancel, true, &mut |event| reused.push(event))
            .unwrap();
        assert_eq!(
            prepared.overlays.len(),
            6,
            "{:?}",
            prepared.preparation_failures
        );
        assert!(reused.last().unwrap().reused >= 1);
        assert_eq!(
            reused.last().unwrap().completed + reused.last().unwrap().reused,
            6
        );
    }

    #[test]
    #[ignore = "explicit full-path release qualification: 100 source-complete local LiDAR products"]
    fn real_lidar_hundred_request_preparation_reuses_after_restart() {
        use sha2::{Digest, Sha256};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        struct RestoreBudget(u64, bool);
        impl Drop for RestoreBudget {
            fn drop(&mut self) {
                DECODED_CACHE_LIMIT_BYTES.store(self.0, Ordering::Relaxed);
                DECODED_CACHE_AUTOMATIC.store(self.1, Ordering::Relaxed);
            }
        }
        let _budget = RestoreBudget(
            DECODED_CACHE_LIMIT_BYTES.load(Ordering::Relaxed),
            DECODED_CACHE_AUTOMATIC.load(Ordering::Relaxed),
        );
        set_decoded_cache_automatic(true);
        let detection_deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while crate::engine::decoded_memory::snapshot().total_bytes == 0
            && std::time::Instant::now() < detection_deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let memory_allowance = decoded_cache_limit();
        let available_workers = std::thread::available_parallelism().map_or(1, usize::from);
        let fixture = native_profile_fixture_with_span(0.0001);
        let (plan, _cleanup) = batch_fixture_plan(&fixture, 100);
        let mut records = Vec::new();
        let mut reference_payloads = None;
        for (name, backend, workers, slots) in [
            (
                "serial-cpu",
                surface_extract::runtime::SurfaceBackend::Cpu,
                1,
                1,
            ),
            (
                "pipelined-cpu",
                surface_extract::runtime::SurfaceBackend::Cpu,
                2,
                2,
            ),
            (
                "wide-cpu",
                surface_extract::runtime::SurfaceBackend::Cpu,
                available_workers,
                available_workers,
            ),
            (
                "auto",
                surface_extract::runtime::SurfaceBackend::Auto,
                available_workers,
                2,
            ),
        ] {
            for request in &plan.requests {
                remove_test_surface(&surface_key_for(request));
                let directory = cache::Store::Surfaces
                    .path()
                    .unwrap()
                    .join(surface_key_for(request));
                assert!(
                    directory.starts_with(fixture.scratch.path()),
                    "qualification cleanup stays inside its owned fixture"
                );
                if directory.exists() {
                    std::fs::remove_dir_all(directory).unwrap();
                }
            }
            let trace = surface_extract::compiler::Trace::default();
            let started = std::time::Instant::now();
            let mut last = PrepareProgress::default();
            let mut peak_slots = 0;
            let prepared = surface_extract::runtime::with_config(
                surface_extract::runtime::CompileConfig { backend, workers },
                || {
                    surface_extract::runtime::with_pipeline_limit(slots, || {
                        trace.run(|| {
                            plan.prepare_reporting(&fixture.cancel, true, &mut |event| {
                                peak_slots = peak_slots.max(event.pipeline_slots);
                                last = event;
                            })
                        })
                    })
                },
            )
            .unwrap();
            let wall_seconds = started.elapsed().as_secs_f64();
            assert_eq!(
                prepared.overlays.len(),
                100,
                "{:?}",
                prepared.preparation_failures
            );
            assert!(prepared.preparation_failures.is_empty());
            assert_eq!(last.completed, 100);
            let mut hashes = Vec::new();
            for overlay in &prepared.overlays {
                let mut digest = Sha256::new();
                for raster in &overlay.obstruction {
                    digest.update(&raster.levels);
                }
                for raster in &overlay.ground {
                    for value in &raster.values {
                        digest.update(value.to_le_bytes());
                    }
                }
                for raster in &overlay.density {
                    digest.update(&raster.percent);
                }
                for raster in &overlay.support {
                    for cell in &raster.cells {
                        digest.update(cell.to_bytes());
                    }
                }
                hashes.push(serde_json::json!({"resolution_m":overlay.resolution_m,"payload_sha256":format!("{:x}", digest.finalize())}));
            }
            hashes.sort_by(|a, b| {
                a["resolution_m"]
                    .as_f64()
                    .unwrap()
                    .total_cmp(&b["resolution_m"].as_f64().unwrap())
            });
            if let Some(reference) = &reference_payloads {
                assert_eq!(
                    &hashes, reference,
                    "{name} changed published surface payloads"
                );
            } else {
                reference_payloads = Some(hashes.clone());
            }
            records.push(serde_json::json!({"mode":name,"workers":workers,"requested_slots":slots,"peak_slots":peak_slots,"memory_allowance_bytes":memory_allowance,"wall_seconds":wall_seconds,"timings":trace.snapshot(),"products":last.completed,"file_cache":"unknown-or-warm","payloads":hashes}));
            drop(prepared);
        }
        for request in &plan.requests {
            remove_test_surface(&surface_key_for(request));
        }
        let mut last = PrepareProgress::default();
        let restarted = plan
            .prepare_reporting(&fixture.cancel, true, &mut |event| last = event)
            .unwrap();
        assert_eq!(restarted.overlays.len(), 100);
        assert_eq!(last.reused, 100);
        assert_eq!(last.completed, 0);
        records.push(serde_json::json!({"mode":"disk-restart-reuse","products":last.reused,"builds":last.completed}));
        let directory = Path::new(".feature-work/lidar-cpu-scaling-2026-11-13");
        std::fs::create_dir_all(directory).unwrap();
        std::fs::write(
            directory.join("hundred-request-preparation.json"),
            serde_json::to_vec_pretty(&records).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn surface_manifest_preserves_selection_identity_at_fractional_resolutions() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0001);
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert_eq!(
            prepared.overlays.len(),
            1,
            "{:?}",
            prepared.preparation_failures
        );
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(&fixture.plan.requests[0]));
        let mut manifest: SurfaceManifest =
            serde_json::from_slice(&std::fs::read(directory.join("surface.json")).unwrap())
                .unwrap();
        for index in 0..100 {
            let spacing = 0.9 + index as f64 * 0.025;
            manifest.resolution_m = spacing;
            for detail in &mut manifest.source_details {
                detail.requested_grid_spacing_m = spacing;
            }
            manifest.product_identity = manifest.selection_identity();
            let restored: SurfaceManifest =
                serde_json::from_slice(&serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
            assert_eq!(
                restored.product_identity,
                restored.selection_identity(),
                "stored selection identity changed at resolution {spacing:?}"
            );
            assert_eq!(
                restored.resolution_m.to_bits(),
                spacing.to_bits(),
                "manifest spacing lost a float bit"
            );
        }
    }

    fn native_profile_fixture_with_span(longitude_span: f64) -> NativeProfileFixture {
        // Every caller already holds TEST_ROOT_GUARD, matching the catalog and
        // localhost acquisition tests' lock order. Never let future cache
        // freshness checks turn these native-file fixtures into HTTP requests.
        let _offline = RestoreOffline(crate::engine::download_tracker::control_state());
        crate::engine::download_tracker::set_offline(true);
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let _catalog = catalog::TestCatalogRestore::isolate();
        let mut source = crate::headless::link::default_receiver();
        source.id = 81101;
        source.lat = 43.234;
        source.lon = -78.567;
        let mut target = source.clone();
        target.id = 81102;
        target.lon += longitude_span;
        let settings = crate::engine::propagation::PropagationSettings {
            itm_dsm: crate::engine::propagation::ItmDsmSettings {
                catalog_source_id: None,
                link_corridors: true,
                link_half_width_m: 6.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            scratch.path().join("land-cover"),
        )));
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = SurfacePlan::new(
            &[],
            &[PlannedLink {
                a: Site::new(&source),
                b: Site::new(&target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &land_cover,
            &settings,
            &cancel,
        );
        let request = &plan.requests[0];
        let frame = geometry::LocalFrame::for_pair(request);
        let path = scratch.path().join("classified.las");
        let mut builder = las::Builder::from((1, 2));
        builder.transforms.x.scale = 0.0000001;
        builder.transforms.y.scale = 0.0000001;
        let mut writer = las::Writer::from_path(&path, builder.into_header().unwrap()).unwrap();
        let half_length = ((crate::engine::terrain::haversine_distance_m(
            source.lat, source.lon, target.lat, target.lon,
        ) / 2.0)
            .ceil() as i32
            + 10)
            .max(20);
        for x in -20..=20 {
            for y in -half_length..=half_length {
                let (lat, lon) = frame.inverse(f64::from(x), f64::from(y));
                for (z, classification) in [
                    (100.0, las::point::Classification::Ground),
                    (106.0, las::point::Classification::HighVegetation),
                ] {
                    writer
                        .write_point(las::Point {
                            x: lon,
                            y: lat,
                            z,
                            classification,
                            return_number: 1,
                            number_of_returns: 1,
                            ..Default::default()
                        })
                        .unwrap();
                }
            }
        }
        writer.close().unwrap();
        cache::store_catalog(
            &cache::catalog_key(request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions: vec![catalog::Acquisition {
                    id: "synthetic-2026".into(),
                    year: 2026,
                    ept_url: path.to_string_lossy().into_owned(),
                    source: settings.itm_dsm.dsm_source,
                    point_count: None,
                    polygons: Vec::new(),
                    rings: vec![fixture_rectangle(&source, &target, false)],
                }],
            },
        );
        let initial = plan.prepare(&cancel, false).unwrap();
        assert_eq!(
            initial
                .status((source.lat, source.lon), (target.lat, target.lon), 10)
                .use_kind,
            SurfaceUse::Categorical
        );
        let terrain = Arc::new(
            crate::engine::terrain::TerrainManager::with_config_prepared(
                Some(scratch.path().join("terrain")),
                crate::engine::terrain::TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: false,
                    enable_glo30: false,
                    enable_legacy_skadi_fallback: false,
                    fallback_elevation_m: 100.0,
                    ..Default::default()
                },
            ),
        );
        let land_cover_config = crate::engine::landcover::LandCoverConfig {
            enabled: false,
            ..Default::default()
        };
        let _surface = TestSurfaceCleanup(surface_key_for(request));
        NativeProfileFixture {
            scratch,
            _root,
            _catalog,
            source,
            target,
            settings,
            land_cover,
            terrain,
            land_cover_config,
            cancel,
            plan,
            path,
            _surface,
            _offline,
        }
    }

    #[test]
    fn ground_policy_new_defaults_are_explicit_and_conservative() {
        let settings = crate::engine::propagation::PropagationSettings::default();
        let json = serde_json::to_value(settings).unwrap();
        assert_eq!(json["itm_dsm"]["ground_policy"], "conservative_v1");
    }

    pub(super) fn disk_only_display_fixture() -> (GeoBounds, impl Drop) {
        let residency = TestSurfaceResidencyRestore::isolate();
        let fixture = native_profile_fixture();
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let bounds = prepared.overlays()[0].bounds();
        drop(prepared);
        remove_test_surface(&surface_key_for(&fixture.plan.requests[0]));
        *INDEX.lock().unwrap() = SurfaceIndex::default();
        // Keep the persisted files and isolated cache root alive while rendering.
        struct HoldFixture {
            _fixture: NativeProfileFixture,
            _residency: TestSurfaceResidencyRestore,
        }
        impl Drop for HoldFixture {
            fn drop(&mut self) {}
        }
        (
            bounds,
            HoldFixture {
                _fixture: fixture,
                _residency: residency,
            },
        )
    }

    #[test]
    fn disk_blobs_take_budget_before_resident_link_corridors() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _residency = TestSurfaceResidencyRestore::isolate();
        let fixture = native_profile_fixture();
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let native = prepared.overlays()[0].clone();
        let bounds = native.bounds();
        let key = surface_key_for(&fixture.plan.requests[0]);
        let directory = INDEX
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap()
            .directory
            .clone();
        let mut manifest: SurfaceManifest =
            serde_json::from_slice(&std::fs::read(directory.join("surface.json")).unwrap())
                .unwrap();
        manifest.request_kind = Some(SurfaceRequestKind::Blob);
        write_surface_manifest(&directory, &manifest).unwrap();
        let limit = 256 * 1024 * 1024;
        let mut link = (*native).clone();
        link.obstruction[0]
            .levels
            .fill(geometry::quantize_obstruction(99.0));
        link.obstruction[0].levels.reserve_exact(limit as usize);
        drop(native);
        drop(prepared);
        remove_test_surface(&key);
        let _link = TestSurfaceCleanup("display-resident-large-link".into());
        SURFACES
            .lock()
            .unwrap()
            .insert(_link.0.clone(), Arc::new(link.with_ordering_digest()));
        *INDEX.lock().unwrap() = SurfaceIndex::default();
        let overlays = surface_extract::memory::with_available(limit, || {
            load_cached_display_overlays_for_bounds_with_settings(bounds, &fixture.settings, || {
                true
            })
        })
        .unwrap();
        assert!(
            overlays
                .iter()
                .map(|surface| surface.decoded_bytes())
                .sum::<u64>()
                <= limit
        );
        assert_eq!(overlays.iter().find_map(|surface| surface.dsm_elevation_m(
            fixture.source.lat, fixture.source.lon)), Some(106.0),
            "resident link must not exclude a disk-only blob from the display budget");
    }

    #[test]
    fn cancelled_display_waiter_does_not_start_a_disk_decode() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let key = surface_key_for(&fixture.plan.requests[0]);
        let descriptor = INDEX
            .lock()
            .unwrap()
            .entries
            .iter()
            .find(|entry| entry.key == key)
            .unwrap()
            .clone();
        drop(prepared);
        remove_test_surface(&key);
        let hits = DISK_HITS.load(Ordering::Relaxed);
        let cancelled = AtomicBool::new(false);
        let decode_guard = DECODE_LOCK.lock().unwrap();
        std::thread::scope(|scope| {
            let (ready, waiting) = std::sync::mpsc::sync_channel(1);
            let cancellation = &cancelled;
            let descriptor = &descriptor;
            let worker = scope.spawn(move || {
                load_descriptor_if(descriptor, &|| {
                    let _ = ready.try_send(());
                    !cancellation.load(Ordering::Relaxed)
                })
            });
            let signalled = waiting.recv_timeout(std::time::Duration::from_secs(5));
            cancelled.store(true, Ordering::Relaxed);
            drop(decode_guard);
            signalled.unwrap();
            assert!(worker.join().unwrap().is_none());
        });
        assert_eq!(DISK_HITS.load(Ordering::Relaxed), hits);
    }

    #[test]
    fn duplicate_resident_descriptors_leave_room_for_link_gap_fallback() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _residency = TestSurfaceResidencyRestore::isolate();
        let fixture = native_profile_fixture();
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let native = prepared.overlays()[0].clone();
        let bounds = native.bounds();
        let mut cleanup = Vec::new();
        for index in 0..MAX_CONTEXT_OVERLAYS / 2 {
            let mut blob = (*grid_overlay(1, 1, vec![geometry::NODATA])).clone();
            blob.request_kind = Some(SurfaceRequestKind::Blob);
            blob.frame = native.frame;
            blob.bounds = bounds;
            let blob = Arc::new(blob.with_ordering_digest());
            let key = format!("display-empty-blob-{index}");
            index_surface(&key, &fixture.scratch.path().join(&key), &blob);
            SURFACES.lock().unwrap().insert(key.clone(), blob);
            cleanup.push(TestSurfaceCleanup(key));
        }
        let overlays = load_cached_display_overlays_for_bounds_with_settings(
            bounds,
            &fixture.settings,
            || true,
        )
        .unwrap();
        assert_eq!(overlays.iter().find_map(|surface| surface.dsm_elevation_m(
            fixture.source.lat, fixture.source.lon)), Some(106.0),
            "duplicate resident descriptors must not crowd out link gap data");
    }

    fn replace_fixture_with_roof_only(fixture: &NativeProfileFixture) {
        rewrite_fixture_returns(fixture, |point| {
            if point.classification == las::point::Classification::Ground {
                return false;
            }
            point.classification = las::point::Classification::Unclassified;
            point.z = 20.0;
            true
        });
    }

    fn rewrite_fixture_returns(
        fixture: &NativeProfileFixture,
        mutate: impl Fn(&mut las::Point) -> bool,
    ) {
        let mut reader = las::Reader::from_path(&fixture.path).unwrap();
        let header = reader.header().clone();
        let points: Vec<_> = reader.points().map(Result::unwrap).collect();
        drop(reader);
        let mut writer = las::Writer::from_path(&fixture.path, header).unwrap();
        for mut point in points {
            if mutate(&mut point) {
                writer.write_point(point).unwrap();
            }
        }
        writer.close().unwrap();
    }

    #[test]
    fn ground_policy_native_roof_zero_keeps_categorical_at_terminals_and_interior() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        replace_fixture_with_roof_only(&fixture);
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!context.overlays().is_empty());
        let profile = compose_clutter_profile(
            &[20.0; 10],
            &[41; 10],
            (fixture.source.lat, fixture.source.lon),
            (fixture.target.lat, fixture.target.lon),
            context.overlays(),
        );
        assert_eq!(profile, vec![20.0; 10]);
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 10],
                &[41; 10],
                from,
                to,
                context.overlays(),
                GroundPolicy::LegacyMinimumReturnV1
            ),
            vec![0.0; 10]
        );
        let status = context.status(from, to, 10);
        assert_eq!(status.policy_usable_probes, 0);
        assert_eq!(status.estimated_ground_probes, 10);
        assert_eq!(status.rejected_probes, 10);
        let raw =
            cached_surface_at_with_policy(from.0, from.1, GroundPolicy::ConservativeV1).unwrap();
        assert_eq!(raw.obstruction_height_m, 0.0);
        assert_eq!(
            raw.support.unwrap().ground_method,
            geometry::GroundMethod::MinimumReturnObserved
        );
        assert_eq!(
            raw.support.unwrap().rejection,
            Some(SupportRejection::UnclassifiedGround)
        );
        // Reopen through the production loader, proving evidence survives disk.
        let key = surface_key_for(&fixture.plan.requests[0]);
        remove_test_surface(&key);
        std::fs::remove_file(&fixture.path).unwrap();
        let warm = fixture.plan.prepare(&fixture.cancel, false).unwrap();
        assert_eq!(warm.status(from, to, 10).estimated_ground_probes, 10);
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 10],
                &[41; 10],
                from,
                to,
                warm.overlays(),
                GroundPolicy::LegacyMinimumReturnV1
            ),
            vec![0.0; 10]
        );
    }

    #[test]
    fn canceled_manifest_last_publication_preserves_the_previous_generation() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(&fixture.plan.requests[0]));
        let previous = std::fs::read(directory.join("surface.json")).unwrap();
        let old = load_surface(&directory).unwrap();
        let stage = |prefix: &str| {
            let temporary = tempfile::tempdir_in(fixture.scratch.path()).unwrap();
            let mut manifest: SurfaceManifest = serde_json::from_slice(&previous).unwrap();
            for files in [
                &mut manifest.obstruction_files,
                &mut manifest.ground_files,
                &mut manifest.density_files,
                &mut manifest.support_files,
            ] {
                for file in files {
                    let new = format!("{prefix}-{file}");
                    std::fs::copy(directory.join(&*file), temporary.path().join(&new)).unwrap();
                    *file = new;
                }
            }
            manifest.lidar_coverage_fraction = Some(0.5);
            manifest.preparation_report.acquisitions[0]
                .nodes
                .cache_corruptions = 1;
            manifest.preparation_report.acquisitions[0]
                .nodes
                .recovered_nodes = 1;
            let checkpoints = manifest.files().count() + 2;
            std::fs::write(
                temporary.path().join("surface.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            (temporary, checkpoints)
        };
        let (temporary, checkpoints) = stage("canceled");
        let seen = std::sync::atomic::AtomicUsize::new(0);
        let result = publish_surface(
            temporary.path(),
            &directory,
            &AtomicBool::new(false),
            &|| {
                if seen.fetch_add(1, Ordering::Relaxed) + 1 == checkpoints {
                    Err(SurfaceError::canceled())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result.unwrap_err().code, SurfaceErrorCode::Canceled);
        assert_eq!(
            std::fs::read(directory.join("surface.json")).unwrap(),
            previous
        );
        assert_eq!(
            load_surface(&directory).unwrap().cache_fingerprint(),
            old.cache_fingerprint()
        );
        assert!(!std::fs::read_dir(&directory).unwrap().any(|entry| {
            entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("canceled-")
        }));
        let (temporary, _) = stage("committed");
        let refreshed = publish_surface(
            temporary.path(),
            &directory,
            &AtomicBool::new(false),
            &|| Ok(()),
        )
        .unwrap();
        assert!(refreshed.catalog_complete);
        assert!(load_surface(&directory).unwrap().catalog_complete);
        assert_eq!(refreshed.catalog_footprint_fraction, Some(0.5));
        assert_ne!(refreshed.cache_fingerprint(), old.cache_fingerprint());
        let point = (fixture.source.lat, fixture.source.lon);
        assert_eq!(
            sample_overlays(original.overlays(), point.0, point.1),
            SurfaceSample::Measured(6.0)
        );
    }

    #[test]
    fn partial_source_report_and_failure_support_survive_real_disk_reload() {
        use crate::engine::lidar::report::{FailedNode, FailureStage};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let key = surface_key_for(&fixture.plan.requests[0]);
        let directory = cache::Store::Surfaces.path().unwrap().join(&key);
        let path = directory.join("surface.json");
        let mut manifest: SurfaceManifest =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let mut summary = SupportSummary::default();
        for (file, obstruction) in manifest
            .support_files
            .iter()
            .zip(&original.overlays()[0].obstruction)
        {
            let mut support =
                geometry::read_support_raster(&directory.join(file), obstruction).unwrap();
            for cell in &mut support.cells {
                cell.mark_failed_source();
            }
            geometry::write_support_raster(&directory.join(file), &support).unwrap();
            summary.add_raster(&support, obstruction);
        }
        manifest.support_summary = summary;
        manifest.catalog_complete = false;
        let nodes = &mut manifest.preparation_report.acquisitions[0].nodes;
        nodes.selected_nodes += 1;
        nodes.failed_nodes.push(FailedNode {
            key: "0-0-0-0".into(),
            bounds: [-500.0, 500.0, -500.0, 500.0],
            stage: FailureStage::Decode,
            error: SurfaceError::new(SurfaceErrorCode::PdalFailed, "truncated synthetic node"),
            cached_candidate: true,
            attempts: 2,
        });
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        remove_test_surface(&key);
        INDEX.lock().unwrap().scanned = false;
        let reopened = fixture.plan.prepare(&fixture.cancel, false).unwrap();
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        let status = reopened.status(from, to, 5);
        assert_eq!(status.policy_usable_probes, 0);
        assert_eq!(status.failed_source_probes, 5);
        assert_eq!(status.failed_nodes, 1);
        assert_eq!(status.catalog_incomplete_surfaces, 1);
        assert_eq!(
            status.source_reports[0].preparation.acquisitions[0]
                .nodes
                .failed_nodes[0]
                .key,
            "0-0-0-0"
        );
        for policy in GroundPolicy::ALL {
            assert_eq!(
                compose_clutter_profile_with_policy(
                    &[20.0; 5],
                    &[41; 5],
                    from,
                    to,
                    reopened.overlays(),
                    policy
                ),
                vec![20.0; 5]
            );
        }
        assert_eq!(
            load_surface(&directory).unwrap().preparation_report,
            manifest.preparation_report
        );
        // Published contexts own their original evidence and remain immutable.
        assert_eq!(
            sample_overlays(original.overlays(), from.0, from.1),
            SurfaceSample::Measured(6.0)
        );
    }

    #[test]
    fn unavailable_acquisition_is_reported_when_no_surface_can_be_prepared() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        std::fs::remove_file(&fixture.path).unwrap();
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(context.overlays().is_empty());
        let status = context.status(
            (fixture.source.lat, fixture.source.lon),
            (fixture.target.lat, fixture.target.lon),
            3,
        );
        assert_eq!(
            status.failed_acquisitions, 1,
            "a failed acquisition disappeared from the result"
        );
        assert!(!status.source_reports.is_empty());
    }

    #[test]
    fn incomplete_catalog_surface_refreshes_through_real_memory_and_disk_paths() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let initial = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!initial.overlays().is_empty());
        let request = &fixture.plan.requests[0];
        let key = surface_key_for(request);
        let directory = cache::Store::Surfaces.path().unwrap().join(&key);
        let manifest_path = directory.join("surface.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest["catalog_complete"] = serde_json::json!(false);
        std::fs::write(&manifest_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        remove_test_surface(&key);
        INDEX.lock().unwrap().scanned = false;
        // Offline lookup loads the incomplete disk product into real decoded memory.
        assert!(lookup_with_policy(request, ReusePolicy::online()).is_some());
        rewrite_fixture_returns(&fixture, |point| {
            point.classification == las::point::Classification::Ground
        });
        crate::engine::download_tracker::set_offline(false);
        assert!(
            lookup_with_policy(request, ReusePolicy::online()).is_none(),
            "online lookup accepted incomplete memory/disk/index metadata"
        );
        let mut narrower = request.clone();
        narrower.corridor_spans = vec![(0.2, 0.8)];
        narrower.corridor_half_width_m *= 0.5;
        assert!(covering_surface(&narrower, ReusePolicy::Complete).is_none());
        assert!(covering_surface(&narrower, ReusePolicy::Partial).is_some());
        let (partial, _) = cached_request_overlays(request);
        assert!(
            !partial.is_empty(),
            "explicit partial fallback remains discoverable"
        );
        // Direct build-directory lookup cannot bypass the same predicate.
        let direct = load_or_build(
            request,
            &key,
            &fixture.cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
        .unwrap();
        assert!(direct.catalog_complete);
        assert_eq!(
            direct.obstruction_height_m(fixture.source.lat, fixture.source.lon),
            Some(0.0)
        );
        let recovered = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let from = (fixture.source.lat, fixture.source.lon);
        assert_eq!(
            sample_overlays(recovered.overlays(), from.0, from.1),
            SurfaceSample::Measured(0.0)
        );
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        assert_eq!(saved["catalog_complete"], true);
        // Complete discovery with genuine footprint gaps stays reusable.
        let mut saved = saved;
        saved["lidar_coverage_fraction"] = serde_json::json!(0.55);
        std::fs::write(&manifest_path, serde_json::to_vec(&saved).unwrap()).unwrap();
        remove_test_surface(&key);
        std::fs::remove_file(&fixture.path).unwrap();
        let complete_partial = lookup_with_policy(request, ReusePolicy::online()).unwrap();
        assert_eq!(complete_partial.catalog_footprint_fraction(), Some(0.55));
        assert!(complete_partial.catalog_complete());
    }

    #[test]
    fn incomplete_refresh_with_catalog_only_failure_keeps_generation_and_context_provenance() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.001);
        let request = &fixture.plan.requests[0];
        let mut context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(request));
        let previous = std::fs::read(directory.join("surface.json")).unwrap();
        let frame = geometry::LocalFrame::for_pair(request);
        rewrite_fixture_returns(&fixture, |point| frame.forward(point.y, point.x).1 < -10.0);
        // Native decoding and all four persistent planes are real. This fixture
        // supplies only discovery's completeness bit, without a provider call.
        let candidate_key = "catalog-subset-fixture";
        let candidate = load_or_build(
            request,
            candidate_key,
            &fixture.cancel,
            fixture.plan.download_generation,
        )
        .unwrap();
        assert!(candidate.preparation_report.complete());
        let point = (fixture.target.lat, fixture.target.lon);
        assert_eq!(
            candidate.sample_obstruction_height(point.0, point.1),
            SurfaceSample::MissingData
        );
        let staged = cache::Store::Surfaces.path().unwrap().join(candidate_key);
        let mut manifest: SurfaceManifest =
            serde_json::from_slice(&std::fs::read(staged.join("surface.json")).unwrap()).unwrap();
        manifest.catalog_complete = false;
        std::fs::write(
            staged.join("surface.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        let checkpoints = std::sync::atomic::AtomicUsize::new(0);
        let canceled = publish_surface(&staged, &directory, &AtomicBool::new(false), &|| {
            if checkpoints.fetch_add(1, Ordering::Relaxed) + 1 == 2 {
                Err(SurfaceError::canceled())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert_eq!(canceled.code, SurfaceErrorCode::Canceled);
        let failure =
            publish_surface(&staged, &directory, &AtomicBool::new(false), &|| Ok(())).unwrap_err();
        assert_eq!(failure.code, SurfaceErrorCode::SurfaceIncomplete);
        assert!(!failure.source.as_ref().unwrap().catalog_complete);
        assert!(failure.source.as_ref().unwrap().preparation.complete());
        assert_eq!(
            std::fs::read(directory.join("surface.json")).unwrap(),
            previous
        );
        // Feed the actual publication failure into the frozen context, exactly
        // as prepare does when a replacement cannot be published.
        context.preparation_failures.push(failure);
        let status = context.status((fixture.source.lat, fixture.source.lon), point, 9);
        assert_eq!(status.policy_usable_probes, 9);
        assert_eq!(status.catalog_incomplete_surfaces, 1);
        assert_eq!(status.failed_nodes, 0);
        assert_eq!(status.failed_acquisitions, 0);
        assert_eq!(status.preparation_errors.len(), 1);
        assert_eq!(status.source_reports.len(), 1);
        assert!(!status.source_reports[0].catalog_complete);
        // With no previous useful generation, this same partial candidate is
        // still publishable and reloadable, preserving useful first results.
        let first_directory = fixture.scratch.path().join("first-partial");
        let first = publish_surface(&staged, &first_directory, &AtomicBool::new(false), &|| {
            Ok(())
        })
        .unwrap();
        assert!(!first.catalog_complete);
        assert!(load_surface(&first_directory).is_some());
    }

    #[test]
    fn incomplete_refresh_preserves_useful_warm_and_disk_only_generations() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for disk_only in [false, true] {
            let fixture = native_profile_fixture_with_span(0.001);
            let request = &fixture.plan.requests[0];
            let catalog_key = cache::catalog_key(request);
            let complete_catalog = cache::load_catalog(&catalog_key).unwrap();
            let mut partial_catalog = complete_catalog.clone();
            let mut missing = partial_catalog.acquisitions[0].clone();
            missing.id = "missing-western-survey".into();
            missing.year += 1;
            missing.ept_url = fixture
                .scratch
                .path()
                .join("missing.las")
                .to_string_lossy()
                .into_owned();
            missing.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
            partial_catalog.acquisitions.insert(0, missing);
            cache::store_catalog(&catalog_key, &partial_catalog);
            let original = fixture.plan.prepare(&fixture.cancel, true).unwrap();
            let old = Arc::clone(&original.overlays()[0]);
            assert!(!old.preparation_report.complete());
            let from = (fixture.source.lat, fixture.source.lon);
            let to = (fixture.target.lat, fixture.target.lon);
            assert_eq!(original.status(from, to, 9).policy_usable_probes, 9);
            let key = surface_key_for(request);
            let directory = cache::Store::Surfaces.path().unwrap().join(&key);
            let previous = std::fs::read(directory.join("surface.json")).unwrap();
            let manifest: SurfaceManifest = serde_json::from_slice(&previous).unwrap();
            let previous_planes: Vec<_> = manifest
                .files()
                .map(|file| {
                    (
                        file.to_string(),
                        std::fs::read(directory.join(file)).unwrap(),
                    )
                })
                .collect();
            let native_bytes = std::fs::read(&fixture.path).unwrap();
            let frame = geometry::LocalFrame::for_pair(request);
            rewrite_fixture_returns(&fixture, |point| frame.forward(point.y, point.x).1 < -10.0);
            if disk_only {
                remove_test_surface(&key);
                INDEX.lock().unwrap().scanned = false;
            }
            // A complete cached catalog prevents provider calls; its ordinary
            // missing acquisition keeps this refreshed extraction incomplete.
            crate::engine::download_tracker::set_offline(false);
            let refreshed = fixture.plan.prepare(&fixture.cancel, true).unwrap();
            assert_eq!(
                std::fs::read(directory.join("surface.json")).unwrap(),
                previous,
                "an incomplete refresh replaced the previous useful generation"
            );
            for (file, bytes) in &previous_planes {
                assert_eq!(std::fs::read(directory.join(file)).unwrap(), *bytes);
            }
            assert_eq!(refreshed.status(from, to, 9).policy_usable_probes, 9);
            assert_eq!(
                refreshed.overlays()[0].cache_fingerprint(),
                old.cache_fingerprint()
            );
            assert_eq!(Arc::ptr_eq(&refreshed.overlays()[0], &old), !disk_only);
            let attempted = refreshed.preparation_failures[0].source.as_ref().unwrap();
            assert_eq!(attempted.preparation.failed_acquisitions(), 1);
            assert!(
                attempted
                    .preparation
                    .acquisitions
                    .iter()
                    .map(|a| a.nodes.accepted_points)
                    .sum::<u64>()
                    < old
                        .preparation_report
                        .acquisitions
                        .iter()
                        .map(|a| a.nodes.accepted_points)
                        .sum::<u64>()
            );
            assert_eq!(refreshed.status(from, to, 9).preparation_errors.len(), 1);
            assert_eq!(refreshed.status(from, to, 9).failed_acquisitions, 2);
            // Failed refreshes are retryable. A complete recovery may replace
            // the old partial generation and retire its obsolete disk planes.
            std::fs::write(&fixture.path, native_bytes).unwrap();
            cache::store_catalog(&catalog_key, &complete_catalog);
            let recovered = fixture.plan.prepare(&fixture.cancel, true).unwrap();
            assert!(recovered.preparation_failures.is_empty());
            assert!(recovered.overlays()[0].preparation_report.complete());
            assert_eq!(recovered.status(from, to, 9).policy_usable_probes, 9);
            assert_ne!(
                std::fs::read(directory.join("surface.json")).unwrap(),
                previous
            );
            assert_eq!(
                sample_overlays(original.overlays(), from.0, from.1),
                SurfaceSample::Measured(6.0)
            );
        }
    }

    #[test]
    fn a_failed_acquisition_preserves_an_independent_useful_acquisition() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let request = &fixture.plan.requests[0];
        let key = cache::catalog_key(request);
        let mut catalog = cache::load_catalog(&key).unwrap();
        let mut broken = catalog.acquisitions[0].clone();
        broken.id = "missing-western-survey".into();
        broken.year += 1;
        broken.ept_url = fixture
            .scratch
            .path()
            .join("missing.las")
            .to_string_lossy()
            .into_owned();
        broken.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
        catalog.acquisitions.insert(0, broken);
        cache::store_catalog(&key, &catalog);
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!context.overlays().is_empty());
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        let status = context.status(from, to, 5);
        assert_eq!(status.failed_acquisitions, 1);
        assert_eq!(status.policy_usable_probes, 5);
        assert_eq!(
            compose_clutter_profile_with_policy(
                &[20.0; 5],
                &[41; 5],
                from,
                to,
                context.overlays(),
                GroundPolicy::ConservativeV1
            ),
            vec![6.0; 5]
        );
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(request));
        let reloaded = load_surface(&directory).unwrap();
        assert_eq!(reloaded.preparation_report.failed_acquisitions(), 1);
        assert_eq!(
            reloaded.preparation_report.acquisitions[0].acquisition_id,
            "missing-western-survey"
        );
    }

    #[test]
    fn ground_policy_native_cache_requires_support_and_current_format() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!context.overlays().is_empty());
        let directory = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(surface_key_for(&fixture.plan.requests[0]));
        let path = directory.join("surface.json");
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(manifest["format"], SURFACE_FORMAT);
        assert!(
            manifest["support_files"]
                .as_array()
                .is_some_and(|files| !files.is_empty())
        );
        let reopened = load_surface(&directory).unwrap();
        assert!(reopened.support_summary.conservative_usable_cells > 0);
        let saved = manifest.clone();
        for version in 1..SURFACE_FORMAT {
            manifest["format"] = serde_json::json!(version);
            std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            assert!(load_surface(&directory).is_none());
            INDEX.lock().unwrap().scanned = false;
            ensure_surface_index();
            assert!(INDEX.lock().unwrap().entries.is_empty());
        }
        manifest = saved.clone();
        manifest["support_files"] = serde_json::json!([]);
        std::fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        assert!(load_surface(&directory).is_none());
        std::fs::write(&path, serde_json::to_vec(&saved).unwrap()).unwrap();
        let support_path = directory.join(saved["support_files"][0].as_str().unwrap());
        let original = std::fs::read(&support_path).unwrap();
        std::fs::write(&support_path, b"corrupt").unwrap();
        assert!(load_surface(&directory).is_none());
        std::fs::write(&support_path, &original).unwrap();
        assert!(load_surface(&directory).is_some());
        std::fs::remove_file(&support_path).unwrap();
        assert!(load_surface(&directory).is_none());
        // Invalid derived data rebuilds from the retained native input offline.
        let rebuilt = load_or_build(
            &fixture.plan.requests[0],
            &surface_key_for(&fixture.plan.requests[0]),
            &fixture.cancel,
            crate::engine::download_tracker::cancel_all_generation(),
        )
        .unwrap();
        assert_eq!(rebuilt.support_summary, reopened.support_summary);
        assert!(fixture.path.exists());
    }

    #[test]
    fn ground_policy_native_classified_zero_and_bounded_building_inference_are_usable() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        {
            let fixture = native_profile_fixture();
            rewrite_fixture_returns(&fixture, |point| {
                point.classification == las::point::Classification::Ground
            });
            let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
            let from = (fixture.source.lat, fixture.source.lon);
            let to = (fixture.target.lat, fixture.target.lon);
            for policy in GroundPolicy::ALL {
                assert_eq!(
                    compose_clutter_profile_with_policy(
                        &[20.0; 10],
                        &[41; 10],
                        from,
                        to,
                        context.overlays(),
                        policy
                    ),
                    vec![0.0; 10]
                );
            }
            assert_eq!(context.status(from, to, 10).observed_ground_probes, 10);
        }
        let fixture = native_profile_fixture_with_span(0.0008);
        let frame = geometry::LocalFrame::for_pair(&fixture.plan.requests[0]);
        rewrite_fixture_returns(&fixture, |point| {
            point.classification != las::point::Classification::Ground
                || frame.forward(point.y, point.x).1.abs() > 25.0
        });
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        let center = frame.inverse(0.0, 0.0);
        let sample = cached_surface_at(center.0, center.1).unwrap();
        assert_eq!(
            sample.support.unwrap().ground_method,
            geometry::GroundMethod::ClassifiedBracketed
        );
        assert_eq!(sample.support.unwrap().direct_ground_returns, 0);
        assert!(sample.support.unwrap().ground_source_distance_m.unwrap() < 300.0);
        assert!(sample.support.unwrap().rejection.is_none());
        assert_eq!(sample.obstruction_height_m, 6.0);
        assert_eq!(
            compose_clutter_profile(&[20.0; 10], &[41; 10], from, to, context.overlays()),
            vec![6.0; 10]
        );
        assert!(context.status(from, to, 10).interpolated_ground_probes > 0);
    }

    #[test]
    fn ground_policy_native_open_ground_gap_remains_missing_with_visible_support() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0008);
        let frame = geometry::LocalFrame::for_pair(&fixture.plan.requests[0]);
        rewrite_fixture_returns(&fixture, |point| {
            point.classification != las::point::Classification::Ground
                || frame.forward(point.y, point.x).1 < -35.0
        });
        let context = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        assert!(cached_surface_at(to.0, to.1).is_none());
        let support =
            cached_support_at_with_policy(to.0, to.1, GroundPolicy::ConservativeV1).unwrap();
        assert_eq!(support.ground_method, geometry::GroundMethod::Missing);
        assert_eq!(support.surface_method, geometry::SurfaceMethod::Observed);
        assert!(support.direct_surface_returns > 0);
        assert_eq!(support.direct_ground_returns, 0);
        assert_eq!(support.ground_source_distance_m, None);
        assert_eq!(support.rejection, Some(SupportRejection::MissingGround));
        assert_eq!(
            context.status(to, to, 1).observed_surface_probes,
            1,
            "missing DTM must not erase observed DSM evidence from diagnostics"
        );
        for policy in GroundPolicy::ALL {
            let profile = compose_clutter_profile_with_policy(
                &[20.0; 10],
                &[41; 10],
                from,
                to,
                context.overlays(),
                policy,
            );
            assert_eq!(profile.last(), Some(&20.0));
        }
        assert!(context.status(from, to, 10).missing_probes > 0);
    }

    #[test]
    fn ground_policy_native_network_profiles_use_the_workers_captured_policy() {
        use crate::engine::propagation;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = RestorePropagation(propagation::settings());
        let fixture = native_profile_fixture_with_span(0.001);
        replace_fixture_with_roof_only(&fixture);
        write_class_tile(&fixture, 41);
        fixture
            .land_cover
            .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let mut results = Vec::new();
        for policy in GroundPolicy::ALL {
            let mut settings = fixture.settings.clone();
            settings.itm_dsm.ground_policy = policy;
            let mut source = fixture.source.clone();
            let mut target = fixture.target.clone();
            source.node_type = crate::graph::models::NodeType::Repeater;
            target.node_type = crate::graph::models::NodeType::Repeater;
            source.antenna_height_agl = 1.5;
            target.antenna_height_agl = 1.5;
            let run = crate::link_solve::LinkSolve {
                cache: None,
                nodes: vec![source, target],
                target: None,
                frequency_mhz: 915.0,
                snr_marginal_db: -1000.0,
                ambient_noise: Default::default(),
                land_cover_config: Default::default(),
                terrain: fixture.terrain.clone(),
                land_cover: fixture.land_cover.clone(),
                population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                    Some(fixture.scratch.path().join("population")),
                    Vec::new(),
                )),
                lidar_storage: Default::default(),
                population_data_revision: 0,
                propagation_status: "Captured ground policy".into(),
                propagation: settings.clone(),
                cancel: None,
                saved_links: None,
            };
            settings.itm_dsm.ground_policy = if policy == GroundPolicy::ConservativeV1 {
                GroundPolicy::LegacyMinimumReturnV1
            } else {
                GroundPolicy::ConservativeV1
            };
            propagation::configure(settings);
            let (sender, receiver) = std::sync::mpsc::channel();
            run.run(sender, crate::jobs::Wake::noop());
            let links: Vec<_> = receiver
                .try_iter()
                .flat_map(|message| match message {
                    crate::jobs::CalcMessage::PartialResult(links) => links,
                    _ => Vec::new(),
                })
                .collect();
            assert_eq!(links.len(), 2);
            results.push(links[0].path_loss_db);
        }
        assert!(
            (results[0] - results[1]).abs() > 0.1,
            "network profiles must use their captured policy rather than the opposing global default"
        );
        // The expected direction guards against consistently using the globals.
        assert!(
            results[0] > results[1],
            "conservative categorical canopy must exceed legacy roof-only zero loss in this fixture"
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn ground_policy_rejected_acquisitions_continue_without_mixing_ground_or_losing_zero() {
        let mut newest = (*grid_overlay(41, 41, vec![0.0; 41 * 41])).clone();
        newest.request_kind = Some(SurfaceRequestKind::Link);
        for cell in &mut newest.support[0].cells {
            cell.clear_ground();
            cell.observe_ground(false);
        }
        let mut older = (*grid_overlay(41, 41, vec![12.0; 41 * 41])).clone();
        older.request_kind = Some(SurfaceRequestKind::Blob);
        older.ground[0].values.fill(100.0);
        let mut combined = newest.clone();
        combined.obstruction.extend(older.obstruction.clone());
        combined.support.extend(older.support.clone());
        combined.ground.extend(older.ground.clone());
        for overlays in [
            vec![Arc::new(newest.clone()), Arc::new(older.clone())],
            vec![Arc::new(combined)],
        ] {
            let from = (0.0, -0.00005);
            let to = (0.0, 0.00005);
            assert_eq!(
                compose_clutter_profile_with_policy(
                    &[20.0; 3],
                    &[41; 3],
                    from,
                    to,
                    &overlays,
                    GroundPolicy::ConservativeV1
                ),
                vec![12.0; 3]
            );
            assert_eq!(
                compose_clutter_profile_with_policy(
                    &[20.0; 3],
                    &[41; 3],
                    from,
                    to,
                    &overlays,
                    GroundPolicy::LegacyMinimumReturnV1
                ),
                vec![0.0; 3]
            );
            let sample = overlays
                .iter()
                .find_map(|overlay| {
                    overlay.diagnostic_at(0.0, 0.0, GroundPolicy::ConservativeV1, true)
                })
                .unwrap();
            assert_eq!(sample.dsm_elevation_m, Some(112.0));
        }
        for cell in &mut newest.support[0].cells {
            cell.mark_failed_source();
        }
        let overlays = [Arc::new(newest), Arc::new(older)];
        for policy in GroundPolicy::ALL {
            assert_eq!(
                sample_overlays_with_policy(&overlays, 0.0, 0.0, policy),
                SurfaceSample::Measured(12.0)
            );
            assert_eq!(
                sample_overlays_with_policy(&overlays[..1], 0.0, 0.0, policy),
                SurfaceSample::MissingData
            );
        }
    }

    #[test]
    fn ground_policy_frozen_link_headless_point_profile_and_map_prefix_use_captured_policy() {
        use crate::engine::propagation;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = RestorePropagation(propagation::settings());
        let fixture = native_profile_fixture_with_span(0.001);
        replace_fixture_with_roof_only(&fixture);
        write_class_tile(&fixture, 41);
        fixture
            .land_cover
            .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
        let categorical = crate::engine::landcover::LandCoverConfig::default();
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.antenna_height_agl = 1.5;
        target.antenna_height_agl = 1.5;
        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let mut profiles = Vec::new();
        let mut prefixes = Vec::new();
        for (policy, expected) in [
            (GroundPolicy::ConservativeV1, 20.0),
            (GroundPolicy::LegacyMinimumReturnV1, 0.0),
        ] {
            let mut settings = fixture.settings.clone();
            settings.itm_dsm.ground_policy = policy;
            let plan = SurfacePlan::cached(
                &[],
                &[PlannedLink {
                    a: Site::new(&source),
                    b: Site::new(&target),
                    obstructable_spans: vec![(0.0, 1.0)],
                }],
                &fixture.land_cover,
                &settings,
                &fixture.cancel,
            );
            let context = plan.prepare(&fixture.cancel, false).unwrap();
            assert_eq!(
                surface_key_for(&plan.requests[0]),
                surface_key_for(&fixture.plan.requests[0]),
                "policy must reuse stored data"
            );
            let mut changed = settings.clone();
            changed.itm_dsm.ground_policy = if expected == 20.0 {
                GroundPolicy::LegacyMinimumReturnV1
            } else {
                GroundPolicy::ConservativeV1
            };
            propagation::configure(changed);
            for reference in [
                crate::graph::models::HeightReference::Ground,
                crate::graph::models::HeightReference::Surface,
            ] {
                source.antenna_height_reference = reference;
                target.antenna_height_reference = reference;
                let evaluated = crate::link_eval::evaluate_with_context(
                    &source,
                    &target,
                    915.0,
                    &fixture.terrain,
                    &fixture.land_cover,
                    &categorical,
                    &context,
                    &fixture.cancel,
                )
                .unwrap();
                assert_eq!(evaluated.clutter_profile, vec![expected; 10]);
                assert_eq!(evaluated.terrain_profile, vec![100.0; 10]);
                assert_eq!(evaluated.surface_status.ground_policy, policy);
                profiles.push(evaluated.path_loss_db);
            }
            source.antenna_height_reference = crate::graph::models::HeightReference::Ground;
            target.antenna_height_reference = crate::graph::models::HeightReference::Ground;
            let mut mesh = crate::graph::routing::MeshNetwork::new();
            mesh.frequency_mhz = 915.0;
            prefixes.push(crate::app::actions::evaluate_link_along_path(
                &mesh,
                &fixture.terrain,
                &fixture.land_cover,
                &categorical,
                &source,
                &target,
                &settings,
            ));
            let engine = crate::headless::engine::Engine::for_profile_tests(
                fixture.scratch.path(),
                fixture.terrain.clone(),
                fixture.land_cover.clone(),
                settings,
                categorical.clone(),
            );
            let point =
                crate::headless::query::point_report(&engine, source.lat, source.lon, 1.0).unwrap();
            assert_eq!(point.lidar_surface.unwrap().obstruction_height_m, 0.0);
            assert_eq!(
                point.measured_obstruction_height_m,
                if expected == 0.0 { Some(0.0) } else { None }
            );
            assert_eq!(point.lidar_support.unwrap().policy, policy);
            let profile = crate::headless::query::terrain_profile(
                &engine,
                (source.lat, source.lon),
                (target.lat, target.lon),
                Some(10),
            )
            .unwrap();
            assert!(
                profile
                    .points
                    .iter()
                    .all(|point| point.clutter_m == expected && point.ground_m == 100.0)
            );
            assert_eq!(profile.surface_status.ground_policy, policy);
            let link = crate::headless::link::evaluate_link(
                &engine,
                &source,
                &target,
                915.0,
                crate::headless::link::ReferenceLevel::Sensitivity,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(link.surface_status.ground_policy, policy);
            assert_eq!(link.forward.path_loss_db, profiles[profiles.len() - 2]);
            let mut request = crate::headless::heights::HeightSolveRequest::new(
                crate::headless::heights::HeightGoal::Fresnel60,
            );
            request.max_height_m = 2.0;
            request.reference = crate::headless::link::ReferenceLevel::Sensitivity;
            let height = crate::headless::heights::solve(
                &engine,
                &source,
                &target,
                915.0,
                &request,
                &Default::default(),
            )
            .unwrap();
            assert_eq!(height.surface_status.ground_policy, policy);
            assert_eq!(
                height.surface_status.policy_usable_probes,
                if expected == 0.0 { 10 } else { 0 }
            );
        }
        assert!(
            (profiles[0] - profiles[2]).abs() > 0.1,
            "fixture must distinguish policy effects on RF"
        );
        assert_eq!(
            prefixes[0].len(),
            9,
            "100 m path has ten profile vertices and nine evaluated prefixes"
        );
        assert!(
            prefixes[0]
                .iter()
                .zip(&prefixes[1])
                .any(|(a, b)| (a.1 - b.1).abs() > 0.1)
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn ground_policy_support_changes_worker_identity_and_decoded_cost() {
        let original = (*grid_overlay(3, 3, vec![0.0; 9])).clone();
        let mut estimated = original.clone();
        for cell in &mut estimated.support[0].cells {
            cell.clear_ground();
            cell.observe_ground(false);
        }
        let estimated = estimated.with_ordering_digest();
        assert_ne!(original.ordering_digest, estimated.ordering_digest);
        assert_ne!(original.cache_fingerprint(), estimated.cache_fingerprint());
        let mut without_support = original.clone();
        without_support.support = Vec::new();
        assert_eq!(
            original.decoded_bytes() - without_support.decoded_bytes(),
            (std::mem::size_of::<geometry::SupportRaster>() + 9 * 8) as u64
        );
        let mut other_acquisition = original.clone();
        other_acquisition.acquisition_ids = vec!["another-survey".into()];
        assert_ne!(
            original.ordering_digest,
            other_acquisition.with_ordering_digest().ordering_digest
        );
    }

    #[test]
    fn ground_policy_native_coverage_workers_keep_policy_after_global_changes() {
        use crate::engine::propagation;
        use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = RestorePropagation(propagation::settings());
        let fixture = native_profile_fixture_with_span(0.001);
        replace_fixture_with_roof_only(&fixture);
        write_class_tile(&fixture, 41);
        fixture
            .land_cover
            .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        // Real flat DEM, kept separate from the 20 m native LAS elevations.
        let terrain_root = fixture.scratch.path().join("coverage-terrain");
        std::fs::create_dir_all(terrain_root.join("glo30")).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(terrain_root.join(format!(
                "glo30/Copernicus_DSM_COG_10_{}{:02}_00_{}{:03}_00_DEM.tif",
                if fixture.source.lat >= 0.0 { 'N' } else { 'S' },
                (fixture.source.lat.floor() as i32).abs(),
                if fixture.source.lon >= 0.0 { 'E' } else { 'W' },
                (fixture.source.lon.floor() as i32).abs(),
            )))
            .unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0; 4])
            .unwrap();
        drop(encoder);
        let terrain = Arc::new(
            crate::engine::terrain::TerrainManager::with_config_prepared(
                Some(terrain_root),
                crate::engine::terrain::TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: false,
                    enable_glo30: true,
                    enable_legacy_skadi_fallback: false,
                    downloads_offline: true,
                    ..Default::default()
                },
            ),
        );
        assert_eq!(
            terrain
                .get_elevation_sample_blocking(fixture.source.lat, fixture.source.lon)
                .source,
            crate::engine::terrain::ElevationSource::Glo30
        );
        let mut source = fixture.source.clone();
        source.antenna_height_agl = 1.5;
        source.coverage_resolution_m = 10.0;
        for algorithm in [
            CoverageAlgorithm::VertexGrid,
            CoverageAlgorithm::RadialSweep,
        ] {
            let mut by_policy = Vec::new();
            for policy in GroundPolicy::ALL {
                let mut by_global = Vec::new();
                for global in GroundPolicy::ALL {
                    let mut captured = fixture.settings.clone();
                    captured.itm_dsm.ground_policy = policy;
                    captured.itm_dsm.land_cover_blobs = true;
                    captured.itm_dsm.link_corridors = false;
                    captured.itm_dsm.blob_max_range_m = 30.0;
                    captured.itm_dsm.surface_context_m = 25.0;
                    let plan = SurfacePlan::cached(
                        &[Site::new(&source)],
                        &[],
                        &fixture.land_cover,
                        &captured,
                        &fixture.cancel,
                    );
                    let context = plan.prepare(&fixture.cancel, false).unwrap();
                    assert!(!context.overlays_for_node(&Site::new(&source)).is_empty());
                    let (sender, receiver) = std::sync::mpsc::sync_channel(4);
                    let run = crate::coverage_run::CoverageRun {
                        shared_surface_context: Default::default(),
                        nodes: vec![source.clone()],
                        is_preview: false,
                        target_nodes: None,
                        policy: crate::coverage_run::CoverageRunPolicy::Recompute,
                        test_node: fixture.target.clone(),
                        mode: CoverageMode::TxCoverage,
                        merge_mode: CoverageMergeMode::MaxFadeMargin,
                        algorithm,
                        frequency_mhz: 915.0,
                        snr_threshold: -1000.0,
                        best_unit_threshold: -1000.0,
                        snr_good: 20.0,
                        snr_fair: 10.0,
                        snr_marginal: -1000.0,
                        smooth_coverage_colors: false,
                        hex_resolution_m: 10.0,
                        range_m: 30.0,
                        angular_resolution_deg: 30.0,
                        visible_bounds: None,
                        best_unit_palette: crate::coverage_run::BEST_UNIT_PALETTE.to_vec(),
                        land_cover_config: Default::default(),
                        propagation: captured.clone(),
                        ambient_noise: Default::default(),
                        terrain: terrain.clone(),
                        land_cover: fixture.land_cover.clone(),
                        cache: Arc::new(Mutex::new(
                            crate::engine::coverage_cache::CoverageCache::new(
                                fixture.scratch.path(),
                            ),
                        )),
                        gpu: None,
                        use_gpu_acceleration: false,
                        lidar_storage: Default::default(),
                        cancel_flag: Arc::new(AtomicU64::new(1)),
                        version: 1,
                        is_height_study: false,
                        study_budget: None,
                        on_budget_exceeded: None,
                        on_missing_terrain: None,
                    };
                    captured.itm_dsm.ground_policy = global;
                    propagation::configure(captured);
                    let worker =
                        std::thread::spawn(move || run.run(sender, crate::jobs::Wake::noop()));
                    let mut cells = Vec::new();
                    let mut finished = false;
                    let mut unavailable = false;
                    while let Ok(update) = receiver.recv_timeout(std::time::Duration::from_secs(30))
                    {
                        finished |= update.is_finished;
                        cells.extend(update.hexes.into_iter().map(|cell| {
                            unavailable |= cell.unavailable_offline;
                            let (lat, lon) = cell.center();
                            (lat.to_bits(), lon.to_bits(), cell.snr_db)
                        }));
                    }
                    worker.join().unwrap();
                    assert!(!unavailable, "synthetic DEM must cover every cell");
                    assert!(finished);
                    assert!(!cells.is_empty());
                    cells.sort_by_key(|cell| (cell.0, cell.1));
                    by_global.push(cells);
                }
                assert_eq!(
                    by_global[0], by_global[1],
                    "{algorithm:?} escaped captured {policy:?}"
                );
                by_policy.push(by_global.remove(0));
            }
            assert_ne!(
                by_policy[0], by_policy[1],
                "{algorithm:?} must exercise actual LiDAR policy"
            );
        }
        let stored_predictions = std::fs::read_dir(fixture.scratch.path().join("coverage"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension == "rcov")
            })
            .count();
        assert_eq!(
            stored_predictions, 4,
            "two policies and two algorithms need distinct prediction identities; globals do not"
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn cold_individual_preparation_builds_local_las_then_evaluates_warm_without_acquisition() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let NativeProfileFixture {
            scratch: _scratch,
            _root,
            _catalog,
            source,
            target,
            settings,
            land_cover,
            terrain,
            land_cover_config,
            cancel,
            plan,
            path,
            _surface,
            _offline,
        } = native_profile_fixture();
        let input = crate::link_eval::ProfileInput {
            source: source.clone(),
            target: target.clone(),
            frequency_mhz: 915.0,
            land_cover: land_cover_config.clone(),
            propagation: settings.clone(),
        };
        let mut job = crate::link_eval::ProfilePreparation::start(
            input.clone(),
            terrain.clone(),
            land_cover.clone(),
        );
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let first = loop {
            if let Some(result) = job.poll(&input) {
                break result.expect("cold async profile");
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cold preparation timed out"
            );
            std::thread::sleep(std::time::Duration::from_millis(2));
        };
        assert_eq!(first.surface_status.cache_misses, 1);
        let cold = plan.prepare(&cancel, false).unwrap();
        assert!(
            !cold.overlays().is_empty(),
            "the real local LAS preparation did not create a surface"
        );
        assert_eq!(
            first.terrain_profile,
            vec![100.0; 10],
            "DSM replaced authoritative DEM"
        );
        assert_eq!(first.clutter_profile, vec![6.0; 10]);
        std::fs::remove_file(&path).unwrap();
        let warm = plan.prepare(&cancel, true).unwrap();
        let second = crate::link_eval::evaluate_with_context(
            &source,
            &target,
            915.0,
            &terrain,
            &land_cover,
            &land_cover_config,
            &warm,
            &cancel,
        )
        .unwrap();
        assert_eq!(second.surface_status.cache_misses, 0);
        assert_eq!(first.clutter_profile, second.clutter_profile);
        assert_eq!(first.path_loss_db, second.path_loss_db);
        cancel.store(true, Ordering::Relaxed);
        assert!(plan.prepare(&cancel, true).is_none());
        assert!(
            crate::link_eval::evaluate_with_context(
                &source,
                &target,
                915.0,
                &terrain,
                &land_cover,
                &land_cover_config,
                &cold,
                &cancel
            )
            .is_none()
        );
        assert!(!_catalog.fixture_loaded_catalog());
    }

    fn remove_test_surface(key: &str) {
        let mut cache = SURFACES.lock().unwrap();
        if let Some(removed) = cache.entries.remove(key) {
            cache.bytes = cache.bytes.saturating_sub(removed.bytes);
        }
    }

    struct RestorePropagation(crate::engine::propagation::PropagationSettings);
    impl Drop for RestorePropagation {
        fn drop(&mut self) {
            crate::engine::propagation::configure(self.0.clone());
        }
    }

    struct RestoreOffline(crate::engine::download_tracker::DownloadControlState);
    impl Drop for RestoreOffline {
        fn drop(&mut self) {
            use crate::engine::download_tracker::{self, DownloadControlState};
            download_tracker::set_offline(self.0 == DownloadControlState::Offline);
            if self.0 == DownloadControlState::Paused {
                download_tracker::pause_all();
            }
        }
    }

    fn write_class_tile(fixture: &NativeProfileFixture, class: u8) {
        let lat = fixture.source.lat.floor() as i32;
        let lon = fixture.source.lon.floor() as i32;
        let filename = format!(
            "nlcd_{}{:02}_{}{:03}.tif",
            if lat >= 0 { 'n' } else { 's' },
            lat.abs(),
            if lon >= 0 { 'e' } else { 'w' },
            lon.abs()
        );
        let path = fixture.land_cover.cache_dir().join(filename);
        let mut file = std::fs::File::create(path).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(&mut file).unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(4, 4)
            .unwrap()
            .write_data(&[class; 16])
            .unwrap();
    }

    #[test]
    fn joint_source_reports_follow_native_fallback_once_without_supplied_evidence() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
            TestSurfaceStoreRestore,
        };
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _rasters = TestSurfaceStoreRestore::isolate();
        let fixture = native_profile_fixture();
        assert_eq!(
            crate::engine::download_tracker::control_state(),
            crate::engine::download_tracker::DownloadControlState::Offline
        );
        write_class_tile(&fixture, 41);
        let request = &fixture.plan.requests[0];
        let key = cache::catalog_key(request);
        let mut catalog = cache::load_catalog(&key).unwrap();
        let mut missing = catalog.acquisitions[0].clone();
        missing.id = "missing-western-survey".into();
        missing.year += 1;
        missing.ept_url = fixture
            .scratch
            .path()
            .join("missing.las")
            .to_string_lossy()
            .into_owned();
        missing.rings = vec![fixture_rectangle(&fixture.source, &fixture.target, true)];
        catalog.acquisitions.insert(0, missing);
        cache::store_catalog(&key, &catalog);
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let native = Arc::clone(&prepared.overlays()[0]);
        assert_eq!(native.preparation_report.failed_acquisitions(), 1);
        let bounds = crate::engine::terrain::RasterBounds {
            west: fixture.source.lon - 0.00001,
            east: fixture.target.lon + 0.00001,
            south: fixture.source.lat - 0.00001,
            north: fixture.source.lat + 0.00001,
        };
        let raster = LocalRaster {
            source: LocalRasterSource {
                sha256: "joint-source-height".into(),
                name: "joint-source-height".into(),
                original_path: PathBuf::new(),
                cached_path: PathBuf::new(),
                role: RasterRole::ObstructionHeight,
                bounds,
                width: 2,
                height: 2,
                vertical_units: "metres".into(),
                vertical_datum: "fixture".into(),
                vertical_offset_m: 0.0,
                enabled: true,
            },
            tile: Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![
                    3.0,
                    f32::NAN,
                    3.0,
                    f32::NAN,
                ]),
            }),
        };
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.local_surfaces = vec![LocalSurfacePair {
            dsm: raster.source.clone(),
            dtm: raster.source.clone(),
            enabled: true,
            derived: Some(raster.source.clone()),
        }];
        SURFACE_RASTERS.replace(vec![raster]).unwrap();
        let plan = SurfacePlan::new(
            &[],
            &[PlannedLink {
                a: Site::new(&fixture.source),
                b: Site::new(&fixture.target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &settings,
            &fixture.cancel,
        );
        let mut context = plan.prepare(&fixture.cancel, false).unwrap();
        let wrapper = context
            .overlays
            .iter()
            .find(|surface| !surface.local_surfaces.is_empty())
            .unwrap();
        assert!(Arc::ptr_eq(
            wrapper.public_fallback.as_ref().unwrap(),
            &native
        ));
        let mut wrapper = (**wrapper).clone();
        wrapper.frame =
            geometry::LocalFrame::centered(fixture.source.lat + 1.0, fixture.source.lon + 1.0);
        let wrapper = Arc::new(wrapper.with_ordering_digest());
        // A context may retain its native Arc only through a supplied wrapper.
        context.overlays = vec![Arc::clone(&wrapper)];
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        let status = context.status(from, to, 9);
        assert_eq!(
            status.failed_acquisitions, 1,
            "wrapped native provenance disappeared"
        );
        assert_eq!(status.source_reports.len(), 1);
        assert_eq!(status.source_reports[0].origin_lat, native.frame.origin_lat);
        assert_eq!(status.source_reports[0].origin_lon, native.frame.origin_lon);
        assert_eq!(
            status.source_reports[0].bearing_rad,
            native.frame.bearing_rad
        );
        assert_eq!(status.policy_usable_probes, 9);
        assert!(status.registered_raster_probes > 0 && status.registered_raster_probes < 9);
        assert_eq!(
            status.registered_raster_probes
                + status.observed_ground_probes
                + status.interpolated_ground_probes,
            9
        );
        assert_eq!(
            status.failed_source_probes, 0,
            "independent usable acquisition must remain valid"
        );
        let second = Arc::new((*wrapper).clone());
        context.overlays.extend([second, Arc::clone(&native)]);
        let shared = context.status(from, to, 9);
        assert_eq!(
            shared.failed_acquisitions, 1,
            "shared fallback counted more than once"
        );
        assert_eq!(shared.source_reports.len(), 1);
        let mut supplied_only = (*wrapper).clone();
        supplied_only.public_fallback = None;
        context.overlays = vec![Arc::new(supplied_only)];
        let supplied = context.status(from, from, 1);
        assert_eq!(supplied.registered_raster_probes, 1);
        assert_eq!(supplied.policy_usable_probes, 1);
        assert_eq!(supplied.catalog_incomplete_surfaces, 0);
        assert_eq!(
            supplied.failed_acquisitions + supplied.failed_nodes + supplied.failed_source_probes,
            0
        );
        assert_eq!(
            supplied.observed_ground_probes
                + supplied.interpolated_ground_probes
                + supplied.estimated_ground_probes
                + supplied.missing_ground_probes,
            0
        );
        assert!(supplied.source_reports.is_empty());
        assert_eq!(
            fixture.land_cover.download_attempts.load(Ordering::Relaxed),
            0
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn joint_diagnostics_select_engine_local_priority_and_provided_origin() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
            TestSurfaceStoreRestore,
        };
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _rasters = TestSurfaceStoreRestore::isolate();
        let _propagation = RestorePropagation(crate::engine::propagation::settings());
        let fixture = native_profile_fixture();
        write_class_tile(&fixture, 41);
        replace_fixture_with_roof_only(&fixture);
        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let bounds = crate::engine::terrain::RasterBounds {
            west: fixture.source.lon - 0.00001,
            east: fixture.target.lon + 0.00001,
            south: fixture.source.lat - 0.00001,
            north: fixture.source.lat + 0.00001,
        };
        let raster = |name: &str, role, height| LocalRaster {
            source: LocalRasterSource {
                sha256: name.into(),
                name: name.into(),
                original_path: PathBuf::new(),
                cached_path: PathBuf::new(),
                role,
                bounds,
                width: 2,
                height: 2,
                vertical_units: "metres".into(),
                vertical_datum: "fixture".into(),
                vertical_offset_m: 0.0,
                enabled: true,
            },
            tile: Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![height; 4]),
            }),
        };
        let ground = raster("joint-ground", RasterRole::SurfaceDtm, 100.0);
        let first = raster("joint-a", RasterRole::ObstructionHeight, 3.0);
        let second = raster("joint-b", RasterRole::ObstructionHeight, 9.0);
        let pair = |height: &LocalRaster| LocalSurfacePair {
            dsm: height.source.clone(),
            dtm: ground.source.clone(),
            enabled: true,
            derived: Some(height.source.clone()),
        };
        let a = pair(&first);
        let b = pair(&second);
        for policy in GroundPolicy::ALL {
            SURFACE_RASTERS
                .replace(vec![first.clone(), second.clone(), ground.clone()])
                .unwrap();
            let mut settings_a = fixture.settings.clone();
            settings_a.itm_dsm.local_surfaces = vec![a.clone(), b.clone()];
            settings_a.itm_dsm.ground_policy = policy;
            let mut settings_b = settings_a.clone();
            settings_b.itm_dsm.local_surfaces.reverse();
            // Prepared components avoid nesting the global guard held above.
            let engine = |settings| {
                crate::headless::engine::Engine::for_profile_tests(
                    fixture.scratch.path(),
                    fixture.terrain.clone(),
                    fixture.land_cover.clone(),
                    settings,
                    fixture.land_cover_config.clone(),
                )
            };
            let engine_a = engine(settings_a.clone());
            let engine_b = engine(settings_b.clone());
            engine_b.with_propagation(settings_b.clone(), || {});
            let query = |engine: &crate::headless::Engine| {
                crate::headless::query::point_report(
                    engine,
                    fixture.source.lat,
                    fixture.source.lon,
                    1.0,
                )
                .unwrap()
            };
            let report_a = query(&engine_a);
            assert_eq!(
                report_a.measured_obstruction_height_m,
                Some(3.0),
                "Engine A must not borrow Engine B's registered pair priority"
            );
            assert_eq!(report_a.surface_elevation_m, Some(103.0));
            assert_eq!(
                report_a.lidar_surface.unwrap().origin,
                SurfaceOrigin::SuppliedRaster
            );
            assert!(report_a.lidar_surface.unwrap().support.is_none());
            assert!(report_a.lidar_support.is_none());
            assert_eq!(query(&engine_b).measured_obstruction_height_m, Some(9.0));
            let _other_job = crate::engine::propagation::enter_settings_snapshot(settings_b);
            assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(3.0));
            crate::engine::propagation::configure(fixture.settings.clone());
            assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(3.0));

            // This is the same explicit, memory-only selector used by the map
            // Details at Point control, with app settings opposed to TLS.
            ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
            for _ in 0..4 {
                let sample = cached_surface_at_with_settings(
                    fixture.source.lat,
                    fixture.source.lon,
                    &settings_a,
                )
                .unwrap();
                assert_eq!(sample.obstruction_height_m, 3.0);
                assert_eq!(sample.origin, SurfaceOrigin::SuppliedRaster);
                assert!(
                    cached_support_at_with_settings(
                        fixture.source.lat,
                        fixture.source.lon,
                        &settings_a,
                    )
                    .is_none()
                );
            }
            assert_eq!(ORDERING_PAYLOAD_READS.with(|reads| reads.get()), 0);

            let plan = SurfacePlan::cached(
                &[],
                &[PlannedLink {
                    a: Site::new(&fixture.source),
                    b: Site::new(&fixture.target),
                    obstructable_spans: vec![(0.0, 1.0)],
                }],
                &fixture.land_cover,
                &settings_a,
                &fixture.cancel,
            );
            let frozen = plan.prepare(&fixture.cancel, false).unwrap();
            let point = (fixture.source.lat, fixture.source.lon);
            assert_eq!(
                sample_overlays_with_policy(frozen.overlays(), point.0, point.1, policy),
                SurfaceSample::Measured(3.0)
            );
            let status = frozen.status(point, point, 1);
            assert_eq!(status.registered_raster_probes, 1);
            assert_eq!(status.policy_usable_probes, 1);
            assert_eq!(
                status.observed_ground_probes
                    + status.interpolated_ground_probes
                    + status.estimated_ground_probes
                    + status.missing_ground_probes,
                0
            );
            assert_eq!(
                status.observed_surface_probes
                    + status.inferred_surface_probes
                    + status.missing_surface_probes,
                0
            );
            let frozen_revision = frozen.surface_revision();

            let mut missing_a = first.clone();
            missing_a.tile = Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![f32::NAN; 4]),
            });
            SURFACE_RASTERS.insert(missing_a).unwrap();
            assert_eq!(query(&engine_a).measured_obstruction_height_m, Some(9.0));
            let mut missing_b = second.clone();
            missing_b.tile = Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(vec![f32::NAN; 4]),
            });
            SURFACE_RASTERS.insert(missing_b).unwrap();
            let native = query(&engine_a);
            assert_eq!(
                native.lidar_surface.unwrap().origin,
                SurfaceOrigin::NativeLidar
            );
            assert_eq!(native.lidar_surface.unwrap().obstruction_height_m, 0.0);
            assert_eq!(
                native.lidar_support.unwrap().ground_method,
                geometry::GroundMethod::MinimumReturnObserved
            );
            assert_eq!(
                native.measured_obstruction_height_m,
                (policy == GroundPolicy::LegacyMinimumReturnV1).then_some(0.0)
            );
            let fresh = plan.prepare(&fixture.cancel, false).unwrap();
            let sample = sample_overlays_with_policy(fresh.overlays(), point.0, point.1, policy);
            assert_eq!(
                sample,
                if policy == GroundPolicy::ConservativeV1 {
                    SurfaceSample::MissingData
                } else {
                    SurfaceSample::Measured(0.0)
                }
            );
            assert_eq!(fresh.status(point, point, 1).registered_raster_probes, 0);
            assert_eq!(
                sample_overlays_with_policy(frozen.overlays(), point.0, point.1, policy),
                SurfaceSample::Measured(3.0)
            );
            assert_eq!(frozen.surface_revision(), frozen_revision);
            assert_ne!(fresh.surface_revision(), frozen_revision);
            assert!(!fixture._catalog.fixture_loaded_catalog());
        }
    }

    #[test]
    fn combined_registered_surveys_freeze_pixels_priority_fallback_and_cheap_hover() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, LocalSurfacePair, RasterRole, SURFACE_RASTERS,
            TestSurfaceStoreRestore,
        };
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _rasters = TestSurfaceStoreRestore::isolate();
        let _propagation = RestorePropagation(crate::engine::propagation::settings());
        let fixture = native_profile_fixture();
        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        let bounds = crate::engine::terrain::RasterBounds {
            west: fixture.source.lon - 0.00001,
            east: fixture.target.lon + 0.00001,
            south: fixture.source.lat - 0.00001,
            north: fixture.source.lat + 0.00001,
        };
        let raster = |name: &str, role, data: Vec<f32>| LocalRaster {
            source: LocalRasterSource {
                sha256: name.into(),
                name: name.into(),
                original_path: PathBuf::new(),
                cached_path: PathBuf::new(),
                role,
                bounds,
                width: 2,
                height: 2,
                vertical_units: "metres".into(),
                vertical_datum: "fixture".into(),
                vertical_offset_m: 0.0,
                enabled: true,
            },
            tile: Arc::new(crate::engine::terrain::TerrainTile {
                bounds,
                width: 2,
                height: 2,
                storage: crate::engine::terrain::TerrainStorage::Dense(data),
            }),
        };
        let ground = raster("ground", RasterRole::SurfaceDtm, vec![100.0; 4]);
        let first = raster(
            "first",
            RasterRole::ObstructionHeight,
            vec![3.0, f32::NAN, 3.0, f32::NAN],
        );
        let second = raster(
            "second",
            RasterRole::ObstructionHeight,
            vec![9.0, f32::NAN, 9.0, f32::NAN],
        );
        let pair = |height: &LocalRaster| LocalSurfacePair {
            dsm: height.source.clone(),
            dtm: ground.source.clone(),
            enabled: true,
            derived: Some(height.source.clone()),
        };
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.local_surfaces = vec![pair(&first), pair(&second)];
        SURFACE_RASTERS
            .replace(vec![first.clone(), second, ground])
            .unwrap();
        // Only the explicit settings contain local sources.
        crate::engine::propagation::configure(fixture.settings.clone());
        let plan = SurfacePlan::cached(
            &[],
            &[PlannedLink {
                a: Site::new(&fixture.source),
                b: Site::new(&fixture.target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &settings,
            &fixture.cancel,
        );
        let frozen = plan.prepare(&fixture.cancel, false).unwrap();
        assert_eq!(
            sample_overlays(frozen.overlays(), fixture.source.lat, fixture.source.lon),
            SurfaceSample::Measured(3.0)
        );
        assert_eq!(
            sample_overlays(frozen.overlays(), fixture.target.lat, fixture.target.lon),
            SurfaceSample::Measured(6.0),
            "registered NoData must keep cached native fallback"
        );
        let status = frozen.status(
            (fixture.source.lat, fixture.source.lon),
            (fixture.target.lat, fixture.target.lon),
            10,
        );
        assert_eq!(status.measured_probes, 10);
        assert_eq!(status.registered_raster_probes, 5);
        assert!(status.to_string().contains("supplied DSM/DTM"));
        let before_revision = frozen.surface_revision();
        let mut replaced = first;
        replaced.tile = Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 2,
            height: 2,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![99.0; 4]),
        });
        SURFACE_RASTERS.insert(replaced).unwrap();
        assert_eq!(
            sample_overlays(frozen.overlays(), fixture.source.lat, fixture.source.lon),
            SurfaceSample::Measured(3.0)
        );
        assert_eq!(frozen.surface_revision(), before_revision);
        let fresh = plan.prepare(&fixture.cancel, false).unwrap();
        assert_eq!(
            sample_overlays(fresh.overlays(), fixture.source.lat, fixture.source.lon),
            SurfaceSample::Measured(99.0)
        );
        assert_ne!(
            fresh.surface_revision(),
            before_revision,
            "same source ID with different decoded pixels must change identity"
        );
        crate::engine::propagation::configure(settings);
        ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
        for _ in 0..4 {
            assert_eq!(
                cached_surface_at(fixture.source.lat, fixture.source.lon)
                    .unwrap()
                    .obstruction_height_m,
                99.0
            );
        }
        ORDERING_PAYLOAD_READS.with(|reads| assert_eq!(reads.get(), 0, "hover hashed payloads"));
    }

    #[test]
    fn combined_configured_itm_profile_height_and_prefix_keep_captured_environment() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _restore = RestorePropagation(crate::engine::propagation::settings());
        let fixture = native_profile_fixture_with_span(0.005);
        write_class_tile(&fixture, 42);
        fixture
            .land_cover
            .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
        let mut captured = fixture.settings.clone();
        captured.itm.confidence_percent = 90.0;
        captured.itm.reliability_percent = 90.0;
        captured.itm.surface_refractivity_n = 340.0;
        let lcc = crate::engine::landcover::LandCoverConfig::default();
        let plan = SurfacePlan::cached(
            &[],
            &[PlannedLink {
                a: Site::new(&fixture.source),
                b: Site::new(&fixture.target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &captured,
            &fixture.cancel,
        );
        let context = plan.prepare(&fixture.cancel, true).unwrap();
        let evaluate = || {
            crate::link_eval::evaluate_with_context(
                &fixture.source,
                &fixture.target,
                915.0,
                &fixture.terrain,
                &fixture.land_cover,
                &lcc,
                &context,
                &fixture.cancel,
            )
            .unwrap()
        };
        crate::engine::propagation::configure(captured.clone());
        let expected = evaluate();
        let engine = crate::headless::engine::Engine::for_profile_tests(
            fixture.scratch.path(),
            fixture.terrain.clone(),
            fixture.land_cover.clone(),
            captured.clone(),
            lcc.clone(),
        );
        let expected_link = crate::headless::link::evaluate_link_cached(
            &engine,
            &fixture.source,
            &fixture.target,
            915.0,
            crate::headless::link::ReferenceLevel::Sensitivity,
            &Default::default(),
            &|| false,
        )
        .unwrap();
        let mesh = crate::graph::routing::MeshNetwork::new();
        let prefix = || {
            crate::app::actions::evaluate_link_along_path(
                &mesh,
                &fixture.terrain,
                &fixture.land_cover,
                &lcc,
                &fixture.source,
                &fixture.target,
                &captured,
            )
        };
        let expected_prefix = prefix();
        let pairs = vec![(4.0, 7.0); 32];
        let heights = || {
            crate::solve_height::batch_calculate_margins(
                &expected,
                &fixture.source,
                &fixture.target,
                &pairs,
                -105.0,
                &lcc,
            )
        };
        let expected_heights = heights();
        crate::engine::propagation::configure(
            crate::engine::propagation::PropagationSettings::default(),
        );
        let actual = evaluate();
        assert_eq!(actual.path_loss_db, expected.path_loss_db);
        assert_eq!(actual.landcover_loss_db, expected.landcover_loss_db);
        assert_eq!(actual.provenance.itm.as_ref(), Some(&captured.itm));
        assert_eq!(actual.propagation, captured);
        assert_eq!(heights(), expected_heights);
        assert_eq!(prefix(), expected_prefix);
        assert!(expected_prefix.iter().all(|(_, snr)| snr.is_finite()));
        let actual_link = engine.with_propagation(captured.clone(), || {
            crate::headless::link::evaluate_link_cached(
                &engine,
                &fixture.source,
                &fixture.target,
                915.0,
                crate::headless::link::ReferenceLevel::Sensitivity,
                &Default::default(),
                &|| false,
            )
            .unwrap()
        });
        assert_eq!(
            actual_link.forward.path_loss_db,
            expected_link.forward.path_loss_db
        );
        assert!(actual_link.prediction_method.contains("90"));
        assert!(!actual_link.surface_status.acquisition_requested);
        assert_eq!(
            crate::headless::link::evaluate_link_cached(
                &engine,
                &fixture.source,
                &fixture.target,
                915.0,
                crate::headless::link::ReferenceLevel::Sensitivity,
                &Default::default(),
                &|| true
            )
            .unwrap_err(),
            "link evaluation canceled"
        );
        let mut legacy = captured.clone();
        legacy.itm = Default::default();
        let legacy_context = SurfacePlan::cached(
            &[],
            &[PlannedLink {
                a: Site::new(&fixture.source),
                b: Site::new(&fixture.target),
                obstructable_spans: vec![(0.0, 1.0)],
            }],
            &fixture.land_cover,
            &legacy,
            &fixture.cancel,
        )
        .prepare(&fixture.cancel, false)
        .unwrap();
        let legacy_eval = crate::link_eval::evaluate_with_context(
            &fixture.source,
            &fixture.target,
            915.0,
            &fixture.terrain,
            &fixture.land_cover,
            &lcc,
            &legacy_context,
            &fixture.cancel,
        )
        .unwrap();
        assert!(
            (legacy_eval.path_loss_db - expected.path_loss_db).abs() > 0.01,
            "fixture must distinguish configured ITM from its legacy defaults"
        );
    }

    #[test]
    fn headless_cold_water_classes_match_warm_profile_and_keep_categorical_height() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let _restore = RestorePropagation(crate::engine::propagation::settings());
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.land_cover_blobs = true;
        crate::engine::propagation::configure(settings.clone());
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert_eq!(
            sample_overlays(prepared.overlays(), fixture.source.lat, fixture.source.lon),
            SurfaceSample::Measured(6.0)
        );
        write_class_tile(&fixture, 11);
        assert!(
            fixture
                .land_cover
                .loaded_tile_for_point(fixture.source.lat, fixture.source.lon)
                .is_none()
        );
        let engine = crate::headless::engine::Engine::for_profile_tests(
            fixture.scratch.path(),
            fixture.terrain.clone(),
            fixture.land_cover.clone(),
            settings,
            crate::engine::landcover::LandCoverConfig::default(),
        );
        let from = (fixture.source.lat, fixture.source.lon);
        let to = (fixture.target.lat, fixture.target.lon);
        // The Engine owns this profile's settings even if another job changes the process defaults.
        crate::engine::propagation::configure(crate::engine::propagation::PropagationSettings {
            model: crate::engine::propagation::PropagationModel::ItuRP1812,
            ..Default::default()
        });
        let cold = crate::headless::query::terrain_profile(&engine, from, to, Some(10)).unwrap();
        let warm = crate::headless::query::terrain_profile(&engine, from, to, Some(10)).unwrap();
        for (cold, warm) in cold.points.iter().zip(&warm.points) {
            assert_eq!(
                cold.class_code, 11,
                "cold profile sampled classes before preparation"
            );
            assert_eq!(cold.class_code, warm.class_code);
            assert_eq!(
                cold.clutter_m, 0.0,
                "water must retain its categorical height"
            );
            assert_eq!(cold.clutter_m, warm.clutter_m);
            assert_eq!(cold.ground_m, 100.0);
        }
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn along_path_worker_keeps_captured_settings_after_global_model_changes() {
        use crate::engine::propagation::{self, PropagationModel};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let _restore = RestorePropagation(propagation::settings());
        write_class_tile(&fixture, 42);
        fixture
            .land_cover
            .load_cached_tile_for_point(fixture.source.lat, fixture.source.lon);
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.antenna_height_agl = 1.5;
        target.antenna_height_agl = 1.5;
        target.lon = source.lon + 0.005;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        let land_cover_config = crate::engine::landcover::LandCoverConfig::default();
        let mut baselines = Vec::new();
        for (model, changed_model) in [
            (
                PropagationModel::ItmLongleyRice,
                PropagationModel::ItuRP1812,
            ),
            (
                PropagationModel::ItuRP1812,
                PropagationModel::ItmLongleyRice,
            ),
        ] {
            let mut captured = fixture.settings.clone();
            captured.model = model;
            let evaluate = || {
                crate::app::actions::evaluate_link_along_path(
                    &mesh,
                    &fixture.terrain,
                    &fixture.land_cover,
                    &land_cover_config,
                    &source,
                    &target,
                    &captured,
                )
            };
            propagation::configure(captured.clone());
            let expected = evaluate();
            assert!(expected.len() > 10);
            assert!(expected.iter().all(|(_, snr)| snr.is_finite()));
            let mut changed = captured.clone();
            changed.model = changed_model;
            propagation::configure(changed);
            assert_eq!(
                evaluate(),
                expected,
                "a displayed path escaped its captured model"
            );
            baselines.push(expected);
        }
        assert!(
            baselines[0]
                .iter()
                .zip(&baselines[1])
                .any(|(itm, p1812)| (itm.1 - p1812.1).abs() > 0.1)
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn along_path_cold_water_matches_warm_categorical_snr_with_cached_lidar() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.005);
        let _restore = RestorePropagation(crate::engine::propagation::settings());
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert_eq!(
            sample_overlays(prepared.overlays(), fixture.source.lat, fixture.source.lon),
            SurfaceSample::Measured(6.0)
        );
        write_class_tile(&fixture, 11);
        assert!(
            fixture
                .land_cover
                .loaded_tile_for_point(fixture.source.lat, fixture.source.lon)
                .is_none()
        );
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.land_cover_blobs = true;
        crate::engine::propagation::configure(settings.clone());
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.antenna_height_agl = 1.0;
        target.antenna_height_agl = 1.0;
        source.antenna_height_reference = crate::graph::models::HeightReference::Surface;
        target.antenna_height_reference = crate::graph::models::HeightReference::Surface;
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.frequency_mhz = 915.0;
        let land_cover_config = crate::engine::landcover::LandCoverConfig::default();
        let evaluate = |settings: &crate::engine::propagation::PropagationSettings| {
            crate::app::actions::evaluate_link_along_path(
                &mesh,
                &fixture.terrain,
                &fixture.land_cover,
                &land_cover_config,
                &source,
                &target,
                settings,
            )
        };
        let before = BUILDS.load(Ordering::Relaxed);
        let cold = evaluate(&settings);
        let warm = evaluate(&settings);
        assert!(cold.len() > 10);
        assert_eq!(
            fixture.land_cover.generate_class_profile(
                source.lat, source.lon, target.lat, target.lon, 10, None, 0
            ),
            vec![11; 10]
        );
        assert_eq!(
            cold, warm,
            "cold SNR prefixes used classes sampled before preparation"
        );
        settings.itm_dsm.link_corridors = false;
        settings.itm_dsm.land_cover_blobs = false;
        crate::engine::propagation::configure(settings.clone());
        assert_eq!(
            cold,
            evaluate(&settings),
            "water should keep categorical zero-height clutter"
        );
        assert_eq!(
            BUILDS.load(Ordering::Relaxed),
            before,
            "map SNR diagnostics must remain cache-only"
        );
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn signal_candidate_diagnostic_does_not_build_local_lidar() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let _restore = RestorePropagation(crate::engine::propagation::settings());
        crate::engine::propagation::configure(fixture.settings.clone());
        // Noise-floor evaluation has a real cached class tile and no enabled population sources.
        write_class_tile(&fixture, 11);
        let engine = crate::headless::engine::Engine::for_profile_tests(
            fixture.scratch.path(),
            fixture.terrain.clone(),
            fixture.land_cover.clone(),
            fixture.settings.clone(),
            fixture.land_cover_config.clone(),
        );
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: fixture.source.id,
            name: "Source".into(),
            lat: fixture.source.lat,
            lon: fixture.source.lon,
            ..Default::default()
        });
        let before = BUILDS.load(Ordering::Relaxed);
        let result = crate::headless::link::signal_at_point(
            &engine,
            &mesh,
            fixture.target.lat,
            fixture.target.lon,
            &fixture.target,
            &|| false,
        )
        .unwrap();
        assert_eq!(result.serving_nodes.len() + result.rejected_nodes.len(), 1);
        assert_eq!(
            BUILDS.load(Ordering::Relaxed),
            before,
            "candidate scoring acquired a local LAS surface"
        );
        assert!(
            fixture
                .plan
                .prepare(&fixture.cancel, false)
                .unwrap()
                .overlays()
                .is_empty()
        );
        let status = result
            .serving_nodes
            .first()
            .map(|node| &node.surface_status)
            .or_else(|| {
                result
                    .rejected_nodes
                    .first()
                    .and_then(|node| node.surface_status.as_ref())
            })
            .expect("evaluated candidates retain surface provenance even when they do not close");
        assert!(!status.acquisition_requested);
        assert_eq!(status.use_kind, SurfaceUse::Categorical);
        assert!(status.cache_misses > 0);
        let json = serde_json::to_value(&result).unwrap();
        assert!(json.to_string().contains("surface_status"));

        let calls = std::cell::Cell::new(0);
        let error = crate::headless::link::signal_at_point(
            &engine,
            &mesh,
            fixture.target.lat,
            fixture.target.lon,
            &fixture.target,
            &|| {
                calls.set(calls.get() + 1);
                calls.get() > 2
            },
        )
        .unwrap_err();
        assert!(error.contains("cancel"));
        assert_eq!(BUILDS.load(Ordering::Relaxed), before);

        fixture.plan.prepare(&fixture.cancel, true).unwrap();
        std::fs::remove_file(&fixture.path).unwrap();
        let warm = crate::headless::link::signal_at_point(
            &engine,
            &mesh,
            fixture.target.lat,
            fixture.target.lon,
            &fixture.target,
            &|| false,
        )
        .unwrap();
        let status = warm
            .serving_nodes
            .first()
            .map(|node| &node.surface_status)
            .or_else(|| {
                warm.rejected_nodes
                    .first()
                    .and_then(|node| node.surface_status.as_ref())
            })
            .unwrap();
        assert!(!status.acquisition_requested);
        assert_eq!(status.use_kind, SurfaceUse::Measured);
        assert_eq!(status.cache_misses, 0);
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    #[test]
    fn network_worker_uses_its_captured_model_and_reports_the_actual_method() {
        use crate::engine::propagation::{self, PropagationModel, PropagationSettings};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let _restore = RestorePropagation(propagation::settings());
        write_class_tile(&fixture, 11);
        for model in PropagationModel::ALL {
            let propagation = PropagationSettings {
                model,
                ..Default::default()
            };
            let mut source = fixture.source.clone();
            let mut target = fixture.target.clone();
            source.node_type = crate::graph::models::NodeType::Repeater;
            target.node_type = crate::graph::models::NodeType::Repeater;
            let run = crate::link_solve::LinkSolve {
                cache: None,
                nodes: vec![source.clone(), target.clone()],
                target: None,
                frequency_mhz: 915.0,
                snr_marginal_db: -1_000.0,
                ambient_noise: Default::default(),
                land_cover_config: fixture.land_cover_config.clone(),
                terrain: fixture.terrain.clone(),
                land_cover: fixture.land_cover.clone(),
                population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                    Some(fixture.scratch.path().join("population")),
                    Vec::new(),
                )),
                lidar_storage: Default::default(),
                population_data_revision: 0,
                propagation_status: "Frozen model regression".into(),
                propagation: propagation.clone(),
                cancel: None,
                saved_links: None,
            };
            propagation::configure(PropagationSettings {
                model: if model == PropagationModel::ItmLongleyRice {
                    PropagationModel::ItuRP1812
                } else {
                    PropagationModel::ItmLongleyRice
                },
                ..Default::default()
            });
            let distance = crate::engine::terrain::haversine_distance_m(
                source.lat, source.lon, target.lat, target.lon,
            );
            let expected = propagation::calculate_path_loss_with_settings(
                &propagation,
                915.0,
                source.antenna_height_agl,
                target.antenna_height_agl,
                distance / 9.0,
                &[100.0; 10],
            );
            let (sender, receiver) = std::sync::mpsc::channel();
            run.run(sender, crate::jobs::Wake::noop());
            let links: Vec<_> = receiver
                .try_iter()
                .flat_map(|message| match message {
                    crate::jobs::CalcMessage::PartialResult(links) => links,
                    _ => Vec::new(),
                })
                .collect();
            if model == PropagationModel::ItuRP1812Complete {
                assert!(
                    links.is_empty(),
                    "Complete P.1812 must reject this fixture's fallback-only terrain"
                );
                continue;
            }
            assert_eq!(links.len(), 2);
            for link in links {
                assert_eq!(link.path_loss_db, expected.path_loss_db);
                assert_eq!(link.provenance.method, model.profile_method());
            }
        }
        assert!(!fixture._catalog.fixture_loaded_catalog());
    }

    /// Quantises heights above ground into a raster of the given shape.
    ///
    /// Takes [`geometry::NODATA`] to mean "no LiDAR here", so the tests can go
    /// on expressing an unmeasured cell the way the build pipeline does.
    fn obstruction_raster(
        width: usize,
        height: usize,
        origin_x: f64,
        origin_y: f64,
        heights: &[f32],
    ) -> geometry::ObstructionRaster {
        geometry::ObstructionRaster {
            width,
            height,
            origin_x,
            origin_y,
            resolution_m: 1.0,
            levels: heights
                .iter()
                .map(|&height| {
                    if height == geometry::NODATA || !height.is_finite() {
                        geometry::OBSTRUCTION_NODATA
                    } else {
                        geometry::quantize_obstruction(height as f64)
                    }
                })
                .collect(),
        }
    }

    /// An overlay over one obstruction raster, with flat bare earth beneath it.
    fn overlay_of(obstruction: geometry::ObstructionRaster) -> PreparedOverlay {
        let ground = geometry::Raster {
            width: obstruction.width,
            height: obstruction.height,
            origin_x: obstruction.origin_x,
            origin_y: obstruction.origin_y,
            resolution_m: obstruction.resolution_m,
            values: vec![0.0; obstruction.width * obstruction.height],
        };
        let mut support = geometry::SupportRaster::try_new(
            obstruction.width,
            obstruction.height,
            obstruction.origin_x,
            obstruction.origin_y,
            obstruction.resolution_m,
        )
        .unwrap();
        for (cell, &level) in support.cells.iter_mut().zip(&obstruction.levels) {
            if level != geometry::OBSTRUCTION_NODATA {
                cell.observe_surface();
                cell.observe_ground(true);
            }
        }
        let mut support_summary = SupportSummary::default();
        support_summary.add_raster(&support, &obstruction);
        PreparedOverlay {
            local_surfaces: Vec::new(),
            source_order: Vec::new(),
            public_fallback: None,
            source_details: Vec::new(),
            ordering_digest: [0; 32],
            fingerprint: 0,
            remote_selection: None,
            disk_identity: None,
            frame: geometry::LocalFrame::centered(0.0, 0.0),
            bounds: GeoBounds::default(),
            dsm_source: None,
            catalog_source_id: None,
            catalog_revision: None,
            resolution_m: 1.0,
            coverage_ring: Vec::new(),
            coverage_rings: Vec::new(),
            density: Vec::new(),
            support: vec![support],
            support_summary,
            acquisition_ids: vec!["synthetic".into()],
            catalog_complete: true,
            catalog_footprint_fraction: Some(1.0),
            preparation_report: PreparationReport::default(),
            request_kind: None,
            attribution: CoverageAttribution::default(),
            obstruction: vec![obstruction],
            ground: vec![ground],
        }
        .with_ordering_digest()
    }

    pub(super) fn install_test_thin_link_overlay_inner(
        key: &str,
        scratch_dir: &Path,
        center_lat: f64,
        center_lon: f64,
        bearing_deg: f64,
        length_m: usize,
        width_m: usize,
    ) -> impl Drop + use<> {
        let frame = geometry::LocalFrame::aligned(center_lat, center_lon, bearing_deg.to_radians());
        let half_w = (width_m as f64 - 1.0) * 0.5;
        let half_l = (length_m as f64 - 1.0) * 0.5;
        let levels = vec![geometry::quantize_obstruction(12.0); width_m * length_m];
        let obs = geometry::ObstructionRaster {
            width: width_m,
            height: length_m,
            origin_x: -half_w,
            origin_y: half_l,
            resolution_m: 1.0,
            levels,
        };
        let g_res = 8.0;
        let g_w = (width_m as f64 / g_res).ceil().max(2.0) as usize + 1;
        let g_h = (length_m as f64 / g_res).ceil().max(2.0) as usize + 1;
        let ground = geometry::Raster {
            width: g_w,
            height: g_h,
            origin_x: -half_w - g_res,
            origin_y: half_l + g_res,
            resolution_m: g_res,
            values: vec![120.0_f32; g_w * g_h],
        };
        let (mut west, mut east, mut south, mut north) = (
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
        );
        let mut ring = Vec::with_capacity(5);
        for (lx, ly) in [
            (-half_w - 1.0, -half_l - 1.0),
            (half_w + 1.0, -half_l - 1.0),
            (half_w + 1.0, half_l + 1.0),
            (-half_w - 1.0, half_l + 1.0),
        ] {
            let (lat, lon) = frame.inverse(lx, ly);
            west = west.min(lon);
            east = east.max(lon);
            south = south.min(lat);
            north = north.max(lat);
            ring.push((lon, lat));
        }
        ring.push(ring[0]);

        let mut overlay = overlay_of(obs);
        overlay.ground = vec![ground];
        overlay.frame = frame;
        overlay.bounds = GeoBounds {
            west,
            south,
            east,
            north,
        };
        overlay.coverage_ring = ring;
        overlay.request_kind = Some(SurfaceRequestKind::Link);
        overlay.dsm_source = Some(DsmSource::Usgs3dep);
        let surface = Arc::new(overlay.with_ordering_digest());
        let cleanup = TestSurfaceCleanup(key.into());
        let directory = scratch_dir.join("surfaces");
        index_surface(key, &directory, &surface);
        SURFACES.lock().unwrap().insert(key.into(), surface);
        cleanup
    }

    #[test]
    fn hover_ordering_does_not_read_raster_payloads() {
        let a = grid_overlay(11, 11, vec![6.0; 121]);
        let b = grid_overlay(11, 11, vec![12.0; 121]);
        {
            let mut cache = SURFACES.lock().unwrap();
            cache.insert("hover-order-a".into(), a);
            cache.insert("hover-order-b".into(), b);
        }
        ORDERING_PAYLOAD_READS.with(|reads| reads.set(0));
        let first = cached_surface_at(0.0, 0.0).unwrap();
        let second = cached_surface_at(0.0, 0.0).unwrap();
        assert_eq!(first.obstruction_height_m, second.obstruction_height_m);
        let reads = ORDERING_PAYLOAD_READS.with(|reads| reads.get());
        remove_test_surface("hover-order-a");
        remove_test_surface("hover-order-b");
        assert_eq!(
            reads, 0,
            "hover walked raster payloads to break an ordering tie"
        );
    }

    #[test]
    fn raster_memory_fingerprint_reuse_does_not_scan_immutable_planes() {
        let original = grid_overlay(9, 9, vec![12.0; 81]);
        let first = original.cache_fingerprint();
        assert_eq!(first, original.compute_fingerprint());
        FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
        for _ in 0..100 {
            let reused = Arc::clone(&original);
            assert_eq!(reused.cache_fingerprint(), first);
            assert_eq!(reused.obstruction_height_m(0.0, 0.0), Some(12.0));
        }
        assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                let original = Arc::clone(&original);
                scope.spawn(move || {
                    FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));
                    for _ in 0..100 {
                        assert_eq!(original.cache_fingerprint(), first);
                    }
                    assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
                });
            }
        });
        for field in 0..2 {
            let mut changed = (*original).clone();
            if field == 0 {
                changed.obstruction[0].levels[0] += 1;
            } else {
                changed.ground[0].values[0] += 1.0;
            }
            let changed = changed.with_ordering_digest();
            assert_ne!(changed.cache_fingerprint(), first);
            assert_eq!(changed.cache_fingerprint(), changed.compute_fingerprint());
        }
        let mut changed = (*original).clone();
        changed.support[0].cells[0].clear_ground();
        let changed = changed.with_ordering_digest();
        assert_ne!(changed.cache_fingerprint(), first);
        assert_eq!(
            grid_overlay(9, 9, vec![12.0; 81]).cache_fingerprint(),
            first
        );
    }

    /// A square raster centered on the local frame origin, so offsets in meters
    /// map onto cells directly. Values are heights above ground.
    pub(super) fn grid_overlay(
        width: usize,
        height: usize,
        heights: Vec<f32>,
    ) -> Arc<PreparedOverlay> {
        let half_w = (width / 2) as f64;
        let half_h = (height / 2) as f64;
        Arc::new(overlay_of(obstruction_raster(
            width, height, -half_w, half_h, &heights,
        )))
    }

    #[test]
    fn a_terminal_beside_a_tree_is_not_treated_as_being_under_it() {
        // Open ground with one 30 m conifer two cells from the terminal, which
        // is exactly the situation the exact-cell maximum used to mishandle.
        let (w, h) = (21, 21);
        let mut values = vec![0.0_f32; w * h];
        values[10 * w + 12] = 30.0;
        values[10 * w + 13] = 30.0;
        let overlay = grid_overlay(w, h, values);

        let representative = terminal_surface_height(std::slice::from_ref(&overlay), 0.0, 0.0)
            .expect("the terminal is inside the surface");
        assert_eq!(
            representative, 0.0,
            "a terminal in the open beside a tree must not inherit the tree's height"
        );

        // The tree is still there for anything that asks about its own cell —
        // interior profile points keep taking the local maximum, so it can
        // still obstruct a path that runs through it.
        assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(0.0));
        let two_cells_east = (2.0 / (111_320.0 * 0.0_f64.to_radians().cos())).abs();
        assert_eq!(
            overlay.obstruction_height_m(0.0, two_cells_east),
            Some(30.0)
        );
    }

    #[test]
    fn a_terminal_genuinely_under_canopy_still_reports_the_canopy() {
        // Uniform 25 m canopy: there is no gap to find, so the low percentile
        // has to report the canopy rather than inventing a clearing.
        let (w, h) = (21, 21);
        let overlay = grid_overlay(w, h, vec![25.0; w * h]);
        let reported = terminal_surface_height(&[overlay], 0.0, 0.0).expect("inside the surface");
        assert_near(reported, 25.0);
    }

    #[test]
    fn terminal_sampling_is_steady_between_neighbouring_points() {
        // Alternating open ground and 30 m trees on a two-meter pitch: the
        // pattern that made adjacent coverage hexes swing between full signal
        // and none.
        let (w, h) = (41, 41);
        let mut values = vec![0.0_f32; w * h];
        for row in 0..h {
            for col in 0..w {
                if col % 2 == 0 && row % 2 == 0 {
                    values[row * w + col] = 30.0;
                }
            }
        }
        let overlay = grid_overlay(w, h, values);
        let lon_per_m = 1.0 / (111_320.0 * 0.0_f64.to_radians().cos());

        let heights: Vec<f64> = (0..6)
            .filter_map(|step| {
                terminal_surface_height(
                    std::slice::from_ref(&overlay),
                    0.0,
                    step as f64 * lon_per_m,
                )
            })
            .collect();
        assert_eq!(heights.len(), 6);
        let spread = heights.iter().cloned().fold(f64::MIN, f64::max)
            - heights.iter().cloned().fold(f64::MAX, f64::min);
        assert!(
            spread < 1.0,
            "neighbouring terminals varied by {spread} m: {heights:?}"
        );
    }

    #[test]
    fn a_terminal_outside_every_surface_keeps_categorical_clutter() {
        let overlay = grid_overlay(5, 5, vec![geometry::NODATA; 25]);
        assert_eq!(terminal_surface_height(&[overlay], 0.0, 0.0), None);
    }

    #[test]
    fn a_surface_reports_height_above_ground_not_elevation() {
        // The store holds the difference, so what comes back is a height above
        // ground even though the ground it was measured from was at 100 m. The
        // subtraction itself now happens once at build time; see
        // `a_pair_is_stored_as_the_height_between_its_two_surfaces`.
        let overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[12.0]));
        assert_eq!(overlay.obstruction_height_m(0.0, 0.0), Some(12.0));
        // And absolute elevation is still answerable, rebuilt from the ground
        // raster beneath it.
        assert_eq!(overlay.dsm_elevation_m(0.0, 0.0), Some(12.0));
    }

    #[test]
    fn missing_lidar_keeps_categorical_clutter() {
        let overlay = Arc::new(overlay_of(obstruction_raster(
            1,
            1,
            0.0,
            0.0,
            &[geometry::NODATA],
        )));
        assert_eq!(
            compose_clutter_profile(&[15.0], &[41], (0.0, 0.0), (0.0, 0.0), &[overlay]),
            vec![15.0]
        );
    }

    #[test]
    fn missing_samples_inside_an_interval_keep_categorical_clutter() {
        // Half of this interval is measured open ground and half has no LiDAR.
        // Omitting the missing half from the percentile would incorrectly turn
        // the entire interval into measured open ground.
        let mut values = vec![0.0_f32; 61];
        values
            .iter_mut()
            .skip(31)
            .for_each(|value| *value = geometry::NODATA);
        let (overlay, span_lon) = transect(values);
        let composed = compose_clutter_profile(
            &[15.0; 3],
            &[41; 3],
            (0.0, 0.0),
            (0.0, span_lon),
            &[overlay],
        );
        assert_eq!(composed[1], 15.0);
    }

    #[test]
    fn hybrid_coverage_is_labelled_explicitly() {
        assert_eq!(
            hybrid_coverage_label(0.55),
            "catalog footprints cover approximately 55% of request probes; 45% outside catalog footprints"
        );
        assert_eq!(
            hybrid_coverage_label(1.0),
            "catalog footprints cover approximately 100% of request probes"
        );
    }

    /// Builds a 61 m transect so each interior interval gets ~30 real samples,
    /// which is what a 30 m ITM step over a 1 m raster actually looks like.
    fn transect(heights: Vec<f32>) -> (Arc<PreparedOverlay>, f64) {
        let cells = heights.len();
        let overlay = Arc::new(overlay_of(obstruction_raster(cells, 1, 0.0, 0.0, &heights)));
        let span_lon = ((cells - 1) as f64 / 6_371_008.8_f64).to_degrees();
        (overlay, span_lon)
    }

    /// Heights survive storage to within one quantisation step.
    fn assert_near(actual: f64, expected: f64) {
        assert!(
            (actual - expected).abs() <= geometry::OBSTRUCTION_STEP_M,
            "expected about {expected} m, got {actual} m"
        );
    }

    #[test]
    fn a_sustained_obstruction_still_reaches_the_profile() {
        // A continuous wall across the whole interval is exactly what a path
        // model should see as terrain, and it must survive the summary intact.
        let (overlay, span_lon) = transect(vec![20.0; 61]);
        let composed =
            compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
        assert_near(composed[1], 20.0);
    }

    #[test]
    fn one_tree_overhanging_the_line_does_not_become_a_ridge() {
        // A single tall return inside an otherwise open interval. Treating it
        // as the interval's terrain height is what turned scattered conifers
        // into a continuous wall and cost a measured transect 26 dB.
        let mut values = vec![0.0_f32; 61];
        values[30] = 30.0;
        let (overlay, span_lon) = transect(values);
        let composed =
            compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
        assert!(
            composed[1] < 5.0,
            "a lone 30 m return set the interval to {} m",
            composed[1]
        );
    }

    #[test]
    fn an_obstruction_over_most_of_the_interval_is_still_represented() {
        // Two thirds of the interval blocked: high enough above the percentile
        // that it must come through close to full height, unlike a lone spike.
        let mut values = vec![0.0_f32; 61];
        for value in values.iter_mut().take(41) {
            *value = 25.0;
        }
        let (overlay, span_lon) = transect(values);
        let composed =
            compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
        assert!(
            composed[1] > 20.0,
            "a mostly-blocked interval reported only {} m",
            composed[1]
        );
    }

    #[test]
    fn terminals_stay_samples_of_their_own_location() {
        // A terminal takes the surface at its own point rather than the
        // interval summary its neighbours get. Both ends therefore read the
        // uniform canopy back, to within the stored quantisation.
        let (overlay, span_lon) = transect(vec![7.0; 61]);
        let composed =
            compose_clutter_profile(&[0.0; 3], &[24; 3], (0.0, 0.0), (0.0, span_lon), &[overlay]);
        assert_near(composed[0], 7.0);
        assert_near(composed[2], 7.0);
        assert_eq!(composed[0], composed[2], "both terminals sample alike");
    }

    /// Flat ground at 100 m with a uniform clutter layer, NLCD 23 throughout.
    fn foliage(clutter_m: f64, tx_agl: f64, rx_agl: f64, points: usize, span_m: f64) -> f64 {
        let terrain = vec![100.0; points];
        let clutter = vec![clutter_m; points];
        let classes = vec![23_u8; points];
        foliage_loss_db(
            &terrain,
            &clutter,
            &classes,
            CanopyDensity::UNMEASURED,
            tx_agl,
            rx_agl,
            span_m / (points - 1) as f64,
            &crate::engine::landcover::LandCoverConfig::default(),
        )
    }

    /// [`foliage`] with a measured canopy density supplied for every step.
    fn foliage_at_density(clutter_m: f64, density: u8, tx_agl: f64, rx_agl: f64) -> f64 {
        let points = 21usize;
        let terrain = vec![100.0; points];
        let clutter = vec![clutter_m; points];
        let classes = vec![23_u8; points];
        let measured = vec![density; points];
        let measured = CanopyDensity::new(&measured);
        foliage_loss_db(
            &terrain,
            &clutter,
            &classes,
            measured,
            tx_agl,
            rx_agl,
            600.0 / (points - 1) as f64,
            &crate::engine::landcover::LandCoverConfig::default(),
        )
    }

    #[test]
    fn uncalibrated_return_density_does_not_change_attenuation() {
        // Return counts are acquisition-dependent and one pulse may contribute
        // several non-ground returns. Until pulse-aware density is available,
        // the stored diagnostic ratio must not change RF attenuation.
        let sparse = foliage_at_density(20.0, 5, 2.0, 2.0);
        let dense = foliage_at_density(20.0, 90, 2.0, 2.0);
        let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);

        assert_eq!(sparse, categorical);
        assert_eq!(dense, categorical);
    }

    #[test]
    fn raster_memory_diagnostic_profile_survives_rf_density_elision() {
        let (overlay, longitude) = transect(vec![20.0; 5]);
        let mut overlay = (*overlay).clone();
        overlay.density = vec![geometry::DensityRaster {
            width: 5,
            height: 1,
            origin_x: 0.0,
            origin_y: 0.0,
            resolution_m: 1.0,
            percent: vec![0, 25, 50, 75, 100],
        }];
        let overlays = [Arc::new(overlay.with_ordering_digest())];
        let profile = compose_clutter_density(&[20.0; 3], (0.0, 0.0), (0.0, longitude), &overlays);
        assert_eq!(profile, [0, 75, 100]);
        for class in [11, 12, 23, 41, 42, 43, 90, 95] {
            let classes = [class; 3];
            let categorical = if class == 11 || class == 12 {
                [0.0; 3]
            } else {
                [20.0; 3]
            };
            let heights = compose_clutter_profile(
                &categorical,
                &classes,
                (0.0, 0.0),
                (0.0, longitude),
                &overlays,
            );
            // The existing 0.6 m quantizer stores 20 m as 19.8 m.
            assert_eq!(
                heights,
                if class == 11 || class == 12 {
                    [0.0; 3]
                } else {
                    [19.8; 3]
                }
            );
            // Ground- and Surface-referenced terminal heights have already
            // become DEM AGL values at this unchanged RF boundary.
            for (tx, rx) in [(2.0, 2.0), (22.0, 2.0), (2.0, 22.0), (22.0, 22.0)] {
                let loss = |density| {
                    foliage_loss_db(
                        &[100.0; 3],
                        &heights,
                        &classes,
                        density,
                        tx,
                        rx,
                        2.0,
                        &crate::engine::landcover::LandCoverConfig::default(),
                    )
                };
                assert_eq!(
                    loss(CanopyDensity::new(&profile)),
                    loss(CanopyDensity::UNMEASURED)
                );
            }
        }
    }

    #[test]
    fn zero_return_density_does_not_erase_categorical_clutter() {
        let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);
        assert!(categorical > 0.0, "the class alone charges");
        assert_eq!(foliage_at_density(20.0, 0, 2.0, 2.0), categorical);
    }

    #[test]
    fn an_absent_measurement_leaves_the_categorical_answer_exactly_as_it_was() {
        // The fallback has to be bit-identical, or enabling density would move
        // every result on ground no LiDAR has ever covered.
        let categorical = foliage(20.0, 2.0, 2.0, 21, 600.0);
        assert_eq!(
            foliage_at_density(20.0, geometry::DENSITY_NODATA, 2.0, 2.0),
            categorical
        );

        let points = 21usize;
        let short = foliage_loss_db(
            &vec![100.0; points],
            &vec![20.0; points],
            &vec![23_u8; points],
            // Shorter than the profile: every step past its end falls back too.
            CanopyDensity::new(&[geometry::DENSITY_NODATA, geometry::DENSITY_NODATA]),
            2.0,
            2.0,
            600.0 / (points - 1) as f64,
            &crate::engine::landcover::LandCoverConfig::default(),
        );
        assert_eq!(short, categorical);
    }

    #[test]
    fn a_ray_clear_of_the_canopy_pays_nothing() {
        // Both antennas well above a 10 m canopy: the ray never enters it.
        assert_eq!(foliage(10.0, 25.0, 25.0, 21, 600.0), 0.0);
        // No clutter at all is the same answer.
        assert_eq!(foliage(0.0, 6.0, 6.0, 21, 600.0), 0.0);
    }

    #[test]
    fn a_ray_buried_in_canopy_pays_but_is_bounded() {
        // Both ends under a 25 m canopy: the ray is inside it the whole way.
        let loss = foliage(25.0, 8.0, 8.0, 21, 600.0);
        assert!(loss > 15.0, "600 m through canopy cost only {loss:.1} dB");
        assert!(
            loss <= MAX_PATH_FOLIAGE_DB,
            "{loss:.1} dB exceeded the ceiling"
        );

        // Ten times the path cannot cost ten times the loss.
        let longer = foliage(25.0, 8.0, 8.0, 201, 6000.0);
        assert!(longer <= MAX_PATH_FOLIAGE_DB);
        assert!(longer >= loss);
    }

    #[test]
    fn raising_one_antenna_lifts_the_ray_out_and_cuts_the_loss() {
        // The geometry that used to be impossible: clearing clutter by getting
        // above it must actually pay off.
        let buried = foliage(25.0, 8.0, 8.0, 21, 600.0);
        let half_clear = foliage(25.0, 40.0, 8.0, 21, 600.0);
        let clear = foliage(25.0, 40.0, 40.0, 21, 600.0);
        assert!(
            half_clear < buried,
            "raising one end ({half_clear:.1} dB) did not beat both buried ({buried:.1} dB)"
        );
        assert_eq!(clear, 0.0);
    }

    #[test]
    fn a_class_with_no_attenuation_is_free_to_cross() {
        // Open water carries no clutter attenuation whatever its height.
        let terrain = vec![100.0; 21];
        let clutter = vec![20.0; 21];
        let classes = vec![11_u8; 21];
        assert_eq!(
            foliage_loss_db(
                &terrain,
                &clutter,
                &classes,
                CanopyDensity::UNMEASURED,
                2.0,
                2.0,
                30.0,
                &crate::engine::landcover::LandCoverConfig::default(),
            ),
            0.0
        );
    }

    #[test]
    fn a_measured_transect_lands_where_a_working_link_should() {
        // The transect that exposed the problem, with this link's antennas.
        // Clutter as opaque terrain put ITM at 148.4 dB against a free-space
        // 87.2; the traversal term has to be a small fraction of that 61 dB.
        const CLUTTER: [f64; 21] = [
            0.1, 28.9, 29.4, 29.4, 19.8, 19.8, 6.6, 22.7, 22.7, 15.4, 18.3, 24.1, 24.1, 14.4, 6.8,
            6.6, 18.6, 18.6, 3.4, 7.7, 7.6,
        ];
        let terrain = vec![120.0; 21];
        let classes = vec![23_u8; 21];
        let loss = foliage_loss_db(
            &terrain,
            &CLUTTER,
            &classes,
            CanopyDensity::UNMEASURED,
            10.0,
            8.0,
            30.0,
            &crate::engine::landcover::LandCoverConfig::default(),
        );
        assert!(
            loss < MAX_PATH_FOLIAGE_DB,
            "{loss:.1} dB reached the ceiling on a 600 m suburban link"
        );
        assert!(
            loss > 0.0,
            "a link under scattered 25 m conifers should not be free"
        );
    }

    /// Total loss for a 600 m link over flat ground under a uniform canopy.
    fn link_under_canopy(clutter_m: f64, class: u8, tx_agl: f64, rx_agl: f64) -> f64 {
        let (freq, dist, points) = (911.0_f64, 600.0_f64, 21usize);
        let step = dist / (points - 1) as f64;
        let ground = vec![120.0_f64; points];
        let clutter = vec![clutter_m; points];
        let classes = vec![class; points];
        let config = crate::engine::landcover::LandCoverConfig::default();
        let bare =
            crate::engine::itm::ffi::calculate_path_loss(freq, tx_agl, rx_agl, step, &ground)
                .path_loss_db;
        bare + clutter_excess_db(
            bare,
            &ground,
            &clutter,
            &classes,
            CanopyDensity::UNMEASURED,
            tx_agl,
            rx_agl,
            step,
            freq,
            &config,
        )
    }

    #[test]
    fn getting_above_a_tall_canopy_is_worth_a_great_deal() {
        // Sixty meters of continuous Douglas fir, which is ordinary in western
        // Washington. Clearing it has to be decisively better than sitting
        // under it, or the model gives no reason to build a mast.
        let above = link_under_canopy(61.0, 42, 70.0, 70.0);
        let masts = link_under_canopy(61.0, 42, 10.0, 8.0);
        let handhelds = link_under_canopy(61.0, 42, 2.0, 2.0);

        assert!(
            above < masts - 15.0,
            "clearing the canopy saved only {:.1} dB",
            masts - above
        );
        assert!(
            masts < handhelds,
            "masts ({masts:.1} dB) did not beat handhelds ({handhelds:.1} dB)"
        );
        // Above the canopy there is nothing left to cross.
        let bare = link_under_canopy(0.0, 42, 70.0, 70.0);
        assert!((above - bare).abs() < 0.01);
    }

    #[test]
    fn continuous_tall_canopy_costs_real_but_bounded_loss() {
        // Under sixty meters of fir a link must pay — but a bounded amount,
        // because past a few tens of dB the signal arriving has come over the
        // canopy rather than through it. Both routes are modeled, so neither
        // an unbounded penalty nor a free pass is possible.
        let clear = link_under_canopy(0.0, 42, 10.0, 8.0);
        let under = link_under_canopy(61.0, 42, 10.0, 8.0);
        let excess = under - clear;
        assert!(excess > 10.0, "continuous fir cost only {excess:.1} dB");
        assert!(
            excess < MAX_PATH_FOLIAGE_DB + 2.0 * MAX_TERMINAL_IMMERSION_DB,
            "continuous fir cost {excess:.1} dB, beyond both ceilings"
        );
    }

    /// Monotonicity for the whole link, across five depths. The depth response
    /// here is driven by `foliage_loss_db`, so this also covers the two-depth
    /// check that `foliage` used to duplicate at the inner layer.
    #[test]
    fn deeper_canopy_is_never_cheaper_than_shallow_canopy() {
        let mut previous = 0.0;
        for depth in [0.0, 5.0, 15.0, 30.0, 61.0] {
            let loss = link_under_canopy(depth, 42, 10.0, 8.0);
            assert!(
                loss >= previous - 0.01,
                "{depth} m canopy ({loss:.1} dB) undercut the shallower one ({previous:.1} dB)"
            );
            previous = loss;
        }
    }

    #[test]
    fn scattered_suburban_conifers_do_not_behave_like_a_ridge() {
        // The measured transect, against the same terrain with no clutter.
        // Treating it as terrain cost 61 dB; as a medium it must cost far less,
        // because the ray goes between the trees rather than over all of them.
        const CLUTTER: [f64; 21] = [
            0.1, 28.9, 29.4, 29.4, 19.8, 19.8, 6.6, 22.7, 22.7, 15.4, 18.3, 24.1, 24.1, 14.4, 6.8,
            6.6, 18.6, 18.6, 3.4, 7.7, 7.6,
        ];
        let (freq, step) = (911.0_f64, 30.0_f64);
        let ground = vec![120.0_f64; 21];
        let classes = vec![23_u8; 21];
        let config = crate::engine::landcover::LandCoverConfig::default();
        let bare = crate::engine::itm::ffi::calculate_path_loss(freq, 10.0, 8.0, step, &ground)
            .path_loss_db;
        let excess = clutter_excess_db(
            bare,
            &ground,
            &CLUTTER,
            &classes,
            CanopyDensity::UNMEASURED,
            10.0,
            8.0,
            step,
            freq,
            &config,
        );
        assert!(
            excess < 35.0,
            "scattered conifers still cost {excess:.1} dB over bare earth"
        );
        assert!(excess > 0.0, "they are not free either");
    }

    #[test]
    fn two_routes_combine_as_powers() {
        // Equal routes arrive 3 dB stronger than either alone.
        assert!((combine_paths_db(100.0, 100.0) - 96.99).abs() < 0.01);
        // A route 10 dB weaker barely contributes, and never makes it worse.
        assert!((combine_paths_db(100.0, 110.0) - 99.59).abs() < 0.01);
        assert!(combine_paths_db(100.0, 200.0) <= 100.0);
        assert!(combine_paths_db(100.0, 200.0) > 99.9);
        // Order cannot matter.
        assert_eq!(combine_paths_db(90.0, 120.0), combine_paths_db(120.0, 90.0));
    }

    #[test]
    fn climbing_out_of_clutter_is_charged_only_while_below_it() {
        let config = crate::engine::landcover::LandCoverConfig::default();
        // Clear of the canopy: nothing to climb.
        assert_eq!(terminal_immersion_db(30.0, 25.0, 42, &config), 0.0);
        assert_eq!(terminal_immersion_db(10.0, 0.0, 42, &config), 0.0);
        // Buried, and deeper costs more, up to the ceiling.
        let shallow = terminal_immersion_db(10.0, 15.0, 42, &config);
        let deep = terminal_immersion_db(2.0, 61.0, 42, &config);
        assert!(shallow > 0.0 && deep > shallow);
        assert!(deep < MAX_TERMINAL_IMMERSION_DB);
    }

    #[test]
    fn an_interval_with_no_measured_surface_keeps_its_categorical_height() {
        assert_eq!(interval_obstruction_height(Vec::new()), None);
        assert_eq!(interval_obstruction_height(vec![4.0]), Some(4.0));
    }

    #[test]
    fn percentile_selection_matches_full_sort_exactly() {
        let cases: &[Vec<f64>] = &[
            vec![],
            vec![42.0],
            vec![1.0, 2.0],
            vec![2.0, 1.0],
            vec![5.0, 1.0, 4.0, 2.0, 3.0],
            vec![-0.0, 0.0, -1.0, 1.0, 0.0],
            vec![10.0, 10.0, 10.0, 10.0],
            vec![f64::NEG_INFINITY, -100.0, 0.0, 100.0, f64::INFINITY],
            (0..100).map(|i| ((i * 37) % 100) as f64).collect(),
        ];
        for case in cases {
            let mut sorted = case.clone();
            sorted.sort_by(f64::total_cmp);
            let expected_interval = if sorted.is_empty() {
                None
            } else {
                let rank =
                    ((sorted.len() - 1) as f64 * PROFILE_OBSTRUCTION_PERCENTILE).round() as usize;
                sorted.get(rank).copied()
            };
            let mut test_case = case.clone();
            assert_eq!(
                interval_obstruction_height_slice(&mut test_case),
                expected_interval
            );
            assert_eq!(interval_obstruction_height(case.clone()), expected_interval);

            let expected_terminal = if sorted.is_empty() {
                None
            } else {
                let rank = ((sorted.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
                sorted.get(rank).copied()
            };
            if !sorted.is_empty() {
                let rank = ((case.len() - 1) as f64 * TERMINAL_PERCENTILE).round() as usize;
                let mut mut_case = case.clone();
                let (_, &mut val, _) = mut_case.select_nth_unstable_by(rank, f64::total_cmp);
                assert_eq!(Some(val), expected_terminal);
            }
        }
    }

    #[test]
    fn water_keeps_categorical_height_while_developed_land_uses_dsm() {
        assert_eq!(class_aware_surface_height(11, 18.0, 0.0), 0.0);
        assert_eq!(class_aware_surface_height(24, 18.0, 20.0), 18.0);
    }

    #[test]
    fn settings_default_to_legacy_itm_behavior() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        assert!(!settings.enabled());
        assert_eq!(settings.blob_max_range_m, 1_000.0);
        assert_eq!(settings.link_half_width_m, 3.0);
        assert_eq!(settings.surface_context_m, 250.0);
    }

    #[test]
    fn a_path_far_above_the_ground_needs_no_point_cloud_between_its_ends() {
        // 20 km between two 600 m masts over flat ground: nothing a surface can
        // represent comes within reach of the path anywhere but its ends.
        let ground = vec![0.0; 64];
        let spans = obstructable_corridor_spans(&CorridorClearance {
            bare_profile: &ground,
            classes: &[],
            distance_m: 20_000.0,
            freq_mhz: 915.0,
            a_height_agl_m: 600.0,
            b_height_agl_m: 600.0,
        });
        // The terminals are always kept, and nothing in between.
        assert_eq!(spans.len(), 2, "expected only the two ends: {spans:?}");
        assert!(spans[0].0 == 0.0 && spans[0].1 < 0.1, "{spans:?}");
        assert!(spans[1].1 == 1.0 && spans[1].0 > 0.9, "{spans:?}");
    }

    #[test]
    fn a_path_close_to_the_ground_still_asks_for_all_of_it() {
        let ground = vec![0.0; 64];
        let spans = obstructable_corridor_spans(&CorridorClearance {
            bare_profile: &ground,
            classes: &[],
            distance_m: 8_000.0,
            freq_mhz: 915.0,
            a_height_agl_m: 20.0,
            b_height_agl_m: 20.0,
        });
        assert_eq!(spans, vec![(0.0, 1.0)]);
    }

    /// A hill under an otherwise high path pulls back only the ground beneath
    /// it — that is the whole saving, so it has to be a *span*, not the corridor.
    #[test]
    fn a_ridge_under_a_high_path_pulls_back_only_its_own_ground() {
        let mut ground = vec![0.0; 101];
        for (index, sample) in ground.iter_mut().enumerate() {
            if (48..=52).contains(&index) {
                *sample = 560.0;
            }
        }
        let spans = obstructable_corridor_spans(&CorridorClearance {
            bare_profile: &ground,
            classes: &[],
            distance_m: 20_000.0,
            freq_mhz: 915.0,
            a_height_agl_m: 600.0,
            b_height_agl_m: 600.0,
        });
        assert_eq!(spans.len(), 3, "expected two ends and the ridge: {spans:?}");
        let ridge = spans[1];
        assert!(ridge.0 < 0.48 && ridge.1 > 0.52, "ridge span {ridge:?}");
        assert!(
            ridge.1 - ridge.0 < 0.2,
            "the ridge pulled back far more than its own ground: {ridge:?}"
        );
    }

    /// Dense development is the one place a building can stand far above what
    /// the categorical model would predict, so it earns a taller allowance.
    #[test]
    fn dense_development_keeps_ground_that_open_country_would_not() {
        let ground = vec![0.0; 64];
        let clearance = |classes: &[u8]| {
            obstructable_corridor_spans(&CorridorClearance {
                bare_profile: &ground,
                classes,
                distance_m: 6_000.0,
                freq_mhz: 915.0,
                a_height_agl_m: 250.0,
                b_height_agl_m: 250.0,
            })
        };
        let open = clearance(&[]);
        assert_eq!(open.len(), 2, "open country kept the middle: {open:?}");

        // 24 is NLCD Developed, High Intensity.
        let urban = clearance(&[24u8; 64]);
        assert_eq!(
            urban,
            vec![(0.0, 1.0)],
            "a path 250 m over a city center skipped its ground: {urban:?}"
        );
    }

    /// Clutter only ever adds loss, so ground under a path that already fails
    /// on bare terrain cannot rescue it and is never worth downloading. The
    /// gate that enforces this is `pair_survives_bare_terrain`, applied before
    /// a pair can become a corridor at all.
    #[test]
    fn a_path_blocked_by_bare_terrain_is_never_worth_a_point_cloud() {
        let mut blocked = vec![0.0; 64];
        for sample in blocked.iter_mut().skip(20).take(24) {
            *sample = 900.0;
        }
        let step_m = 20_000.0 / 63.0;
        assert!(
            !pair_survives_bare_terrain(915.0, 10.0, 10.0, step_m, &blocked, 120.0, -5.0),
            "a path through a 900 m ridge was kept for a point-cloud download"
        );
    }

    #[test]
    fn spans_measured_one_way_reverse_with_the_terminals() {
        let spans = vec![(0.0, 0.1), (0.4, 0.5)];
        assert_eq!(
            reversed_spans(&spans),
            vec![(0.5, 0.6), (0.9, 1.0)],
            "reversing a corridor must reverse the ground it asks for"
        );
        for (round_tripped, original) in reversed_spans(&reversed_spans(&spans))
            .into_iter()
            .zip(&spans)
        {
            assert!((round_tripped.0 - original.0).abs() < 1e-9);
            assert!((round_tripped.1 - original.1).abs() < 1e-9);
        }
    }

    #[test]
    fn link_requests_ignore_the_node_context_margin() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let link = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.01, -121.99),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        );

        assert_eq!(link.corridor_half_width_m, 3.0);
        assert_eq!(link.surface_context_m, 0.0);
    }

    #[test]
    fn stored_bytes_are_attributed_to_link_blob_and_context_area() {
        let bytes = attributed_disk_bytes(
            100,
            CoverageAttribution {
                link_area_m2: 10.0,
                blob_area_m2: 20.0,
                context_area_m2: 70.0,
            },
        );
        assert_eq!(bytes, (10, 20, 70, 0));
        assert_eq!(
            attributed_disk_bytes(100, CoverageAttribution::default()),
            (0, 0, 0, 100)
        );
    }

    #[test]
    fn link_manifest_attribution_has_no_context_area() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let request = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.01, -121.99),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        );
        let frame = geometry::LocalFrame::for_pair(&request);
        let rings = geometry::surface_rings(&request, &frame);
        let (kind, attribution) = surface_attribution(&request, &rings, &frame);
        assert_eq!(kind, SurfaceRequestKind::Link);
        assert!(attribution.link_area_m2 > 0.0);
        assert_eq!(attribution.context_area_m2, 0.0);
        assert_eq!(attribution.blob_area_m2, 0.0);
    }

    #[test]
    fn blob_manifest_attribution_separates_footprint_from_context() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let footprint = vec![
            (-122.001, 47.001),
            (-122.000, 47.001),
            (-122.000, 47.002),
            (-122.001, 47.002),
            (-122.001, 47.001),
        ];
        let request = request(
            ("blob".to_string(), 47.0, -122.0),
            ("edge".to_string(), 47.0, -121.99999),
            1.0,
            vec![footprint],
            &settings,
        );
        let frame = geometry::LocalFrame::for_pair(&request);
        let rings = geometry::surface_rings(&request, &frame);
        let (kind, attribution) = surface_attribution(&request, &rings, &frame);
        assert_eq!(kind, SurfaceRequestKind::Blob);
        assert!(attribution.blob_area_m2 > 0.0);
        assert!(attribution.context_area_m2 > attribution.blob_area_m2);
        assert_eq!(attribution.link_area_m2, 0.0);
    }

    #[test]
    fn decoded_surface_cache_evicts_least_recently_used_entries() {
        let surface = || Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0])));
        // Includes capacities and owned metadata alongside all three planes.
        let each = surface().decoded_bytes();
        assert!(each > 13);

        let mut cache = SurfaceMemoryCache::default();
        cache.insert_with_limit("old".to_string(), surface(), each);
        cache.insert_with_limit("new".to_string(), surface(), each);

        assert_eq!(cache.entries.len(), 1);
        assert!(!cache.entries.contains_key("old"));
        assert!(cache.entries.contains_key("new"));
        assert_eq!(cache.bytes, each);
    }

    #[test]
    fn decoded_accounting_keeps_shared_local_payloads_charged_after_wrappers_drop() {
        use crate::engine::local_raster::{
            LocalRaster, LocalRasterSource, LocalRasterStore, LocalSurfacePair, RasterRole,
        };
        let bounds = crate::engine::terrain::RasterBounds {
            west: 0.0,
            south: 0.0,
            east: 1.0,
            north: 1.0,
        };
        let source = LocalRasterSource {
            sha256: "memory-fixture".into(),
            name: "memory-fixture".into(),
            original_path: PathBuf::new(),
            cached_path: PathBuf::new(),
            role: RasterRole::ObstructionHeight,
            bounds,
            width: 256,
            height: 256,
            vertical_units: "metres".into(),
            vertical_datum: "fixture".into(),
            vertical_offset_m: 0.0,
            enabled: true,
        };
        let store = LocalRasterStore::default();
        let tile = Arc::new(crate::engine::terrain::TerrainTile {
            bounds,
            width: 256,
            height: 256,
            storage: crate::engine::terrain::TerrainStorage::Dense(vec![1.0; 256 * 256]),
        });
        store
            .insert(LocalRaster {
                source: source.clone(),
                tile: tile.clone(),
            })
            .unwrap();
        let local = FrozenLocalSurface {
            priority: 0,
            pair: Some(LocalSurfacePair {
                dsm: source.clone(),
                dtm: source.clone(),
                derived: Some(source.clone()),
                enabled: true,
            }),
            height: store.snapshot(&source).unwrap(),
            ground: None,
            leases: Vec::new(),
        };
        let mut overlay = (*grid_overlay(1, 1, vec![5.0])).clone();
        overlay.local_surfaces = vec![local];
        let second = Arc::new(overlay.clone());
        let first = Arc::new(overlay);
        let budget = crate::engine::decoded_memory::Budget::default();
        // The same tile may also be held by a terrain provider cache.
        budget.track(&tile, 256 * 1024);
        memory::track_overlay_in(&first, &budget);
        let one_wrapper = budget.resident_bytes();
        assert!(
            one_wrapper < 256 * 1024 + 16 * 1024,
            "terrain and local-surface caches must count the same tile once"
        );
        memory::track_overlay_in(&second, &budget);
        assert!(
            budget.resident_bytes() < one_wrapper + 16 * 1024,
            "a second wrapper must not charge the 256 KiB raster again"
        );
        drop(first);
        drop(second);
        assert!(
            budget.resident_bytes() >= 256 * 1024,
            "the raster store still owns the decoded payload"
        );
        store.replace(Vec::new()).unwrap();
        assert!(
            budget.resident_bytes() >= 256 * 1024,
            "a pinned tile must remain charged after its raster wrapper drops"
        );
        drop(tile);
        assert_eq!(budget.resident_bytes(), 0);
    }

    fn admission_context(overlays: Vec<Arc<PreparedOverlay>>) -> SurfaceContext {
        SurfaceContext {
            plan: SurfacePlan {
                settings: Default::default(),
                footprint_inputs_complete: true,
                requests: Vec::new(),
                links: Vec::new(),
                owners: Vec::new(),
                download_generation: 0,
                resolved: None,
                input_error: None,
            },
            overlays,
            cache_misses: 0,
            preparation_failures: Vec::new(),
            acquisition_requested: false,
            offline: true,
            downloads_canceled: false,
            resource_limited: false,
            missing_requests: false,
        }
    }

    #[test]
    fn missing_blob_footprint_inputs_prevent_persistent_result_cache() {
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let root = tempfile::tempdir().unwrap();
        let cover =
            crate::engine::landcover::LandCoverManager::new(Some(root.path().to_path_buf()));
        let mut settings = crate::engine::propagation::PropagationSettings::default();
        settings.itm_dsm.land_cover_blobs = true;
        let site = Site::new(&crate::headless::link::default_receiver());
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = SurfacePlan::cached(&[site], &[], &cover, &settings, &cancel);
        let prepared = plan.prepare(&cancel, false).unwrap();
        assert!(
            !prepared.persistent_cache_eligible(),
            "no footprint request is not evidence of complete preparation"
        );
    }

    #[test]
    fn replaced_or_evicted_native_surface_prevents_persistent_result_cache() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("surface.json");
        std::fs::write(&path, b"original generation").unwrap();
        let mut overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0]));
        overlay.dsm_source = Some(DsmSource::Usgs3dep);
        overlay.catalog_complete = true;
        overlay.disk_identity = Some((
            root.path().to_path_buf(),
            crate::engine::link_cache::metadata_inventory(root.path(), &|| true).unwrap(),
        ));
        let context = admission_context(vec![Arc::new(overlay)]);
        assert!(context.persistent_cache_eligible());
        std::fs::write(&path, b"replacement generation with different bytes").unwrap();
        assert!(
            !context.persistent_cache_eligible(),
            "a resident surface cannot be labeled as the replacement disk generation"
        );
        std::fs::remove_file(path).unwrap();
        assert!(!context.persistent_cache_eligible());
    }

    #[test]
    fn coverage_context_budget_counts_shared_arcs_once_and_bounds_disjoint_payloads() {
        let a = Arc::new(overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0])));
        let b = Arc::new(overlay_of(obstruction_raster(1, 1, 1.0, 0.0, &[7.0])));
        let mut budget = SurfaceContextBudget::new(a.decoded_bytes());
        let mut first = admission_context(vec![a.clone()]);
        let first_admission = first.admit(&mut budget);
        let mut second = admission_context(vec![a.clone(), b]);
        let second_admission = second.admit(&mut budget);
        assert_eq!(budget.retained, a.decoded_bytes());
        assert_eq!(first.overlays.len(), 1);
        assert_eq!(second.overlays.len(), 1);
        assert!(Arc::ptr_eq(&first.overlays[0], &second.overlays[0]));
        assert!(second.status((0.0, 0.0), (0.0, 0.0), 1).resource_limited);
        assert!(!first.resource_limited);
        budget.rollback(&second_admission);
        assert_eq!(
            budget.retained,
            a.decoded_bytes(),
            "duplicate handles have no charge to refund"
        );
        budget.rollback(&first_admission);
        assert_eq!(budget.retained, 0);
        assert_eq!(budget.graph.bytes(), 0);
    }

    #[test]
    fn coverage_context_budget_charges_reports_and_discloses_omitted_failures() {
        use crate::engine::lidar::report::{AcquisitionReport, SurfaceBuildReport};
        let error = SurfaceError::new(SurfaceErrorCode::SurfaceIncomplete, "fixture failure");
        let report = PreparationReport {
            acquisitions: vec![AcquisitionReport {
                acquisition_id: "fixture".into(),
                nodes: SurfaceBuildReport::default(),
                failure: Some(error.clone()),
                requested_bounds: [0.0, 1.0, 0.0, 1.0],
            }],
        };
        let mut overlay = overlay_of(obstruction_raster(1, 1, 0.0, 0.0, &[5.0]));
        let raster_only = overlay.decoded_bytes();
        overlay.preparation_report = report.clone();
        assert!(overlay.decoded_bytes() > raster_only);
        let report_bytes = report.decoded_bytes();
        let mut context = admission_context(vec![Arc::new(overlay)]);
        context.preparation_failures.push(PreparationFailure {
            error,
            source: Some(ResultSourceReport {
                origin_lat: 0.0,
                origin_lon: 0.0,
                bearing_rad: 0.0,
                catalog_complete: false,
                catalog_footprint_fraction: None,
                preparation: report,
                omitted_failures: 0,
            }),
        });
        let mut budget = SurfaceContextBudget::new(raster_only.min(report_bytes - 1));
        let _admission = context.admit(&mut budget);
        assert!(
            context.overlays.is_empty(),
            "report bytes must count toward the overlay charge"
        );
        assert_eq!(budget.retained, 0);
        let status = context.status((0.0, 0.0), (0.0, 0.0), 1);
        assert!(status.resource_limited);
        assert_eq!(status.use_kind, SurfaceUse::Categorical);
        assert_eq!(status.preparation_errors.len(), 1);
        assert_eq!(status.source_reports[0].omitted_failures, 1);
        assert!(!status.source_reports[0].catalog_complete);
    }

    /// A flat bare-earth profile at 120 m, `points` long over `span_m`.
    fn flat_profile(points: usize) -> Vec<f64> {
        vec![120.0; points]
    }

    /// `pair_survives_bare_terrain` against default settings. The tests below must not
    /// read the process-global model, which other tests change while they run.
    fn pair_survives_with_default_settings(
        freq_mhz: f64,
        tx_height_agl_m: f64,
        rx_height_agl_m: f64,
        step_m: f64,
        bare_profile: &[f64],
        budget_db: f64,
        threshold_db: f64,
    ) -> bool {
        pair_survives_bare_terrain_with_settings(
            &crate::engine::propagation::PropagationSettings::default(),
            freq_mhz,
            tx_height_agl_m,
            rx_height_agl_m,
            step_m,
            bare_profile,
            budget_db,
            threshold_db,
        )
    }

    #[test]
    fn configured_itm_can_reject_a_bare_earth_failure_before_lidar() {
        let mut settings = crate::engine::propagation::PropagationSettings::default();
        settings.itm.reliability_percent = 90.0;
        let profile = flat_profile(101);
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &settings, 915.0, 10.0, 8.0, 30.0, &profile,
        )
        .path_loss_db;
        assert!(loss.is_finite());
        assert!(!pair_survives_bare_terrain_with_settings(
            &settings,
            915.0,
            10.0,
            8.0,
            30.0,
            &profile,
            loss - 20.0,
            0.0,
        ));
    }

    #[test]
    fn uncertain_bare_earth_inputs_keep_the_lidar_request() {
        let settings = crate::engine::propagation::PropagationSettings::default();
        let profile = flat_profile(21);
        for (budget, threshold) in [(f64::NAN, 0.0), (100.0, f64::NAN)] {
            assert!(pair_survives_bare_terrain_with_settings(
                &settings, 915.0, 10.0, 8.0, 30.0, &profile, budget, threshold,
            ));
        }
    }

    #[test]
    fn a_pair_that_closes_over_bare_ground_is_kept_for_lidar() {
        // 600 m of flat ground with a generous budget: nothing about landform
        // rules this out, so it must reach the point-cloud plan.
        assert!(pair_survives_with_default_settings(
            911.0,
            10.0,
            8.0,
            30.0,
            &flat_profile(21),
            150.0,
            10.0,
        ));
    }

    #[test]
    fn a_pair_a_ridge_already_kills_is_not_worth_downloading() {
        // The same link with a hill through the middle, and a budget that
        // cannot absorb the diffraction. Clutter only ever adds loss, so no
        // amount of LiDAR could rescue this.
        let mut profile = flat_profile(21);
        for (index, height) in profile.iter_mut().enumerate() {
            if (8..=12).contains(&index) {
                *height += 220.0;
            }
        }
        assert!(!pair_survives_with_default_settings(
            911.0, 10.0, 8.0, 30.0, &profile, 95.0, 10.0,
        ));
    }

    #[test]
    fn pruning_keeps_a_borderline_pair_rather_than_guessing() {
        // Sitting just under the threshold, inside the margin: the profile is
        // coarse and the terminals move once clutter is known, so refusing to
        // fetch here would be an irreversible decision made on a rough number.
        let profile = flat_profile(21);
        let loss = crate::engine::propagation::calculate_path_loss_with_settings(
            &crate::engine::propagation::PropagationSettings::default(),
            911.0,
            10.0,
            8.0,
            30.0,
            &profile,
        )
        .path_loss_db;
        let threshold = 10.0;
        // A budget that lands the pair 3 dB below the threshold.
        let budget = loss + threshold - 3.0;
        assert!(
            pair_survives_with_default_settings(
                911.0, 10.0, 8.0, 30.0, &profile, budget, threshold
            ),
            "a pair {BARE_TERRAIN_PRUNE_MARGIN_DB} dB of slack should have kept was dropped"
        );
        // Far enough below and it goes.
        let hopeless = loss + threshold - BARE_TERRAIN_PRUNE_MARGIN_DB - 10.0;
        assert!(!pair_survives_with_default_settings(
            911.0, 10.0, 8.0, 30.0, &profile, hopeless, threshold,
        ));
    }

    #[test]
    fn a_profile_too_short_to_judge_is_never_pruned() {
        // Nothing to learn from two points; let the full pass decide.
        assert!(pair_survives_with_default_settings(
            911.0,
            10.0,
            8.0,
            30.0,
            &[120.0, 120.0],
            0.0,
            99.0
        ));
        assert!(pair_survives_with_default_settings(
            911.0,
            10.0,
            8.0,
            0.0,
            &flat_profile(21),
            0.0,
            99.0
        ));
    }

    #[test]
    fn a_node_is_only_as_ready_as_its_least_complete_ground() {
        // One node with a blob that has arrived and a corridor that has not.
        // Reporting it as half done would be generous; it cannot be calculated
        // until both are in hand.
        use crate::engine::lidar::plan::{RequestTiles, TilePlan};
        let plan = NetworkPlan {
            tiles: TilePlan {
                per_request: vec![
                    RequestTiles {
                        cached: 4,
                        missing: Vec::new(),
                    },
                    RequestTiles {
                        cached: 0,
                        missing: vec!["x".into(), "y".into()],
                    },
                ],
                ..Default::default()
            },
            owners: vec![vec![1], vec![1, 2]],
        };

        let nothing = std::collections::HashSet::new();
        let fractions = plan.node_fractions(&nothing);
        assert_eq!(fractions[&1], 0.0, "the corridor holds node 1 back");
        assert_eq!(fractions[&2], 0.0);

        let mut half: std::collections::HashSet<String> = std::collections::HashSet::new();
        half.insert("x".into());
        let fractions = plan.node_fractions(&half);
        assert_eq!(fractions[&1], 0.5);

        half.insert("y".into());
        let fractions = plan.node_fractions(&half);
        assert_eq!(fractions[&1], 1.0, "both ends of its ground have arrived");
        assert_eq!(fractions[&2], 1.0);
    }

    #[test]
    fn a_node_whose_ground_is_all_cached_never_shows_as_waiting() {
        use crate::engine::lidar::plan::{RequestTiles, TilePlan};
        let plan = NetworkPlan {
            tiles: TilePlan {
                per_request: vec![RequestTiles {
                    cached: 9,
                    missing: Vec::new(),
                }],
                ..Default::default()
            },
            owners: vec![vec![7]],
        };
        assert_eq!(
            plan.node_fractions(&std::collections::HashSet::new())[&7],
            1.0
        );
    }

    /// Coverage for one node must survive preparing a different node's ground.
    /// The previous cache policy invalidated every node whenever any LiDAR
    /// surface was added, making the common A -> B -> A selection sequence
    /// re-request terrain for A.
    #[test]
    fn coverage_for_a_survives_preparing_b() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let scratch = std::env::temp_dir().join(format!(
            "ridgecast-recover-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        std::fs::create_dir_all(&scratch).expect("scratch directory");
        crate::engine::lidar::cache::configure(&scratch);

        let surface = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[0.0; 9]));
        let directory = scratch.join("surfaces").join("node-blob");
        let cache = crate::engine::coverage_cache::CoverageCache::new(&scratch);

        // Select A and store its result.
        index_surface("node-a-blob", &directory, &surface);
        cache.write_cache([1; 32], &[12.0, -3.5, 40.0]);

        // Select B. Its previously unseen ground advances the global surface
        // index, but that must not evict A's independent coverage grid.
        index_surface("node-b-blob", &directory, &surface);
        cache.write_cache([2; 32], &[7.0]);

        // Re-select A: it should be served directly from disk/memory and no
        // terrain preparation is required.
        assert!(cache.has_cache([1; 32]), "A was evicted after preparing B");
        assert_eq!(cache.read_cache([1; 32]), Some(vec![12.0, -3.5, 40.0]));

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn coverage_cache_hits_keep_their_preflight_surfaces_when_new_nodes_prepare() {
        use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy};
        use crate::engine::coverage_cache::CoverageCache;
        use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake};
        use std::sync::atomic::AtomicU64;
        let _offline = crate::engine::download_tracker::TestOfflineScope::new();
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let terrain = Arc::new(
            crate::engine::terrain::TerrainManager::with_config_prepared(
                Some(scratch.path().to_path_buf()),
                crate::engine::terrain::TerrainManagerConfig {
                    enable_3dep: false,
                    enable_3dep_s3_mirror: true,
                    enable_glo30: false,
                    enable_legacy_skadi_fallback: false,
                    downloads_offline: true,
                    ..Default::default()
                },
            ),
        );
        let land_cover = Arc::new(crate::engine::landcover::LandCoverManager::new(Some(
            scratch.path().join("landcover"),
        )));
        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(terrain.cache_dir().join("3dep13/USGS_13_n44w079.tif")).unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0; 4])
            .unwrap();
        drop(encoder);
        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(land_cover.cache_dir().join("nlcd_n43_w079.tif")).unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(encoder);
        let bounds = GeoBounds {
            west: -78.501,
            east: -78.499,
            south: 43.499,
            north: 43.501,
        };
        let make_overlay = |height| {
            let mut overlay = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[height; 9]));
            overlay.frame = geometry::LocalFrame::aligned(43.5, -78.5, 0.0);
            overlay.bounds = bounds;
            overlay.dsm_source = Some(DsmSource::Usgs3dep);
            overlay.with_ordering_digest()
        };
        let old_key = "coverage-hit-old";
        let new_key = "coverage-hit-new";
        let _old_cleanup = TestSurfaceCleanup(old_key.into());
        let _new_cleanup = TestSurfaceCleanup(new_key.into());
        let directory = scratch.path().join("surfaces");
        let old_surface = Arc::new(make_overlay(6.0));
        index_surface(old_key, &directory, &old_surface);
        SURFACES.lock().unwrap().insert(old_key.into(), old_surface);
        let mut propagation = crate::engine::propagation::PropagationSettings::default();
        propagation.itm_dsm.catalog_source_id = None;
        propagation.itm_dsm.land_cover_blobs = true;
        let cache = Arc::new(Mutex::new(CoverageCache::new(scratch.path())));
        for count in [5, 7] {
            let run = CoverageRun {
                shared_surface_context: Default::default(),
                nodes: (1..=count)
                    .map(|id| {
                        crate::graph::models::NodeProfile {
                            id,
                            lat: 43.5,
                            lon: -78.5,
                            antenna_height_agl: Some(10.0 + id as f64),
                            ..Default::default()
                        }
                        .resolve(None)
                    })
                    .collect(),
                is_preview: false,
                target_nodes: None,
                policy: CoverageRunPolicy::Normal,
                test_node: crate::graph::models::NodeProfile::default().resolve(None),
                mode: CoverageMode::TxCoverage,
                merge_mode: CoverageMergeMode::MaxFadeMargin,
                algorithm: CoverageAlgorithm::VertexGrid,
                frequency_mhz: 146.0,
                snr_threshold: -1000.0,
                best_unit_threshold: -1000.0,
                snr_good: 20.0,
                snr_fair: 10.0,
                snr_marginal: -1000.0,
                smooth_coverage_colors: false,
                hex_resolution_m: 250.0,
                range_m: 1000.0,
                angular_resolution_deg: 10.0,
                visible_bounds: None,
                best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
                land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
                propagation: propagation.clone(),
                ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig::default(),
                terrain: terrain.clone(),
                land_cover: land_cover.clone(),
                cache: cache.clone(),
                gpu: None,
                use_gpu_acceleration: false,
                lidar_storage: Default::default(),
                cancel_flag: Arc::new(AtomicU64::new(1)),
                version: 1,
                is_height_study: false,
                study_budget: None,
                on_budget_exceeded: None,
                on_missing_terrain: None,
            };
            // With two misses and a rendezvous channel, the second Queued send
            // blocks preparation until the receiver publishes the new crop.
            let (tx, rx) = std::sync::mpsc::sync_channel(0);
            let worker = std::thread::spawn(move || run.run(tx, Wake::noop()));
            let mut solved = std::collections::BTreeSet::new();
            let mut published = false;
            let mut finished = false;
            while let Ok(update) = rx.recv_timeout(std::time::Duration::from_secs(30)) {
                if let Some((id, stage, _)) = update.node_progress {
                    if count == 7 && stage == crate::node_work::NodeWorkStage::Queued && !published
                    {
                        assert_eq!(id, 6, "the five completed nodes must be preflight hits");
                        let new_surface = Arc::new(make_overlay(12.0));
                        index_surface(new_key, &directory, &new_surface);
                        SURFACES.lock().unwrap().insert(new_key.into(), new_surface);
                        published = true;
                    }
                    if stage == crate::node_work::NodeWorkStage::Solving {
                        solved.insert(id);
                    }
                }
                assert!(update.hexes.iter().all(|cell| !cell.unavailable_offline));
                finished |= update.is_finished;
            }
            worker.join().unwrap();
            assert!(finished);
            let expected = if count == 5 {
                vec![1, 2, 3, 4, 5]
            } else {
                vec![6, 7]
            };
            assert_eq!(solved.into_iter().collect::<Vec<_>>(), expected);
            if count == 7 {
                assert!(published);
            }
        }
    }

    #[test]
    fn cached_node_surface_revision_matches_prepare_without_decoding_persisted_rasters() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _residency = TestSurfaceResidencyRestore::isolate();
        let fixture = native_profile_fixture_with_span(0.0005);

        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif"))
                .unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(encoder);

        let mut blob_settings = fixture.settings.clone();
        blob_settings.itm_dsm.land_cover_blobs = true;
        let site = Site::new(&fixture.source);
        let blob_req = {
            let _settings =
                crate::engine::propagation::enter_settings_snapshot(blob_settings.clone());
            blob_request(&site, &fixture.land_cover)
                .expect("land-cover clutter around source yields a blob request")
        };
        let _blob_cleanup = TestSurfaceCleanup(surface_key_for(&blob_req));

        // Build and persist the link corridor surface (via fixture.plan, which uses
        // the isolated LAS catalog) so its on-disk manifest records ordering_digest
        // and fingerprint via publish_surface_inner.
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!prepared.overlays().is_empty());
        let primary_key = surface_key_for(&fixture.plan.requests[0]);
        let primary_dir = cache::Store::Surfaces.path().unwrap().join(&primary_key);
        let manifest_bytes = std::fs::read(primary_dir.join("surface.json")).unwrap();
        let written_manifest: SurfaceManifest = serde_json::from_slice(&manifest_bytes).unwrap();
        assert!(written_manifest.ordering_digest.is_some());
        assert!(written_manifest.fingerprint.is_some());
        drop(prepared);

        // Create a second overlapping persisted directory so overlay ordering among
        // multiple cached surfaces is exercised too.
        let secondary_key = format!("itm-v{ALGORITHM_VERSION}-cached-node-rev-overlap-secondary");
        let _secondary_cleanup = TestSurfaceCleanup(secondary_key.clone());
        let secondary_dir = cache::Store::Surfaces.path().unwrap().join(secondary_key);
        std::fs::create_dir_all(&secondary_dir).unwrap();
        for file in written_manifest.files() {
            std::fs::copy(primary_dir.join(file), secondary_dir.join(file)).unwrap();
        }
        let mut secondary_manifest: SurfaceManifest =
            serde_json::from_slice(&manifest_bytes).unwrap();
        secondary_manifest.request_kind = Some(SurfaceRequestKind::Blob);
        secondary_manifest.bearing_rad += 0.1;
        secondary_manifest.product_identity = secondary_manifest.selection_identity();
        secondary_manifest.payload_identity =
            secondary_manifest.payload_file_identity(&secondary_dir);
        write_surface_manifest(&secondary_dir, &secondary_manifest).unwrap();
        let secondary = load_surface(&secondary_dir).expect("valid overlapping surface");
        secondary_manifest.ordering_digest = Some(secondary.ordering_digest);
        secondary_manifest.fingerprint = Some(secondary.cache_fingerprint());
        write_surface_manifest(&secondary_dir, &secondary_manifest).unwrap();
        drop(secondary);

        SURFACES.lock().unwrap().entries.clear();
        *INDEX.lock().unwrap() = SurfaceIndex::default();
        let disk_hits_before = DISK_HITS.load(Ordering::Relaxed);
        FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));

        let fast_revision = cached_node_surface_revision(
            &site,
            &fixture.land_cover,
            &blob_settings,
            &fixture.cancel,
        );
        assert_ne!(fast_revision, 0);
        assert_eq!(
            DISK_HITS.load(Ordering::Relaxed),
            disk_hits_before,
            "persisted manifest metadata must not decode surface rasters from disk"
        );
        assert_eq!(
            FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()),
            0,
            "persisted manifest metadata must not hash raster payloads"
        );

        let exact_revision =
            node_surface_revision_with_settings(&site, &fixture.land_cover, &blob_settings);
        assert_eq!(
            fast_revision, exact_revision,
            "metadata-only revision must match full SurfacePlan::cached prepare()"
        );

        // An indexed generation cannot keep serving its fingerprint after
        // the raster and its decoded Arc disappear.
        let removed = primary_dir.join(written_manifest.obstruction_files.first().unwrap());
        let original = std::fs::read(&removed).unwrap();
        std::fs::remove_file(&removed).unwrap();
        SURFACES.lock().unwrap().entries.clear();
        let missing_revision = cached_node_surface_revision(
            &site,
            &fixture.land_cover,
            &blob_settings,
            &fixture.cancel,
        );
        assert_ne!(missing_revision, exact_revision);
        assert_eq!(
            missing_revision,
            node_surface_revision_with_settings(&site, &fixture.land_cover, &blob_settings)
        );
        std::fs::write(&removed, original).unwrap();

        // Older manifests may have the content digest but lack a publication receipt.
        // They fall back to decoding and produce the same revision.
        let mut legacy_manifest = written_manifest;
        legacy_manifest.payload_identity = None;
        write_surface_manifest(&primary_dir, &legacy_manifest).unwrap();
        SURFACES.lock().unwrap().entries.clear();
        *INDEX.lock().unwrap() = SurfaceIndex::default();

        let fallback_revision = cached_node_surface_revision(
            &site,
            &fixture.land_cover,
            &blob_settings,
            &fixture.cancel,
        );
        assert_eq!(fallback_revision, exact_revision);
    }

    #[test]
    fn cached_node_surface_status_classifies_fallback_and_uncovered_states() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _residency = TestSurfaceResidencyRestore::isolate();
        clear_uncovered_surfaces();
        let fixture = native_profile_fixture_with_span(0.0005);

        let site = Site::new(&fixture.source);
        let mut settings = fixture.settings.clone();
        settings.itm_dsm.land_cover_blobs = false;
        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::NoSurfaceNeeded
        );

        settings.itm_dsm.land_cover_blobs = true;
        let outside_nlcd = Site {
            id: 99,
            name: "Alaska".into(),
            lat: 61.5,
            lon: -148.5,
        };
        assert_eq!(
            cached_node_surface_status(
                &outside_nlcd,
                &fixture.land_cover,
                &settings,
                &fixture.cancel
            ),
            CachedNodeSurfaceStatus::NoSurfaceNeeded
        );

        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::NeedsPreparation,
            "missing CONUS NLCD tile can still be fetched"
        );

        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif"))
                .unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(encoder);

        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::NeedsPreparation
        );

        let blob_req = {
            let _settings = crate::engine::propagation::enter_settings_snapshot(settings.clone());
            blob_request(&site, &fixture.land_cover).expect("blob request for loaded CONUS tile")
        };
        let _blob_cleanup = TestSurfaceCleanup(surface_key_for(&blob_req));
        record_uncovered_surface(&blob_req);
        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::ConfirmedUncovered
        );

        // Clearing only in-memory LRU simulates an app restart: persisted record on disk remains usable.
        clear_uncovered_surfaces_memory_only();
        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::ConfirmedUncovered
        );

        clear_uncovered_surfaces();
        assert_eq!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::NeedsPreparation
        );

        record_uncovered_surface(&blob_req);
        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!prepared.overlays().is_empty());
        assert!(
            !is_confirmed_uncovered(&blob_req),
            "indexing a covering surface clears stale negative entries"
        );
        assert!(matches!(
            cached_node_surface_status(&site, &fixture.land_cover, &settings, &fixture.cancel),
            CachedNodeSurfaceStatus::Measured(rev) if rev != 0
        ));
        clear_uncovered_surfaces();
    }

    #[test]
    fn identical_incomplete_refresh_preserves_disk_surface_identity() {
        use crate::engine::lidar::plan::RequestPlan;
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture_with_span(0.0005);
        let request = &fixture.plan.requests[0];
        let mut selected = RequestPlan::resolve(&expanded_for_miss(request), &fixture.cancel)
            .expect("fixture plan resolves");
        selected.coverage.catalog_complete = false;
        let key = surface_key_for(request);
        let generation = crate::engine::download_tracker::cancel_all_generation();

        let prior = load_or_build_planned_once(
            request,
            &key,
            &fixture.cancel,
            generation,
            Some(&selected),
            false,
        )
        .unwrap();
        assert!(prior.disk_identity.is_some());
        let manifest_path = cache::Store::Surfaces
            .path()
            .unwrap()
            .join(&key)
            .join("surface.json");
        let prior_manifest = std::fs::read(&manifest_path).unwrap();

        remove_test_surface(&key);
        let refreshed =
            load_or_build_planned(request, &key, &fixture.cancel, generation, Some(&selected))
                .unwrap();
        assert!(
            refreshed.disk_identity.is_some(),
            "identical incomplete refresh must preserve disk identity"
        );
        assert_eq!(refreshed.cache_fingerprint(), prior.cache_fingerprint());
        assert_eq!(std::fs::read(&manifest_path).unwrap(), prior_manifest);
    }

    #[test]
    fn cached_multi_node_run_with_measured_blobs_skips_surface_decode_and_solving() {
        use crate::calc_phases::CalcPhase;
        use crate::coverage_run::{BEST_UNIT_PALETTE, CoverageRun, CoverageRunPolicy};
        use crate::engine::coverage_cache::CoverageCache;
        use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, Wake};
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _residency = TestSurfaceResidencyRestore::isolate();
        let fixture = native_profile_fixture_with_span(0.0005);
        let mut terrain_cfg = fixture.terrain.config();
        terrain_cfg.enable_3dep_s3_mirror = true;
        terrain_cfg.downloads_offline = true;
        fixture.terrain.update_config(terrain_cfg);

        let dir_3dep = fixture.terrain.cache_dir().join("3dep13");
        std::fs::create_dir_all(&dir_3dep).unwrap();
        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(dir_3dep.join("USGS_13_n44w079.tif")).unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray32Float>(2, 2)
            .unwrap()
            .write_data(&[100.0; 4])
            .unwrap();
        drop(encoder);
        let mut encoder = tiff::encoder::TiffEncoder::new(
            std::fs::File::create(fixture.land_cover.cache_dir().join("nlcd_n43_w079.tif"))
                .unwrap(),
        )
        .unwrap();
        encoder
            .new_image::<tiff::encoder::colortype::Gray8>(2, 2)
            .unwrap()
            .write_data(&[41; 4])
            .unwrap();
        drop(encoder);

        let prepared = fixture.plan.prepare(&fixture.cancel, true).unwrap();
        assert!(!prepared.overlays().is_empty());
        drop(prepared);

        let mut blob_settings = fixture.settings.clone();
        blob_settings.itm_dsm.land_cover_blobs = true;
        let nodes: Vec<_> = (1..=4)
            .map(|id| {
                crate::graph::models::NodeProfile {
                    id,
                    lat: fixture.source.lat,
                    lon: fixture.source.lon,
                    antenna_height_agl: Some(10.0 + id as f64),
                    ..Default::default()
                }
                .resolve(None)
            })
            .collect();
        let cache = Arc::new(Mutex::new(CoverageCache::new(fixture.scratch.path())));
        let make_run = || CoverageRun {
            shared_surface_context: Default::default(),
            nodes: nodes.clone(),
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Normal,
            test_node: crate::graph::models::NodeProfile::default().resolve(None),
            mode: CoverageMode::TxCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: CoverageAlgorithm::VertexGrid,
            frequency_mhz: 915.0,
            snr_threshold: -1000.0,
            best_unit_threshold: -1000.0,
            snr_good: 20.0,
            snr_fair: 10.0,
            snr_marginal: -1000.0,
            smooth_coverage_colors: false,
            hex_resolution_m: 250.0,
            range_m: 500.0,
            angular_resolution_deg: 10.0,
            visible_bounds: None,
            best_unit_palette: BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: crate::engine::landcover::LandCoverConfig::default(),
            propagation: blob_settings.clone(),
            ambient_noise: crate::engine::ambient_noise::AmbientNoiseConfig::default(),
            terrain: fixture.terrain.clone(),
            land_cover: fixture.land_cover.clone(),
            cache: cache.clone(),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(1)),
            version: 1,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };

        // First run populates the coverage cache.
        let (tx1, rx1) = std::sync::mpsc::sync_channel(64);
        let worker1 = std::thread::spawn({
            let run = make_run();
            move || run.run(tx1, Wake::noop())
        });
        let mut first_finished = false;
        while let Ok(update) = rx1.recv_timeout(std::time::Duration::from_secs(30)) {
            first_finished |= update.is_finished;
        }
        worker1.join().unwrap();
        assert!(first_finished);

        // Evict decoded surfaces and reset the index so the second run exercises
        // a cold-process cached-coverage run with land_cover_blobs enabled.
        SURFACES.lock().unwrap().entries.clear();
        *INDEX.lock().unwrap() = SurfaceIndex::default();
        let disk_hits_before = DISK_HITS.load(Ordering::Relaxed);
        FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(0));

        let (tx2, rx2) = std::sync::mpsc::sync_channel(64);
        let worker2 = std::thread::spawn({
            let run = make_run();
            move || run.run(tx2, Wake::noop())
        });
        let mut second_finished = false;
        let mut second_solved_new = true;
        let mut second_stages = Vec::new();
        let mut skipped_phases = Vec::new();
        while let Ok(update) = rx2.recv_timeout(std::time::Duration::from_secs(30)) {
            if let Some((_, stage, _)) = update.node_progress {
                second_stages.push(stage);
            }
            for phase in update.phases {
                if phase.is_skipped() {
                    skipped_phases.push(phase.phase);
                }
            }
            if update.is_finished {
                second_finished = true;
                second_solved_new = update.solved_new_coverage;
            }
        }
        worker2.join().unwrap();
        assert!(second_finished);
        assert!(
            !second_solved_new,
            "all-cached run must not solve new nodes"
        );
        assert!(
            second_stages.is_empty(),
            "all-cached run must not report solve stages: {second_stages:?}"
        );
        assert!(skipped_phases.contains(&CalcPhase::BuildingSurfaces));
        assert!(skipped_phases.contains(&CalcPhase::SamplingTerrain));
        assert!(skipped_phases.contains(&CalcPhase::SolvingCoverage));
        assert_eq!(
            DISK_HITS.load(Ordering::Relaxed),
            disk_hits_before,
            "all-cached run must not decode surface rasters from disk"
        );
        assert_eq!(FINGERPRINT_PAYLOAD_READS.with(|reads| reads.get()), 0);
    }

    #[test]
    fn re_reading_a_known_surface_does_not_invalidate_downstream_caches() {
        // Every coverage run re-indexes the surfaces it reads back from disk.
        // If that moved the revision, the coverage cache -- which is discarded
        // wholesale whenever the revision moves -- was thrown away on every
        // run, and re-selecting the same nodes recalculated all of them.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let scratch = std::env::temp_dir().join(format!(
            "ridgecast-index-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch directory");
        crate::engine::lidar::cache::configure(&scratch);

        let surface = overlay_of(obstruction_raster(3, 3, -1.0, 1.0, &[0.0; 9]));
        let key = "a-surface-the-index-has-seen";
        let directory = scratch.join("surfaces").join(key);

        index_surface(key, &directory, &surface);
        let after_first = data_revision();

        // The same surface again, exactly as a cache hit would report it.
        index_surface(key, &directory, &surface);
        assert_eq!(
            data_revision(),
            after_first,
            "re-reading a known surface moved the revision"
        );

        // A surface the index has never seen still must.
        index_surface("a-different-key", &directory, &surface);
        assert_ne!(
            data_revision(),
            after_first,
            "a genuinely new surface left the revision alone"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    fn a_miss_builds_wider_than_it_was_asked_to() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let asked = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.002, -121.998),
            settings.link_half_width_m,
            vec![vec![(-122.0, 47.0), (-121.998, 47.002)]],
            &settings,
        );
        let built = expanded_for_miss(&asked);

        assert_eq!(
            built.surface_context_m,
            asked.surface_context_m * MISS_CONTEXT_EXPANSION
        );
        // Only the margin moves: the corridor the answer depends on, the
        // resolution and the provider must all be what was asked for, or the
        // surface would no longer mean the same thing.
        assert_eq!(built.corridor_half_width_m, asked.corridor_half_width_m);
        assert_eq!(built.dsm_resolution_m, asked.dsm_resolution_m);
        assert_eq!(built.dsm_source, asked.dsm_source);
        assert_eq!(built.a.lat, asked.a.lat);
        assert_eq!(built.b.lon, asked.b.lon);
        assert_eq!(built.clutter_footprints, asked.clutter_footprints);
    }

    #[test]
    fn a_generous_configured_margin_cannot_run_away_when_doubled() {
        let settings = crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            surface_context_m: MAX_EXPANDED_CONTEXT_M - 100.0,
            ..Default::default()
        };
        let asked = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.002, -121.998),
            settings.link_half_width_m,
            vec![vec![(-122.0, 47.0), (-121.998, 47.002)]],
            &settings,
        );
        assert_eq!(
            expanded_for_miss(&asked).surface_context_m,
            MAX_EXPANDED_CONTEXT_M
        );
    }

    #[test]
    fn a_link_miss_has_no_node_context_margin() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let link = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.002, -121.998),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        );
        let built = expanded_for_miss(&link);

        assert_eq!(link.surface_context_m, 0.0);
        assert_eq!(built.surface_context_m, 0.0);
        assert_eq!(built.corridor_half_width_m, link.corridor_half_width_m);
    }

    #[test]
    fn compatible_larger_area_can_satisfy_a_smaller_link_request() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let requested = request(
            ("a".to_string(), 47.0, -122.0),
            ("b".to_string(), 47.002, -121.998),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        );
        let requested_frame = geometry::LocalFrame::for_pair(&requested);
        let requested_rings = geometry::surface_rings(&requested, &requested_frame);
        let requested_ring = ring_to_wgs84(&requested_rings[0], &requested_frame);
        let requested_bounds =
            bounds_for_rings(&requested_rings, &requested_frame).expect("request bounds");

        let mut larger = requested.clone();
        larger.surface_context_m += 100.0;
        let larger_frame = geometry::LocalFrame::for_pair(&larger);
        let larger_rings = geometry::surface_rings(&larger, &larger_frame);
        let descriptor = SurfaceDescriptor {
            key: "larger".to_string(),
            directory: PathBuf::new(),
            bounds: bounds_for_rings(&larger_rings, &larger_frame).expect("larger bounds"),
            frame: larger_frame,
            dsm_source: Some(larger.dsm_source),
            catalog_source_id: larger.catalog_source_id.clone(),
            catalog_revision: larger.catalog_revision,
            resolution_m: larger.dsm_resolution_m,
            coverage_ring: ring_to_wgs84(&larger_rings[0], &larger_frame),
            coverage_rings: multipart_coverage(&larger_rings, &larger_frame),
            request_kind: Some(SurfaceRequestKind::Link),
            attribution: CoverageAttribution::default(),
            disk_bytes: 0,
            support_summary: SupportSummary::default(),
            source_complete: true,
            content_digest: None,
            fingerprint: None,
            has_supplied_surfaces: false,
            validated_inventory: None,
        };
        assert!(descriptor_covers(
            &descriptor,
            &requested,
            std::slice::from_ref(&requested_ring),
            requested_bounds,
        ));

        let mut wrong_source = descriptor;
        wrong_source.dsm_source = Some(DsmSource::NoaaDigitalCoast);
        assert!(!descriptor_covers(
            &wrong_source,
            &requested,
            &[requested_ring],
            requested_bounds,
        ));
    }

    #[test]
    fn neighbouring_blobs_share_one_surface_instead_of_one_each() {
        // Twenty-five nodes scattered over about a square kilometer, the shape
        // of a real neighbourhood. Each prepares a blob, and before the crops
        // were snapped to a shared grid each got its own surface: same ground,
        // twenty-five downloads, twenty-five entries. Snapped, the ones that
        // sit in the same cell collapse onto one another.
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let mut keys = std::collections::HashSet::new();
        for row in 0..5 {
            for col in 0..5 {
                // ~90 m apart in latitude, ~130 m in longitude: comfortably
                // inside one snap cell in places, across a boundary in others.
                let lat = 47.0 + f64::from(row) * 0.0008;
                let lon = -122.0 + f64::from(col) * 0.0017;
                let footprint = vec![
                    (lon - 0.0002, lat - 0.0002),
                    (lon + 0.0002, lat - 0.0002),
                    (lon + 0.0002, lat + 0.0002),
                    (lon - 0.0002, lat + 0.0002),
                    (lon - 0.0002, lat - 0.0002),
                ];
                let request = request(
                    ("blob".to_string(), lat, lon),
                    ("edge".to_string(), lat, lon + 0.00001),
                    1.0,
                    vec![footprint],
                    &settings,
                );
                keys.insert(surface_key_for(&request));
            }
        }
        assert!(
            keys.len() < 25,
            "snapping bought nothing: {} nodes still produced {} surfaces",
            25,
            keys.len()
        );
    }

    #[test]
    fn the_same_ground_reached_from_two_frames_is_one_surface() {
        // The two requests are centered in different places, so their local
        // frames differ; snapping puts them on the same rectangle of ground.
        // If the key were expressed in frame coordinates they would still be
        // two entries, and the snapping above would be wasted.
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let tiny = |lat: f64, lon: f64| {
            vec![vec![
                (lon - 0.00002, lat - 0.00002),
                (lon + 0.00002, lat - 0.00002),
                (lon + 0.00002, lat + 0.00002),
                (lon - 0.00002, lat + 0.00002),
                (lon - 0.00002, lat - 0.00002),
            ]]
        };
        let near = request(
            ("a".to_string(), 47.0005, -122.0005),
            ("b".to_string(), 47.0005, -122.00049),
            1.0,
            tiny(47.0005, -122.0005),
            &settings,
        );
        let far = request(
            ("c".to_string(), 47.0007, -122.0007),
            ("d".to_string(), 47.0007, -122.00069),
            1.0,
            tiny(47.0007, -122.0007),
            &settings,
        );
        assert_eq!(
            surface_key_for(&near),
            surface_key_for(&far),
            "one rectangle of ground resolved to two cache entries"
        );
    }

    #[test]
    fn blob_footprint_gets_one_regular_context_rectangle() {
        let settings = crate::engine::propagation::ItmDsmSettings::default();
        let footprint = vec![
            (-122.001, 47.001),
            (-122.000, 47.001),
            (-122.000, 47.002),
            (-122.001, 47.002),
            (-122.001, 47.001),
        ];
        let request = request(
            ("blob".to_string(), 47.0, -122.0),
            ("edge".to_string(), 47.0, -121.99999),
            1.0,
            vec![footprint],
            &settings,
        );
        let frame = geometry::LocalFrame::for_pair(&request);
        let footprint_local: Vec<_> = request.clutter_footprints[0]
            .iter()
            .map(|(lon, lat)| frame.forward(*lat, *lon))
            .collect();
        let footprint_min_x = footprint_local
            .iter()
            .map(|(x, _)| *x)
            .fold(f64::INFINITY, f64::min);
        let footprint_max_y = footprint_local
            .iter()
            .map(|(_, y)| *y)
            .fold(f64::NEG_INFINITY, f64::max);
        let rings = geometry::surface_rings(&request, &frame);

        assert_eq!(rings.len(), 1);
        assert_eq!(rings[0].len(), 5);
        let crop_min_x = rings[0]
            .iter()
            .map(|(x, _)| *x)
            .fold(f64::INFINITY, f64::min);
        let crop_max_y = rings[0]
            .iter()
            .map(|(_, y)| *y)
            .fold(f64::NEG_INFINITY, f64::max);
        // The margin is a floor, not an exact figure: the crop is rounded out
        // to the shared grid so neighbouring requests land on one rectangle.
        // It may therefore be up to a cell larger, but never smaller.
        assert!(
            footprint_min_x - crop_min_x >= 250.0 - 0.01,
            "crop came inside the requested margin"
        );
        assert!(crop_max_y - footprint_max_y >= 250.0 - 0.01);
        assert!(
            footprint_min_x - crop_min_x < 250.0 + 260.0,
            "crop grew by more than one grid cell"
        );
        let bounds = bounds_for_rings(&rings, &frame).expect("crop bounds");
        assert!(bounds.north >= 47.002);
        assert!(bounds.west <= -122.001);
    }

    #[test]
    fn cache_status_is_nonblocking_when_index_locked() {
        let initial_status = super::cache_status();
        let guard = super::INDEX.lock().unwrap();
        // cache_status() must not block or deadlock when INDEX is locked
        let status = super::cache_status();
        assert_eq!(status.indexed_surfaces, initial_status.indexed_surfaces);
        drop(guard);
    }

    #[test]
    fn initialize_cache_index_async_invokes_callback() {
        let (tx, rx) = std::sync::mpsc::channel();
        super::initialize_cache_index_async(move || {
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(std::time::Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn link_solve_cancels_when_cancel_token_set() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let fixture = native_profile_fixture();
        let mut source = fixture.source.clone();
        let mut target = fixture.target.clone();
        source.node_type = crate::graph::models::NodeType::Repeater;
        target.node_type = crate::graph::models::NodeType::Repeater;
        let cancel = Arc::new(AtomicBool::new(true));
        let run = crate::link_solve::LinkSolve {
            cache: None,
            nodes: vec![source.clone(), target.clone()],
            target: None,
            frequency_mhz: 915.0,
            snr_marginal_db: -1_000.0,
            ambient_noise: Default::default(),
            land_cover_config: fixture.land_cover_config.clone(),
            terrain: fixture.terrain.clone(),
            land_cover: fixture.land_cover.clone(),
            population: Arc::new(crate::engine::population::PopulationManager::with_sources(
                Some(fixture.scratch.path().join("population")),
                Vec::new(),
            )),
            lidar_storage: Default::default(),
            population_data_revision: 0,
            propagation_status: "Canceled solve test".into(),
            propagation: Default::default(),
            cancel: Some(cancel.clone()),
            saved_links: None,
        };
        let (sender, receiver) = std::sync::mpsc::channel();
        run.run(sender, crate::jobs::Wake::noop());
        let messages: Vec<_> = receiver.try_iter().collect();
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, crate::jobs::CalcMessage::Finished)),
            "Canceled solve should not send Finished"
        );
        assert!(
            !messages
                .iter()
                .any(|m| matches!(m, crate::jobs::CalcMessage::PartialResult(_))),
            "Canceled solve should not send PartialResult"
        );
    }
}

#[cfg(test)]
mod live_plan {
    use super::unlabeled_request as request;
    use super::*;

    /// End-to-end against the real USGS catalog and octree index. Ignored by
    /// default; run with `--ignored` after touching planning.
    /// Proves the fetch half actually reaches the network and lands on disk.
    ///
    /// Runs entirely in a scratch cache so the real store is neither read nor
    /// written, which also means every tile the plan names is genuinely
    /// missing and the download path is exercised rather than short-circuited.
    #[test]
    #[ignore = "downloads a few real point-cloud tiles"]
    fn prefetch_downloads_missing_tiles_into_the_store() {
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let scratch = std::env::temp_dir().join(format!(
            "ridgecast-prefetch-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&scratch);
        crate::engine::lidar::cache::configure(&scratch);

        let settings = crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            link_corridors: true,
            ..Default::default()
        };
        let requests = vec![request(
            ("a".to_string(), 47.362_215_8, -122.016_665_9),
            ("b".to_string(), 47.362_773_6, -122.050_693_4),
            settings.link_half_width_m,
            Vec::new(),
            &settings,
        )];
        let cancel = Arc::new(AtomicBool::new(false));
        let survey = crate::engine::lidar::plan::plan(&requests, &cancel).expect("plan");
        let dataset = survey.datasets.first().expect("a dataset").clone();
        assert!(
            dataset.cached == 0 && !dataset.missing.is_empty(),
            "a scratch store should hold nothing yet"
        );

        // A handful is enough; these are live downloads.
        let keys: Vec<String> = dataset.missing.iter().take(3).cloned().collect();
        let plan = crate::engine::lidar::plan::TilePlan {
            datasets: vec![crate::engine::lidar::plan::DatasetPlan {
                id: dataset.id.clone(),
                base_url: dataset.base_url.clone(),
                cached: 0,
                missing: keys.clone(),
            }],
            ..survey.clone()
        };
        let mut last = (0, 0);
        let fetched = crate::engine::lidar::plan::prefetch(&plan, &cancel, |progress| {
            last = (progress.done, progress.total)
        })
        .expect("prefetch resolves");

        println!("fetched {fetched} of {} into a scratch store", keys.len());
        assert_eq!(fetched, keys.len(), "every named tile should arrive");
        assert_eq!(
            last,
            (keys.len(), keys.len()),
            "progress must reach its total"
        );
        for key in &keys {
            let path =
                crate::engine::lidar::cache::tile_path(&dataset.base_url, key).expect("valid key");
            assert!(path.is_file(), "{key} was fetched but not stored");
        }

        // Re-planning now sees them, which is the loop the whole design rests
        // on: fetched once, then free.
        let again = crate::engine::lidar::plan::plan(&requests, &cancel).expect("re-plan");
        assert_eq!(
            again.datasets.first().expect("a dataset").cached,
            keys.len(),
            "tiles just fetched should plan as cached"
        );

        let _ = std::fs::remove_dir_all(&scratch);
    }

    #[test]
    #[ignore = "needs network access and RIDGECAST_CACHE_ROOT set to a cache directory"]
    fn plans_a_real_network_without_downloading_point_clouds() {
        // Pointed at a real store through the environment rather than a path
        // baked into the source, so this measures whatever machine runs it.
        let _guard = crate::engine::lidar::cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Ok(root) = std::env::var("RIDGECAST_CACHE_ROOT") else {
            eprintln!("set RIDGECAST_CACHE_ROOT to a cache directory to run this");
            return;
        };
        crate::engine::lidar::cache::configure(std::path::Path::new(&root));
        let settings = crate::engine::propagation::ItmDsmSettings {
            catalog_source_id: None,
            land_cover_blobs: true,
            link_corridors: true,
            ..Default::default()
        };
        let n1 = ("node_1".to_string(), 47.362_215_8, -122.016_665_9);
        let n2 = ("node_2".to_string(), 47.362_773_6, -122.050_693_4);
        let n3 = ("node_3".to_string(), 47.376_053_2, -122.054_041_9);

        let requests = vec![
            request(
                (n1.0.clone(), n1.1, n1.2),
                (n2.0.clone(), n2.1, n2.2),
                settings.link_half_width_m,
                Vec::new(),
                &settings,
            ),
            request(
                (n2.0.clone(), n2.1, n2.2),
                (n3.0.clone(), n3.1, n3.2),
                settings.link_half_width_m,
                Vec::new(),
                &settings,
            ),
            request(
                (n1.0.clone(), n1.1, n1.2),
                (n3.0.clone(), n3.1, n3.2),
                settings.link_half_width_m,
                Vec::new(),
                &settings,
            ),
        ];

        let cancel = Arc::new(AtomicBool::new(false));
        let plan = crate::engine::lidar::plan::plan(&requests, &cancel).expect("plan resolves");
        let mean = crate::engine::lidar::plan::mean_cached_tile_bytes(&plan);
        println!(
            "3 corridors -> {} tiles total, {} cached, {} to download, mean tile {:?} bytes",
            plan.total_tiles(),
            plan.cached_tiles(),
            plan.missing_tiles(),
            mean
        );
        for dataset in &plan.datasets {
            println!(
                "   {}: {} cached, {} missing",
                dataset.id,
                dataset.cached,
                dataset.missing.len()
            );
        }
        assert!(plan.total_tiles() > 0, "three real corridors need tiles");
        assert!(
            plan.bounds.east > plan.bounds.west,
            "the plan must know the ground it covers"
        );

        // Deliberately does not prefetch: this test reads a plan, and
        // fetching "whatever is missing" would make an unbounded download out
        // of a read-only check. The scratch test below covers the fetch, three
        // tiles at a time.
        let mut reports = Vec::new();
        if plan.missing_tiles() == 0 {
            let fetched = crate::engine::lidar::plan::prefetch(&plan, &cancel, |progress| {
                reports.push((progress.done, progress.total))
            })
            .expect("prefetch resolves");
            assert_eq!(fetched, 0, "a fully cached plan must not reach the network");
            assert!(reports.is_empty());
        }

        assert_eq!(
            plan.cached_tiles() + plan.missing_tiles(),
            plan.total_tiles()
        );
    }
}

#[cfg(test)]
pub(crate) fn install_test_thin_link_overlay(
    key: &str,
    scratch_dir: &Path,
    center_lat: f64,
    center_lon: f64,
    bearing_deg: f64,
    length_m: usize,
    width_m: usize,
) -> impl Drop + use<> {
    tests::install_test_thin_link_overlay_inner(
        key,
        scratch_dir,
        center_lat,
        center_lon,
        bearing_deg,
        length_m,
        width_m,
    )
}

#[cfg(test)]
pub(crate) fn install_test_ordered_display_overlay(
    key: &str,
    scratch_dir: &Path,
    center: (f64, f64),
    supplied_fallback: Option<bool>,
) -> impl Drop + use<> {
    let cleanup = tests::install_test_thin_link_overlay_inner(
        key,
        scratch_dir,
        center.0,
        center.1,
        40.0,
        4000,
        7,
    );
    let mut overlay = (**SURFACES.lock().unwrap().get(key).as_ref().unwrap()).clone();
    overlay.source_order = vec![SurfaceProduct::Native(0)];
    if let Some(supplied) = supplied_fallback {
        if supplied {
            use crate::engine::local_raster::{
                LocalRaster, LocalRasterSource, RasterRole, RasterSnapshot,
            };
            let (south, west) = overlay.frame.inverse(-4000.0, -4000.0);
            let (north, east) = overlay.frame.inverse(4000.0, 4000.0);
            let bounds = crate::engine::terrain::RasterBounds {
                west,
                south,
                east,
                north,
            };
            let raster = |height, role| {
                RasterSnapshot::new(LocalRaster {
                    source: LocalRasterSource {
                        sha256: "display-fallback".into(),
                        name: "National fallback".into(),
                        original_path: PathBuf::new(),
                        cached_path: PathBuf::new(),
                        bounds,
                        width: 3,
                        height: 3,
                        enabled: true,
                        vertical_units: "metres".into(),
                        vertical_datum: "fixture".into(),
                        vertical_offset_m: 0.0,
                        role,
                    },
                    tile: Arc::new(crate::engine::terrain::TerrainTile::from_dense(
                        bounds,
                        3,
                        3,
                        vec![height; 9],
                    )),
                })
            };
            overlay.local_surfaces.push(FrozenLocalSurface {
                priority: 0,
                pair: None,
                height: raster(30.0, RasterRole::ObstructionHeight),
                ground: Some(raster(100.0, RasterRole::SurfaceDtm)),
                leases: Vec::new(),
            });
            overlay.source_order.push(SurfaceProduct::Supplied(0));
            overlay.bounds = GeoBounds {
                west,
                south,
                east,
                north,
            };
        } else {
            let mut raster = overlay.obstruction[0].clone();
            raster.levels.fill(geometry::quantize_obstruction(30.0));
            overlay.obstruction.push(raster);
            overlay.ground.push(overlay.ground[0].clone());
            overlay.support.push(overlay.support[0].clone());
            overlay.source_order.push(SurfaceProduct::Native(1));
        }
    }
    SURFACES
        .lock()
        .unwrap()
        .insert(key.into(), Arc::new(overlay.with_ordering_digest()));
    cleanup
}

#[cfg(test)]
pub(crate) fn install_test_disk_only_display_fixture() -> (GeoBounds, impl Drop) {
    tests::disk_only_display_fixture()
}

#[cfg(test)]
pub(crate) fn install_test_display_blob_overlay(
    key: &str,
    center_lat: f64,
    center_lon: f64,
) -> impl Drop + use<> {
    let mut overlay = (*tests::grid_overlay(101, 101, vec![30.0; 101 * 101])).clone();
    // Leave a hole wider than the shading kernel to exercise link fallback.
    for row in 45..56 {
        for column in 45..56 {
            overlay.obstruction[0].levels[row * 101 + column] = geometry::OBSTRUCTION_NODATA;
        }
    }
    overlay.frame = geometry::LocalFrame::centered(center_lat, center_lon);
    let (south, west) = overlay.frame.inverse(-51.0, -51.0);
    let (north, east) = overlay.frame.inverse(51.0, 51.0);
    overlay.bounds = GeoBounds {
        west,
        south,
        east,
        north,
    };
    overlay.request_kind = Some(SurfaceRequestKind::Blob);
    SURFACES
        .lock()
        .unwrap()
        .insert(key.into(), Arc::new(overlay.with_ordering_digest()));
    tests::TestSurfaceCleanup(key.into())
}
