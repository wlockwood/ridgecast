//! Decoded obstruction overlays, sampling, and ordering.

use super::coverage_geometry::{
    bounds_for_rings, geo_bounds_area, multipart_coverage, ring_to_wgs84,
};
use super::publication::CoverageAttribution;
use super::requests::SurfaceRequestKind;
use super::{SupportDiagnostic, SupportRejection, SupportSummary, memory, support};
use crate::engine::lidar::report::PreparationReport;
use crate::engine::lidar::{PairRequest, geometry, surface as surface_extract};
use crate::engine::propagation::{DsmSource, GroundPolicy};
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::Arc;

// A single native plane can be much larger than a worker cancellation interval.
// Keep the byte stream identical, including little-endian float and support encoding.
fn hash_chunks<T>(
    cells: &[T],
    current: &impl Fn() -> bool,
    mut update: impl FnMut(&[T]),
) -> Option<()> {
    for chunk in cells.chunks(16 * 1024) {
        current().then_some(())?;
        update(chunk);
    }
    Some(())
}

#[cfg(test)]
thread_local! {
    pub(super) static ORDERING_PAYLOAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static FINGERPRINT_PAYLOAD_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Supplied registered DSM/DTM rasters, not classified native point returns.
#[derive(Clone, Debug)]
pub(super) struct FrozenLocalSurface {
    pub(super) priority: usize,
    pub(super) pair: Option<crate::engine::local_raster::LocalSurfacePair>,
    pub(super) height: crate::engine::local_raster::RasterSnapshot,
    pub(super) ground: Option<crate::engine::local_raster::RasterSnapshot>,
    pub(super) leases: Vec<Arc<crate::engine::disk_cache::CacheLease>>,
}

/// Snapshots the enabled supplied DSM/DTM pairs in priority (list) order. Pairs whose derived
/// height raster is not registered are skipped; a missing DTM only drops the elevation readout.
/// Called when a calculation captures its settings, so later edits cannot change its surfaces.
pub(super) fn frozen_local_surfaces(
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
            let cold = crate::offline_verification::local_surfaces();
            let store = cold
                .as_deref()
                .unwrap_or(&crate::engine::local_raster::SURFACE_RASTERS);
            let height = store.snapshot(pair.derived.as_ref()?)?;
            let ground = store.snapshot(&pair.dtm);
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
    pub(super) local_surfaces: Vec<FrozenLocalSurface>,
    pub(super) source_order: Vec<SurfaceProduct>,
    pub(super) public_fallback: Option<Arc<PreparedOverlay>>,
    pub(super) frame: geometry::LocalFrame,
    pub(super) bounds: GeoBounds,
    pub(super) dsm_source: Option<DsmSource>,
    pub(super) catalog_source_id: Option<String>,
    pub(super) catalog_revision: Option<[u8; 32]>,
    pub(super) resolution_m: f64,
    /// Closed WGS84 `(lon, lat)` ring of the area actually prepared. Older
    /// manifests omit this and remain usable by exact key, but cannot satisfy
    /// a different request through spatial reuse.
    pub(super) coverage_ring: Vec<(f64, f64)>,
    /// Complete footprint for multi-part products. Empty for legacy and
    /// single-ring products, whose footprint remains `coverage_ring`.
    pub(super) coverage_rings: Vec<Vec<(f64, f64)>>,
    pub(super) request_kind: Option<SurfaceRequestKind>,
    pub(super) attribution: CoverageAttribution,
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
    pub(super) obstruction: Vec<geometry::ObstructionRaster>,
    pub(super) ground: Vec<geometry::Raster>,
    /// Diagnostic LiDAR return density aligned with `obstruction`. Empty for a
    /// surface built before this metadata was stored. RF attenuation continues
    /// to use categorical land-cover density.
    pub(super) density: Vec<geometry::DensityRaster>,
    pub(super) support: Vec<geometry::SupportRaster>,
    pub(super) support_summary: SupportSummary,
    pub(super) acquisition_ids: Vec<String>,
    pub(super) catalog_complete: bool,
    pub(super) catalog_footprint_fraction: Option<f64>,
    pub(super) preparation_report: PreparationReport,
    pub(super) source_details: Vec<surface_extract::SourceDetail>,
    /// Computed while decoding on a worker, before publication. Ordering never
    /// walks raster payloads, including on map hover.
    pub(super) ordering_digest: [u8; 32],
    /// Finalized with the private immutable payload before sharing any Arc.
    pub(super) fingerprint: u64,
    pub(super) remote_selection: Option<[u8; 32]>,
    /// Disk generation actually decoded, checked before persisting RF results.
    pub(super) disk_identity: Option<(PathBuf, [u8; 32])>,
}

/// Per-cell precedence across supplied numeric products and native point planes.
/// Empty ordering retains the legacy authored-raster precedence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum SurfaceProduct {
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
pub(super) enum ReusePolicy {
    Complete,
    Partial,
}
impl ReusePolicy {
    pub(super) fn online() -> Self {
        if crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        {
            Self::Partial
        } else {
            Self::Complete
        }
    }
    pub(super) fn accepts(self, surface: &PreparedOverlay) -> bool {
        matches!(self, Self::Partial)
            || (surface.catalog_complete && surface.preparation_report.complete())
    }
}

impl PreparedOverlay {
    pub(super) fn product_diagnostic(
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
    pub(super) fn with_fingerprint(mut self) -> Self {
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
    pub(super) fn with_ordering_digest(self) -> Self {
        self.with_ordering_digest_if(&|| true)
            .expect("unconditional digest cannot be cancelled")
    }

    pub(super) fn with_ordering_digest_if(mut self, current: &impl Fn() -> bool) -> Option<Self> {
        use sha2::{Digest, Sha256};
        current().then_some(())?;
        #[cfg(test)]
        ORDERING_PAYLOAD_READS.with(|reads| reads.set(reads.get() + 1));
        let mut hash = Sha256::new();
        macro_rules! plane {
            ($raster:expr) => {{
                current().then_some(())?;
                let raster = $raster;
                hash.update((raster.width as u64).to_le_bytes());
                hash.update((raster.height as u64).to_le_bytes());
                hash.update(raster.origin_x.to_le_bytes());
                hash.update(raster.origin_y.to_le_bytes());
                hash.update(raster.resolution_m.to_le_bytes());
            }};
        }
        for local in &self.local_surfaces {
            current().then_some(())?;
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
            hash_chunks(&raster.levels, current, |bytes| hash.update(bytes))?;
        }
        hash.update((self.density.len() as u64).to_le_bytes());
        for raster in &self.density {
            plane!(raster);
            hash_chunks(&raster.percent, current, |bytes| hash.update(bytes))?;
        }
        hash.update((self.ground.len() as u64).to_le_bytes());
        for raster in &self.ground {
            plane!(raster);
            hash_chunks(&raster.values, current, |values| {
                for value in values {
                    hash.update(value.to_le_bytes());
                }
            })?;
        }
        hash.update((self.support.len() as u64).to_le_bytes());
        for raster in &self.support {
            plane!(raster);
            hash_chunks(&raster.cells, current, |cells| {
                for cell in cells {
                    hash.update(cell.to_bytes());
                }
            })?;
        }
        current().then_some(())?;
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
        self.fingerprint = self.compute_fingerprint_if(current)?;
        Some(self)
    }

    pub fn bounds(&self) -> GeoBounds {
        self.bounds
    }

    pub(super) fn cache_fingerprint(&self) -> u64 {
        self.fingerprint
    }

    pub(super) fn compute_fingerprint(&self) -> u64 {
        self.compute_fingerprint_if(&|| true)
            .expect("unconditional fingerprint cannot be cancelled")
    }

    fn compute_fingerprint_if(&self, current: &impl Fn() -> bool) -> Option<u64> {
        current().then_some(())?;
        #[cfg(test)]
        if !self.obstruction.is_empty() || !self.ground.is_empty() {
            FINGERPRINT_PAYLOAD_READS.with(|reads| reads.set(reads.get() + 1));
        }
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(self.ordering_digest);
        for local in &self.local_surfaces {
            current().then_some(())?;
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
            current().then_some(())?;
            hash.update(crate::engine::coverage_cache::stable_digest(&(
                raster.width as u64,
                raster.height as u64,
                raster.origin_x.to_bits(),
                raster.origin_y.to_bits(),
                raster.resolution_m.to_bits(),
            )));
            hash_chunks(&raster.levels, current, |bytes| hash.update(bytes))?;
        }
        for raster in &self.ground {
            current().then_some(())?;
            hash.update(crate::engine::coverage_cache::stable_digest(&(
                raster.width as u64,
                raster.height as u64,
                raster.origin_x.to_bits(),
                raster.origin_y.to_bits(),
                raster.resolution_m.to_bits(),
            )));
            hash_chunks(&raster.values, current, |values| {
                for value in values {
                    hash.update(value.to_le_bytes());
                }
            })?;
        }
        current().then_some(())?;
        let bytes = hash.finalize();
        Some(u64::from_le_bytes(
            bytes[..8].try_into().expect("digest has eight bytes"),
        ))
    }

    pub fn has_local_surfaces(&self) -> bool {
        !self.local_surfaces.is_empty()
    }

    /// Follows any local wrapper down to the underlying native surface overlay.
    pub(super) fn native_surface(&self) -> &PreparedOverlay {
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

    pub(super) fn raster_uses_thin_splat(
        obstruction: &geometry::ObstructionRaster,
        pixel_m: f64,
    ) -> bool {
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
    pub(super) fn visit_thin_raster_bins_for<T>(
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
    pub(super) fn diagnostic_at(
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

    pub(super) fn support_at(
        &self,
        lat: f64,
        lon: f64,
        policy: GroundPolicy,
    ) -> Option<SupportDiagnostic> {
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

    pub(super) fn decoded_bytes(&self) -> u64 {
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
    pub(super) fn longitude_width(self) -> f64 {
        if self.east - self.west >= 360.0 {
            360.0
        } else {
            (self.east - self.west).rem_euclid(360.0)
        }
    }
    /// Antimeridian-aware overlap test (touching edges count as overlap).
    pub fn intersects(self, other: Self) -> bool {
        let offset = (other.west - self.west).rem_euclid(360.0);
        let width = self.longitude_width();
        let other_width = other.longitude_width();
        self.south <= other.north
            && self.north >= other.south
            && (offset <= width || offset + other_width >= 360.0)
    }
    /// True when `other` lies wholly inside `self`, with a 1e-10 degree slack on the east edge.
    pub(super) fn contains(self, other: Self) -> bool {
        self.south <= other.south
            && self.north >= other.north
            && (self.longitude_width() >= 360.0
                || (other.west - self.west).rem_euclid(360.0) + other.longitude_width()
                    <= self.longitude_width() + 1e-10)
    }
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
pub(super) fn order_display_overlays(overlays: &mut [Arc<PreparedOverlay>]) {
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
pub(super) fn overlay_order(a: &PreparedOverlay, b: &PreparedOverlay) -> std::cmp::Ordering {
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

pub(super) fn order_overlays(overlays: &mut Vec<Arc<PreparedOverlay>>) {
    overlays.sort_by(|a, b| overlay_order(a, b));
    overlays.dedup_by(|a, b| Arc::ptr_eq(a, b));
}

/// Preserve the composition boundary's stable precedence without cloning an
/// already ordered overlay list. Adjacent repeated Arcs use the existing
/// deduplication path as well.
pub(super) fn ordered_overlays(
    overlays: &[Arc<PreparedOverlay>],
) -> Cow<'_, [Arc<PreparedOverlay>]> {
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

pub(super) fn same_prepared_area(a: &PreparedOverlay, b: &PreparedOverlay) -> bool {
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
/// Wraps the frozen supplied rasters that intersect the request into a pixel-free overlay, or
/// `None` when none do. Its ordering digest XORs the raster digests (eager identities), so
/// building it never reads pixels. Callers attach the native `public_fallback` afterwards.
pub(super) fn local_overlay(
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
    crate::offline_verification::surface_files(local_surfaces.iter().flat_map(|surface| {
        std::iter::once(&surface.height)
            .chain(&surface.ground)
            .map(|s| s.source.cached_path.clone())
    }));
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
