//! Prepared-surface manifests, plane encoding, and disk publication.

use super::context::ResultSourceReport;
use super::coverage_geometry::bounds_for_rasters;
use super::overlay::{GeoBounds, PreparedOverlay, SurfaceProduct};
use super::preparation::PreparationFailure;
use super::requests::SurfaceRequestKind;
use super::{ALGORITHM_VERSION, SupportSummary, memory, remote};
use crate::engine::lidar::report::PreparationReport;
use crate::engine::lidar::{
    PairRequest, SurfaceError, SurfaceErrorCode, cache, geometry, surface as surface_extract,
};
use crate::engine::propagation::DsmSource;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

/// On-disk layout of a prepared surface directory.
///
/// Version 6 corrects ground registration while retaining support, source
/// failures and frozen selection identities. Older derived caches are misses;
/// cached raw LAZ inputs remain reusable.
pub(super) const SURFACE_FORMAT: u32 = 6;
pub(super) static PUBLICATION_LOCK: RwLock<()> = RwLock::new(());
pub(super) static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(0);
/// Footprint areas (m^2) used to split a surface's disk bytes between link corridors, node
/// blobs and the extra context margin. All zero for manifests that predate attribution.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(super) struct CoverageAttribution {
    pub(super) link_area_m2: f64,
    pub(super) blob_area_m2: f64,
    pub(super) context_area_m2: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct SurfaceManifest {
    pub(super) format: u32,
    pub(super) origin_lat: f64,
    pub(super) origin_lon: f64,
    /// Bearing the frame's axes are turned to, in radians clockwise from north.
    /// Surfaces written before link corridors were path-aligned are north-up and
    /// omit it, so it defaults to zero — which is exactly the frame they were
    /// built in.
    #[serde(default)]
    pub(super) bearing_rad: f64,
    pub(super) resolution_m: f64,
    pub(super) source_details: Vec<surface_extract::SourceDetail>,
    pub(super) product_identity: [u8; 32],
    pub(super) acquisition_ids: Vec<String>,
    /// Fraction of required corridor/footprint probes covered by LiDAR. Older
    /// complete-only caches omit this, so it remains optional on read.
    #[serde(default)]
    pub(super) lidar_coverage_fraction: Option<f64>,
    #[serde(default)]
    pub(super) catalog_complete: bool,
    #[serde(default)]
    pub(super) preparation_report: PreparationReport,
    /// Height-above-ground rasters, and the decimated bare earth aligned with
    /// them. Read back in lockstep, so the two lists are the same length.
    pub(super) obstruction_files: Vec<String>,
    pub(super) ground_files: Vec<String>,
    /// Diagnostic return-density planes aligned with `obstruction_files`.
    /// Surfaces built before this metadata was stored omit them.
    #[serde(default)]
    pub(super) density_files: Vec<String>,
    pub(super) support_files: Vec<String>,
    pub(super) support_summary: SupportSummary,
    #[serde(default)]
    pub(super) supplied_surfaces: Vec<remote::SuppliedManifest>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) source_order: Vec<SurfaceProduct>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) remote_selection: Option<[u8; 32]>,
    #[serde(default)]
    pub(super) dsm_source: Option<DsmSource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) catalog_source_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) catalog_revision: Option<[u8; 32]>,
    #[serde(default)]
    pub(super) coverage_ring: Vec<(f64, f64)>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) coverage_rings: Vec<Vec<(f64, f64)>>,
    #[serde(default)]
    pub(super) request_kind: Option<SurfaceRequestKind>,
    #[serde(default)]
    pub(super) attribution: CoverageAttribution,
    #[serde(default)]
    pub(super) bounds: Option<GeoBounds>,
    /// Persisted ordering digest and content fingerprint so preflight checks can
    /// validate node surface revisions without decoding and hashing every raster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) ordering_digest: Option<[u8; 32]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) fingerprint: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) payload_identity: Option<[u8; 32]>,
}
#[derive(Default)]
pub(super) struct WrittenSurfacePlanes {
    pub(super) obstruction_files: Vec<String>,
    pub(super) ground_files: Vec<String>,
    pub(super) density_files: Vec<String>,
    pub(super) support_files: Vec<String>,
    pub(super) support_summary: SupportSummary,
}
/// Where one tile's planes go in a staging directory. `prefix` is unique per build so generation
/// names never collide with planes a reader still holds.
pub(super) struct PlaneGeneration<'a> {
    pub(super) directory: &'a Path,
    pub(super) prefix: &'a str,
    pub(super) acquisition: usize,
    pub(super) tile: usize,
}
impl WrittenSurfacePlanes {
    /// Writes one tile's obstruction, decimated ground, density and support planes and records
    /// their names. The four lists stay index-aligned, as the loader reads them positionally.
    /// Runs as a CPU stage so it counts against the build's CPU concurrency.
    pub(super) fn write_pair(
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
pub(super) fn write_surface_manifest(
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
impl SurfaceManifest {
    /// Sanity-checks everything read from disk (frame, resolution, size caps, coordinates, and
    /// that `product_identity` matches the recorded selection) so a corrupt or tampered manifest
    /// is a cache miss rather than a panic or an unbounded allocation.
    pub(super) fn valid_selection(&self) -> bool {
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
    pub(super) fn selection_identity(&self) -> [u8; 32] {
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
    pub(super) fn payload_file_identity(&self, directory: &Path) -> Option<[u8; 32]> {
        self.payload_file_identity_if(directory, &|| true)
    }

    pub(super) fn payload_file_identity_if(
        &self,
        directory: &Path,
        current: &impl Fn() -> bool,
    ) -> Option<[u8; 32]> {
        use sha2::{Digest, Sha256};
        let mut digest = Sha256::new();
        for name in self.files() {
            if !current() || !valid_surface_filename(name) {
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

    pub(super) fn files(&self) -> impl Iterator<Item = &str> {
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
pub(super) fn publish_surface(
    temporary: &Path,
    directory: &Path,
    cancel: &AtomicBool,
    check_cancel: &(impl Fn() -> Result<(), SurfaceError> + Sync),
) -> Result<PreparedOverlay, PreparationFailure> {
    publish_surface_with_recovery(temporary, directory, cancel, check_cancel, false)
}

pub(super) fn publish_surface_with_recovery(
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
        let previous_useful = surface_extract::memory::with_available(remaining, || {
            load_surface_unlocked(directory, &Arc::new(AtomicBool::new(false)))
        })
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
pub(super) fn load_surface(directory: &Path) -> Option<PreparedOverlay> {
    load_surface_cancellable(directory, &Arc::new(AtomicBool::new(false)))
}

pub(super) fn load_surface_cancellable(
    directory: &Path,
    cancel: &Arc<AtomicBool>,
) -> Option<PreparedOverlay> {
    if cancel.load(Ordering::Relaxed) {
        return None;
    }
    let _publication = PUBLICATION_LOCK.read().unwrap_or_else(|e| e.into_inner());
    load_surface_unlocked(directory, cancel)
}

/// Reads a manifest of at most 64 MiB, refusing it when parsing could exceed the memory
/// allowance. The file must not grow while being read.
pub(super) fn read_manifest_bytes(path: &Path) -> Option<Vec<u8>> {
    use std::io::Read;
    let mut file = crate::offline_verification::open_source(path).ok()?;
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
fn load_surface_unlocked(directory: &Path, cancel: &Arc<AtomicBool>) -> Option<PreparedOverlay> {
    let current = || !cancel.load(Ordering::Relaxed);
    current().then_some(())?;
    let disk_identity = crate::engine::link_cache::metadata_inventory(directory, &current);
    if !current() {
        return None;
    }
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
        resolution_m: None,
        cancel: Arc::clone(cancel),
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
            &current,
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
            &current,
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
        if !current() {
            return None;
        }
        let plane = surface_extract::memory::with_available(remaining, || {
            geometry::read_support_raster(&directory.join(file), raster)
        })
        .ok()?;
        remaining = remaining.checked_sub(memory::capacity(&plane.cells))?;
        support.push(plane);
    }
    let mut support_summary = SupportSummary::default();
    for (support, obstruction) in support.iter().zip(&obstruction) {
        if !current() {
            return None;
        }
        support_summary.add_raster(support, obstruction);
    }
    if support_summary != manifest.support_summary {
        return None;
    }
    let density = surface_extract::memory::with_available(remaining, || {
        load_density_rasters(
            directory,
            &manifest.density_files,
            manifest.resolution_m,
            &current,
        )
    })
    // A density plane that fails to decode is not a reason to lose the surface:
    // the obstruction heights are still good, and every sample simply falls
    // back to its categorical density.
    .unwrap_or_default();
    if !current() {
        return None;
    }
    let frame = geometry::LocalFrame::aligned(
        manifest.origin_lat,
        manifest.origin_lon,
        manifest.bearing_rad,
    );
    let bounds = manifest
        .bounds
        .or_else(|| bounds_for_rasters(&obstruction, &frame))?;
    crate::offline_verification::surface_files(
        std::iter::once(manifest_path)
            .chain(
                manifest
                    .files()
                    .filter(|name| {
                        !density.is_empty() || !manifest.density_files.iter().any(|f| f == name)
                    })
                    .map(|name| directory.join(name)),
            )
            .chain(supplied_surfaces.iter().flat_map(|surface| {
                std::iter::once(&surface.height)
                    .chain(&surface.ground)
                    .map(|s| s.source.cached_path.clone())
            })),
    );
    let disk_identity = disk_identity
        .filter(|identity| {
            crate::engine::link_cache::metadata_inventory(directory, &current) == Some(*identity)
        })
        .map(|identity| (directory.to_path_buf(), identity));
    if !current() {
        return None;
    }
    PreparedOverlay {
        local_surfaces: supplied_surfaces,
        source_order: manifest.source_order,
        public_fallback: None,
        source_details: manifest.source_details,
        ordering_digest: [0; 32],
        fingerprint: 0,
        remote_selection: manifest.remote_selection,
        disk_identity,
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
    .with_ordering_digest_if(&current)
}

/// Classifies a request as link or blob and splits its footprint area into the part the answer
/// depends on and the surrounding context margin (link corridor or blob vs. the rest).
pub(super) fn surface_attribution(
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
    current: &impl Fn() -> bool,
    read: impl Fn(&Path) -> crate::engine::lidar::SurfaceResult<T>,
    bytes: impl Fn(&T) -> u64,
) -> Option<Vec<T>> {
    let mut planes = Vec::new();
    planes.try_reserve_exact(files.len()).ok()?;
    let mut remaining =
        surface_extract::memory::available().checked_sub(memory::capacity(&planes))?;
    for file in files {
        if !current() {
            return None;
        }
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
    current: &impl Fn() -> bool,
) -> Option<Vec<geometry::Raster>> {
    load_planes(
        directory,
        files,
        current,
        |path| geometry::read_raster(path, resolution_m),
        |r| memory::capacity(&r.values),
    )
}
fn load_obstruction_rasters(
    directory: &Path,
    files: &[String],
    resolution_m: f64,
    current: &impl Fn() -> bool,
) -> Option<Vec<geometry::ObstructionRaster>> {
    load_planes(
        directory,
        files,
        current,
        |path| geometry::read_obstruction_raster(path, resolution_m),
        |r| memory::capacity(&r.levels),
    )
}
fn load_density_rasters(
    directory: &Path,
    files: &[String],
    resolution_m: f64,
    current: &impl Fn() -> bool,
) -> Option<Vec<geometry::DensityRaster>> {
    load_planes(
        directory,
        files,
        current,
        |path| geometry::read_density_raster(path, resolution_m),
        |r| memory::capacity(&r.percent),
    )
}
/// Total bytes of the files directly in `directory` (a surface directory is flat).
pub(super) fn directory_size(directory: &Path) -> u64 {
    directory_size_if(directory, &|| true).expect("unconditional walk cannot be cancelled")
}

pub(super) fn directory_size_if(directory: &Path, current: &impl Fn() -> bool) -> Option<u64> {
    current().then_some(())?;
    let mut bytes = 0;
    if let Ok(entries) = std::fs::read_dir(directory) {
        for entry in entries {
            current().then_some(())?;
            if let Ok(entry) = entry
                && let Ok(metadata) = entry.metadata()
                && metadata.is_file()
            {
                bytes += metadata.len();
            }
        }
    }
    current().then_some(bytes)
}
/// Removes a build's staging directory on drop, including on early error and cancellation.
pub(super) struct TemporaryDirectory(pub(super) PathBuf);

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
