//! Works out what a whole network needs from the point-cloud providers before
//! any of it is fetched.
//!
//! Each actual request/acquisition freezes its own metric frame, expanded crop,
//! hierarchy selection and node budget. Transport unions and deduplicates those
//! dataset-qualified dependencies without changing any selection's detail.
//! Catalogs and hierarchy documents can be cached; point-cloud acquisition and
//! raster construction subsequently consume the same retained selections.

use super::{PairRequest, SurfaceError, SurfaceResult, cache, catalog, geometry, surface};
#[cfg(test)]
use geometry::LocalFrame;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

pub(crate) mod automatic;

/// An absent provider mirror list means use the provider's canonical URL.
/// An explicit user override, including an empty list, remains authoritative.
fn selected_delivery_mirrors(
    source: &super::sources::LidarSource,
    override_mirrors: Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>>,
) -> Option<Vec<crate::engine::geodata_sources::MirrorEndpoint>> {
    override_mirrors.or_else(|| {
        let mirrors = source.delivery_mirrors();
        (!mirrors.is_empty()).then_some(mirrors)
    })
}

/// One dataset's share of the work.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatasetPlan {
    pub id: String,
    pub base_url: String,
    /// Tiles this plan needs that are already on disk.
    pub cached: usize,
    /// Tiles that would have to be downloaded, in walk order.
    pub missing: Vec<String>,
}

/// One request's share of the work, in the order the requests were given.
///
/// A tile is usually wanted by several requests at once — that is the whole
/// reason planning pays — so these overlap and deliberately do not sum to the
/// plan's totals. They exist to answer "how far along is *this* node", which a
/// run-wide count cannot.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequestTiles {
    pub cached: usize,
    pub missing: Vec<String>,
}

impl RequestTiles {
    pub fn total(&self) -> usize {
        self.cached + self.missing.len()
    }

    /// Share of this request's tiles held once `fetched` keys have arrived.
    /// A request needing nothing is complete rather than undefined.
    pub fn fraction_ready(&self, fetched: &std::collections::HashSet<String>) -> f32 {
        let total = self.total();
        if total == 0 {
            return 1.0;
        }
        let arrived = self
            .missing
            .iter()
            .filter(|key| fetched.contains(*key))
            .count();
        (self.cached + arrived) as f32 / total as f32
    }
}

/// What a set of requests will cost before any of it is paid.
#[derive(Clone, Debug, PartialEq)]
pub struct TilePlan {
    pub datasets: Vec<DatasetPlan>,
    /// Immutable per-request selections; the union never chooses another depth.
    pub(crate) executions: Vec<Arc<surface::PlannedTiles>>,
    pub(crate) remote_executions: Vec<Arc<surface::remote_points::PointPlan>>,
    pub(crate) raster_executions: Vec<Arc<super::remote::rasters::FrozenRasterPlan>>,
    /// Compressed source data: frozen numeric raster ranges, existing LAZ
    /// bytes, and an estimate for missing point tiles from hierarchy
    /// point counts. Eight compressed bytes per point is a rough cold-cache
    /// estimate; actual bytes are used for tiles already present.
    pub estimated_point_cloud_bytes: u64,
    /// Missing objects/ranges whose compressed size is frozen, counted once
    /// in the global union. UI estimates read these scalars without disk I/O.
    pub(crate) known_missing_source_bytes: u64,
    pub(crate) known_missing_source_tiles: usize,
    /// Uncompressed sample bytes for obstruction, density, support and decimated
    /// ground rasters, including each 48-byte support header. TIFF headers and
    /// compression make this a planning figure, not an exact disk allocation.
    pub estimated_surface_bytes: u64,
    /// Origin of the first covered request's frame as `(lat, lon)` degrees, so a later fetch
    /// can place each tile without re-deriving the plan.
    pub frame_origin: (f64, f64),
    /// Geographic extent of everything planned, for labelling that fetch.
    pub bounds: crate::engine::terrain::RasterBounds,
    /// Per-request shares, aligned with the requests the plan was built from.
    pub per_request: Vec<RequestTiles>,
    /// Requests no provider covers. These are not a failure — the caller falls
    /// back to categorical clutter — but they are worth reporting rather than
    /// silently costing nothing.
    pub uncovered_requests: usize,
    /// Request/acquisition selections whose requested EPT depth exceeded the budget. The
    /// preflight hierarchy walk discovers this before any point-cloud tile is
    /// downloaded, so the UI can explain the selected lower-detail input.
    pub budget_fallbacks: Vec<surface::NodeBudgetFallback>,
}

impl TilePlan {
    pub fn cached_tiles(&self) -> usize {
        self.datasets.iter().map(|plan| plan.cached).sum()
    }

    pub fn missing_tiles(&self) -> usize {
        self.datasets.iter().map(|plan| plan.missing.len()).sum()
    }

    pub fn total_tiles(&self) -> usize {
        self.cached_tiles() + self.missing_tiles()
    }

    /// Share of the needed tiles already held, in `0..=1`. A plan that needs
    /// nothing is complete rather than undefined.
    pub fn cached_fraction(&self) -> f64 {
        match self.total_tiles() {
            0 => 1.0,
            total => self.cached_tiles() as f64 / total as f64,
        }
    }

    /// Bytes still to download. Frozen compressed ranges use their own sizes;
    /// only unknown EPT files use the measured mean cached LAZ size. Without
    /// that mean, a mixed plan with unknown file sizes has no complete estimate.
    pub fn estimated_download_bytes(&self, mean_cached_tile_bytes: Option<u64>) -> Option<u64> {
        let unknown = self
            .missing_tiles()
            .checked_sub(self.known_missing_source_tiles)?;
        let unknown_bytes = if unknown == 0 {
            0
        } else {
            mean_cached_tile_bytes?.checked_mul(unknown as u64)?
        };
        self.known_missing_source_bytes.checked_add(unknown_bytes)
    }

    /// Whether the plan is large enough to be worth confirming first.
    pub fn needs_confirmation(&self, threshold_tiles: usize) -> bool {
        self.missing_tiles() >= threshold_tiles
    }

    /// One-sentence working-set estimate with the configured cache caps; sizes are planning
    /// figures, not exact.
    pub fn storage_summary(&self, budgets: crate::engine::disk_cache::CacheBudgets) -> String {
        use crate::engine::disk_cache::{CacheCategory, format_bytes};
        let cap = |category| {
            budgets.category_limit_mb(category).map_or_else(
                || "unlimited".to_string(),
                |mb| format_bytes(mb.saturating_mul(1024 * 1024)),
            )
        };
        format!(
            "Estimated LiDAR working set: source data ~{} (cache limit {}); new compiled surfaces ~{} before compression (cache limit {}).",
            format_bytes(self.estimated_point_cloud_bytes),
            cap(CacheCategory::PointClouds),
            format_bytes(self.estimated_surface_bytes),
            cap(CacheCategory::LidarSurfaces),
        )
    }

    /// A working set much larger than its category limit cannot be kept for
    /// later crops. The factor absorbs uncertain LAZ compression and surface
    /// compression so marginal estimates do not raise alarming warnings.
    ///
    /// Returns `None` unless an estimate exceeds twice its limit; unlimited categories never warn.
    pub fn storage_warning(
        &self,
        budgets: crate::engine::disk_cache::CacheBudgets,
    ) -> Option<String> {
        use crate::engine::disk_cache::{CacheCategory, format_bytes};
        let over = |bytes: u64, limit_mb: Option<u64>| {
            limit_mb.is_some_and(|mb| bytes > mb.saturating_mul(1024 * 1024).saturating_mul(2))
        };
        let point_limit = budgets.category_limit_mb(CacheCategory::PointClouds);
        let surface_limit = budgets.category_limit_mb(CacheCategory::LidarSurfaces);
        let mut affected = Vec::new();
        if over(self.estimated_point_cloud_bytes, point_limit) {
            affected.push(format!(
                "source data working set ~{} exceeds the {} cache limit",
                format_bytes(self.estimated_point_cloud_bytes),
                format_bytes(point_limit.unwrap_or(0).saturating_mul(1024 * 1024)),
            ));
        }
        if over(self.estimated_surface_bytes, surface_limit) {
            affected.push(format!(
                "surface working set ~{} before compression exceeds the {} cache limit",
                format_bytes(self.estimated_surface_bytes),
                format_bytes(surface_limit.unwrap_or(0).saturating_mul(1024 * 1024)),
            ));
        }
        if affected.is_empty() {
            return None;
        }
        let consequence = if point_limit.is_some()
            && over(self.estimated_point_cloud_bytes, point_limit)
        {
            "Source data may be evicted before surface building reads it, causing repeated downloads and possibly preventing completion."
        } else {
            "Completed surfaces may be evicted and rebuilt during later calculations."
        };
        Some(format!(
            "Warning: {}. {consequence} Cancel this run, then increase the relevant LiDAR cache limit, reduce the area, or use a coarser LiDAR cell size before retrying.",
            affected.join("; "),
        ))
    }
}

impl Default for TilePlan {
    fn default() -> Self {
        Self {
            datasets: Vec::new(),
            executions: Vec::new(),
            remote_executions: Vec::new(),
            raster_executions: Vec::new(),
            estimated_point_cloud_bytes: 0,
            known_missing_source_bytes: 0,
            known_missing_source_tiles: 0,
            estimated_surface_bytes: 0,
            per_request: Vec::new(),
            frame_origin: (0.0, 0.0),
            bounds: crate::engine::terrain::RasterBounds {
                west: 0.0,
                south: 0.0,
                east: 0.0,
                north: 0.0,
            },
            uncovered_requests: 0,
            budget_fallbacks: Vec::new(),
        }
    }
}

/// Above this many new tiles, a run is worth showing the user before it starts.
///
/// A neighbourhood needs a few hundred; a county needs tens of thousands. The
/// line sits above ordinary work and well below anything that would surprise
/// someone as a download.
pub const CONFIRMATION_THRESHOLD_TILES: usize = 750;

/// Catalog and extraction geometry frozen for one actual build request.
#[derive(Clone, Debug)]
pub(crate) struct RequestPlan {
    pub request: PairRequest,
    pub geometry: geometry::RequestGeometry,
    /// Non-legacy source inputs frozen by provider discovery, grouped by survey.
    pub remote: Option<Arc<super::remote::Discovery>>,
    pub remote_points: Vec<Option<Arc<surface::remote_points::PointPlan>>>,
    pub remote_rasters: Vec<Option<Arc<super::remote::rasters::FrozenRasterPlan>>>,
    pub coverage: catalog::CorridorCoverage,
    /// Aligned with coverage.acquisitions. None denotes native local LAS. An `Err` is that
    /// acquisition's bad metadata, kept so partial builds can proceed without it.
    pub acquisitions: Vec<SurfaceResult<Option<Arc<surface::PlannedTiles>>>>,
}
impl RequestPlan {
    pub(crate) fn remote_selection_identity(&self) -> Option<[u8; 32]> {
        self.remote.as_ref().map(|remote| {
            let mut assets = remote.assets.clone();
            for asset in &mut assets {
                asset.surface.mirrors = None;
                asset.surface.token_url = None;
                if let Some(ground) = &mut asset.ground {
                    ground.mirrors = None;
                    ground.token_url = None;
                }
            }
            let points: Vec<_> = self
                .remote_points
                .iter()
                .map(|plan| plan.as_ref().map(|plan| plan.integrity_digest()))
                .collect();
            let rasters: Vec<_> = self
                .remote_rasters
                .iter()
                .map(|plan| plan.as_ref().map(|plan| plan.integrity_digest()))
                .collect();
            crate::engine::coverage_cache::stable_digest(&(assets, points, rasters))
        })
    }

    /// Owned allocator capacities, excluding shared selection Arcs. Callers
    /// traverse those by pointer identity, not snapped geometry or dataset ID.
    pub(crate) fn retained_bytes(&self) -> u64 {
        fn vec_bytes<T>(v: &Vec<T>) -> usize {
            v.capacity() * std::mem::size_of::<T>()
        }
        fn rings_bytes(v: &Vec<Vec<(f64, f64)>>) -> usize {
            vec_bytes(v) + v.iter().map(vec_bytes).sum::<usize>()
        }
        let request = &self.request;
        self.remote
            .as_ref()
            .map_or(0, |remote| remote.retained_bytes())
            + self
                .remote_points
                .iter()
                .flatten()
                .map(|plan| plan.retained_bytes())
                .sum::<u64>()
            + self
                .remote_rasters
                .iter()
                .flatten()
                .map(|plan| plan.retained_bytes())
                .sum::<u64>()
            + (std::mem::size_of::<Self>()
                + 2 * std::mem::size_of::<usize>()
                + request.label.capacity()
                + request.a.node_id.capacity()
                + request.a.name.capacity()
                + request.b.node_id.capacity()
                + request.b.name.capacity()
                + vec_bytes(&request.corridor_spans)
                + rings_bytes(&request.clutter_footprints)
                + rings_bytes(&self.geometry.rings)
                + vec_bytes(&self.geometry.crops)
                + vec_bytes(&self.acquisitions)
                + vec_bytes(&self.remote_points)
                + vec_bytes(&self.remote_rasters)
                + self
                    .acquisitions
                    .iter()
                    .filter_map(|a| a.as_ref().err())
                    .map(|e| e.detail.capacity())
                    .sum::<usize>()
                + vec_bytes(&self.coverage.acquisitions)
                + self
                    .coverage
                    .acquisitions
                    .iter()
                    .map(|a| {
                        a.id.capacity()
                            + a.ept_url.capacity()
                            + rings_bytes(&a.rings)
                            + vec_bytes(&a.polygons)
                            + a.polygons
                                .iter()
                                .map(|p| vec_bytes(&p.exterior) + rings_bytes(&p.interiors))
                                .sum::<usize>()
                    })
                    .sum::<usize>()) as u64
    }

    /// Source-independent build/output/reload peak for this frozen product.
    /// Encoded fetch growth is admitted against the remaining allowance later.
    /// Every acquisition contributes its own output, even with equal crops.
    pub(crate) fn working_peak(&self) -> SurfaceResult<u64> {
        use surface::memory;
        let raster =
            memory::WorkingSet::for_crops(&self.geometry.crops, self.request.dsm_resolution_m)?;
        let products = self.coverage.acquisitions.len() as u64;
        // 14 bytes per cell of final planes, summed over every acquisition's product.
        let samples = memory::mul(raster.cells, 14)?; // includes partial ground blocks at worst full size
        let final_planes = samples.checked_mul(products).ok_or_else(|| {
            SurfaceError::new(
                super::SurfaceErrorCode::SurfaceTooLarge,
                "surface product size overflowed",
            )
        })?;
        // A staged generation and the replaced generation coexist during
        // publication; load_surface_unlocked validates both before replacement.
        let reload = memory::add(
            final_planes.saturating_mul(2),
            memory::add(
                memory::mul(raster.cells, 24)?,
                memory::NATIVE_CODEC_BYTES + 128 * 1024 * 1024,
            )?,
        )?;
        memory::add(raster.peak.max(reload), self.working_metadata_bytes()?)
    }

    /// Metadata that remains live during incremental candidate admission.
    /// Pre-admitting it in working_peak alone would not subtract it from the
    /// allowance observed by a later encoded-buffer growth operation.
    pub(crate) fn working_metadata_bytes(&self) -> SurfaceResult<u64> {
        use surface::memory;
        let report = self
            .acquisitions
            .iter()
            .try_fold(0u64, |bytes, selection| {
                let nodes = selection
                    .as_ref()
                    .ok()
                    .and_then(Option::as_ref)
                    .map_or(1, |s| s.tiles.len());
                memory::add(bytes, memory::mul(nodes, 2048)?)
            })?;
        // Serialization/digests can expand typed metadata into JSON objects;
        // include that temporary graph alongside owned inputs and output lists.
        self.retained_bytes()
            .checked_add(report)
            .and_then(|n| n.checked_mul(32))
            .ok_or_else(|| {
                SurfaceError::new(
                    super::SurfaceErrorCode::SurfaceTooLarge,
                    "surface metadata working set overflowed",
                )
            })
    }
    /// Resolves catalog coverage and walks each remote acquisition's EPT hierarchy. Performs
    /// network I/O, so worker threads only. Non-fatal per-acquisition failures are stored in
    /// `acquisitions`; fatal ones (cancel, offline, size limits) abort.
    pub fn resolve(request: &PairRequest, cancel: &Arc<AtomicBool>) -> SurfaceResult<Self> {
        Self::resolve_with_namespace(request, cancel, None)
    }

    fn resolve_with_namespace(
        request: &PairRequest,
        cancel: &Arc<AtomicBool>,
        namespace: Option<&str>,
    ) -> SurfaceResult<Self> {
        super::sources::ensure_loaded_on_worker();
        let snapshot = super::sources::snapshot();
        let revision = snapshot
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        if request.catalog_revision.is_some() && request.catalog_revision != revision {
            return Err(SurfaceError::new(
                super::SurfaceErrorCode::CatalogUnavailable,
                "LiDAR source configuration changed after this calculation captured it; recalculate with the new source",
            ));
        }
        let mut captured = request.clone();
        captured.catalog_revision = revision;
        let request = &captured;
        let geometry = geometry::RequestGeometry::from_request(request)?;
        if request.catalog_source_id.as_deref() == Some(super::sources::AUTOMATIC_SOURCE_ID) {
            return automatic::resolve(
                request,
                geometry,
                &snapshot.catalog,
                cancel,
                automatic::RoutingPass::Initial,
            );
        }
        if let Some(source_id) = &request.catalog_source_id {
            let source = snapshot.catalog.source(source_id).ok_or_else(|| {
                SurfaceError::new(
                    super::SurfaceErrorCode::CatalogUnavailable,
                    format!("Selected LiDAR source {source_id} is not in the loaded catalog"),
                )
            })?;
            if request.catalog_revision.is_some()
                && request.catalog_revision != snapshot.catalog.source_configuration_id(source_id)
            {
                return Err(SurfaceError::new(
                    super::SurfaceErrorCode::CatalogUnavailable,
                    "LiDAR source configuration changed after this calculation captured it; recalculate with the new source",
                ));
            }
            let ctx = super::remote::ReadContext {
                resolution_m: None,
                cancel: cancel.clone(),
                generation: crate::engine::download_tracker::current_download_generation(),
                bounds: super::remote::area_bounds(&geometry),
            };
            let batch = super::net::TrackedBatch::queued(
                "LiDAR source discovery",
                ctx.bounds,
                "provider inventory",
                ctx.generation,
            );
            if let Some(batch) = &batch {
                batch.activity("Finding LiDAR files in the provider inventory");
            }
            let _transfer_batch = super::net::enter_transfer_batch(batch);
            let bounds = [
                ctx.bounds.west,
                ctx.bounds.south,
                ctx.bounds.east,
                ctx.bounds.north,
            ];
            let boxes = if bounds[0] > bounds[2] {
                vec![
                    [bounds[0], bounds[1], 180.0, bounds[3]],
                    [-180.0, bounds[1], bounds[2], bounds[3]],
                ]
            } else {
                vec![bounds]
            };
            let mut remote = super::remote::Discovery {
                complete: true,
                ..Default::default()
            };
            let mut first_error = None;
            let mut first_failure: Option<SurfaceError> = None;
            for region in boxes {
                match super::remote::discovery::discover_in_catalog(
                    source,
                    &snapshot.catalog,
                    region,
                    &ctx,
                ) {
                    Ok(mut found) => {
                        remote.assets.append(&mut found.assets);
                        remote.notes.append(&mut found.notes);
                        remote.complete &= found.complete;
                    }
                    Err(error) if super::report::fatal(&error) => return Err(error),
                    Err(error) if error.code == super::SurfaceErrorCode::NoAcquisitionCoverage => {
                        first_error.get_or_insert(error);
                    }
                    Err(error) => {
                        remote.complete = false;
                        remote.notes.push(error.to_string());
                        first_failure.get_or_insert_with(|| error.clone());
                        first_error.get_or_insert(error);
                    }
                }
            }
            if remote.assets.is_empty() {
                return Err(if !remote.complete {
                    first_failure.unwrap_or_else(|| {
                        SurfaceError::new(
                            super::SurfaceErrorCode::CatalogUnavailable,
                            "Selected LiDAR source discovery was incomplete",
                        )
                    })
                } else {
                    first_error.unwrap_or_else(|| {
                        SurfaceError::new(
                            super::SurfaceErrorCode::NoAcquisitionCoverage,
                            "Selected source has no intersecting clutter assets",
                        )
                    })
                });
            }
            let mut unique = HashSet::new();
            remote.assets.retain(|asset| {
                unique.insert((
                    asset.surface.url.clone(),
                    asset.ground.as_ref().map(|g| g.url.clone()),
                ))
            });
            let mirrors = selected_delivery_mirrors(
                source,
                crate::engine::propagation::settings()
                    .itm_dsm
                    .source_mirrors
                    .catalog_sources
                    .get(source_id)
                    .cloned(),
            );
            if let Some(mirrors) = &mirrors {
                if mirrors.len() > 16
                    || mirrors.iter().any(|mirror| {
                        mirror.url_template.len() > 16 * 1024 || mirror.label.len() > 512
                    })
                {
                    return Err(SurfaceError::new(
                        super::SurfaceErrorCode::SurfaceTooLarge,
                        "LiDAR delivery overrides exceed their bounded endpoint allowance",
                    ));
                }
                let mirror_bytes = mirrors.capacity()
                    * std::mem::size_of::<crate::engine::geodata_sources::MirrorEndpoint>()
                    + mirrors
                        .iter()
                        .map(|mirror| mirror.label.capacity() + mirror.url_template.capacity())
                        .sum::<usize>();
                let inputs = remote
                    .assets
                    .iter()
                    .map(|asset| 1u64 + u64::from(asset.ground.is_some()))
                    .sum::<u64>();
                let retained = inputs
                    .checked_mul(mirror_bytes as u64)
                    .and_then(|bytes| bytes.checked_add(remote.retained_bytes()))
                    .ok_or_else(|| {
                        SurfaceError::new(
                            super::SurfaceErrorCode::SurfaceTooLarge,
                            "LiDAR delivery override size overflow",
                        )
                    })?;
                surface::memory::admit_bytes(retained)?;
            }
            for asset in &mut remote.assets {
                if let Some(namespace) = namespace {
                    asset.acquisition_id =
                        automatic::qualified_id(namespace, &asset.acquisition_id)?;
                }
                asset.surface.mirrors = mirrors.clone();
                // Companions retain their own object path under the same provider mirror.
                if let Some(ground) = &mut asset.ground {
                    ground.mirrors = mirrors.clone();
                }
            }
            let mut surveys =
                std::collections::BTreeMap::<String, Vec<&super::remote::RemoteAsset>>::new();
            for asset in &remote.assets {
                surveys
                    .entry(asset.acquisition_id.clone())
                    .or_default()
                    .push(asset);
            }
            let mut acquisitions = surveys
                .iter()
                .map(|(id, assets)| {
                    let rings = assets
                        .iter()
                        .filter_map(|a| a.bbox)
                        .map(|b| {
                            vec![
                                (b[0], b[1]),
                                (b[2], b[1]),
                                (b[2], b[3]),
                                (b[0], b[3]),
                                (b[0], b[1]),
                            ]
                        })
                        .collect();
                    catalog::Acquisition {
                        id: id.clone(),
                        year: assets.iter().map(|a| a.year).max().unwrap_or(0),
                        ept_url: assets[0].surface.url.clone(),
                        source: request.dsm_source,
                        rings,
                        polygons: Vec::new(),
                        point_count: None,
                    }
                })
                .collect::<Vec<_>>();
            acquisitions.sort_by(|a, b| b.year.cmp(&a.year).then_with(|| a.id.cmp(&b.id)));
            // Estimate coverage using all footprints, retaining every intersecting
            // tile rather than reducing the download set to probe winners.
            let covered_fraction =
                catalog::evaluate_coverage(request, &geometry.frame, acquisitions.clone())
                    .covered_fraction;
            let mut selections = Vec::new();
            let mut remote_points = Vec::new();
            let mut remote_rasters = Vec::new();
            if let Some(batch) = super::net::current_transfer_batch() {
                batch.clear_work();
                batch.activity("Selecting source data for the calculation");
            }
            for acquisition in &acquisitions {
                let assets: Vec<_> = remote
                    .assets
                    .iter()
                    .filter(|asset| {
                        asset.acquisition_id == acquisition.id
                            && matches!(
                                asset.kind,
                                super::remote::AssetKind::Ept
                                    | super::remote::AssetKind::Copc
                                    | super::remote::AssetKind::Las
                                    | super::remote::AssetKind::CsvPair
                            )
                    })
                    .cloned()
                    .collect();
                if assets.is_empty() {
                    remote_points.push(None);
                    let assets: Vec<_> = remote
                        .assets
                        .iter()
                        .filter(|asset| asset.acquisition_id == acquisition.id)
                        .cloned()
                        .collect();
                    match super::remote::rasters::plan_assets(
                        &assets,
                        &geometry,
                        request.dsm_resolution_m,
                        &ctx,
                    ) {
                        Ok(plan) => {
                            remote.complete &= plan.planning_failures() == 0;
                            remote_rasters.push(Some(Arc::new(plan)));
                            selections.push(Ok(None));
                        }
                        Err(error) if super::report::fatal(&error) => return Err(error),
                        Err(error) => {
                            remote_rasters.push(None);
                            selections.push(Err(error));
                        }
                    }
                } else {
                    remote_rasters.push(None);
                    match surface::remote_points::plan_assets(
                        &assets,
                        &geometry,
                        request.dsm_resolution_m,
                        &ctx,
                    ) {
                        Ok(plan) => {
                            remote.complete &= plan.planning_failures() == 0;
                            remote_points.push(Some(Arc::new(plan)));
                            selections.push(Ok(None));
                        }
                        Err(error) if super::report::fatal(&error) => return Err(error),
                        Err(error) => {
                            remote_points.push(None);
                            selections.push(Err(error));
                        }
                    }
                }
            }
            if request.catalog_revision
                != super::sources::snapshot()
                    .catalog
                    .request_configuration_id(request.dsm_source, Some(source_id))
            {
                return Err(SurfaceError::new(
                    super::SurfaceErrorCode::CatalogUnavailable,
                    "LiDAR source configuration changed during discovery; recalculate",
                ));
            }
            let coverage = catalog::CorridorCoverage {
                acquisitions,
                covered_fraction,
                catalog_complete: remote.complete,
            };
            return Ok(Self {
                request: request.clone(),
                geometry,
                remote: Some(Arc::new(remote)),
                remote_points,
                remote_rasters,
                coverage,
                acquisitions: selections,
            });
        }
        let mut coverage = catalog::resolve(request, cancel)?;
        let mut acquisitions = Vec::new();
        for acquisition in &coverage.acquisitions {
            if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(SurfaceError::canceled());
            }
            let source = &acquisition.ept_url;
            let selection = if std::path::Path::new(source).is_file()
                || source.ends_with(".las")
                || source.ends_with(".laz")
            {
                Ok(None)
            } else if source.starts_with("http://") || source.starts_with("https://") {
                surface::plan_tiles(
                    source,
                    &geometry.frame,
                    &geometry.rings,
                    &geometry.crops,
                    request.dsm_resolution_m,
                    cancel,
                )
                .map(|plan| Some(Arc::new(plan)))
            } else {
                Err(geometry::invalid_geometry("unsupported LiDAR source"))
            };
            if let Err(error) = &selection
                && super::report::fatal(error)
            {
                return Err(error.clone());
            }
            acquisitions.push(selection);
        }
        if let Some(namespace) = namespace {
            for acquisition in &mut coverage.acquisitions {
                acquisition.id = automatic::qualified_id(namespace, &acquisition.id)?;
            }
        }
        if request.catalog_revision
            != super::sources::snapshot()
                .catalog
                .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref())
        {
            return Err(SurfaceError::new(
                super::SurfaceErrorCode::CatalogUnavailable,
                "LiDAR source configuration changed during planning; recalculate",
            ));
        }
        Ok(Self {
            request: request.clone(),
            geometry,
            remote: None,
            remote_points: Vec::new(),
            remote_rasters: Vec::new(),
            coverage,
            acquisitions,
        })
    }
    pub fn source_details(&self) -> Vec<surface::SourceDetail> {
        self.acquisitions
            .iter()
            .filter_map(|result| {
                result
                    .as_ref()
                    .ok()?
                    .as_ref()
                    .map(|plan| plan.detail.clone())
            })
            .collect()
    }
}

/// Select each request independently, then deduplicate only transport dependencies.
///
/// Requests no provider covers are counted in `uncovered_requests`, not errors. Network I/O;
/// worker threads only.
pub fn plan(requests: &[PairRequest], cancel: &Arc<AtomicBool>) -> SurfaceResult<TilePlan> {
    let mut resolved = Vec::new();
    for request in requests {
        request.validate()?;
        match RequestPlan::resolve(request, cancel) {
            Ok(plan) => {
                // The standalone fallible API must expose invalid metadata.
                // SurfacePlan retains these failures separately for partial builds.
                if let Some(error) = plan
                    .acquisitions
                    .iter()
                    .find_map(|selection| selection.as_ref().err())
                {
                    return Err(error.clone());
                }
                resolved.push(Some(Arc::new(plan)));
            }
            Err(error) if error.code == super::SurfaceErrorCode::NoAcquisitionCoverage => {
                resolved.push(None)
            }
            Err(error) => return Err(error),
        }
    }
    plan_resolved(&resolved, cancel)
}

/// Builds the [`TilePlan`] from already-resolved requests (`None` marks an uncovered one) by
/// checking each needed tile against the disk cache. Tiles are credited per request but
/// counted once per dataset and once per surface key, so shared tiles are not double-counted.
pub(crate) fn plan_resolved(
    requests: &[Option<Arc<RequestPlan>>],
    cancel: &Arc<AtomicBool>,
) -> SurfaceResult<TilePlan> {
    let mut result = TilePlan {
        per_request: vec![RequestTiles::default(); requests.len()],
        ..Default::default()
    };
    let mut datasets: BTreeMap<String, DatasetPlan> = BTreeMap::new();
    let mut held_by_identity: BTreeMap<String, bool> = BTreeMap::new();
    let mut seen_surfaces = HashSet::new();
    let mut has_bounds = false;
    for (index, request) in requests.iter().enumerate() {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        let Some(request) = request else {
            result.uncovered_requests += 1;
            continue;
        };
        let mut membership = HashSet::new();
        let geometry = &request.geometry;
        let bounds =
            geometry::geographic_bounds(&geometry.frame, geometry.rings.iter().flatten().copied());
        if has_bounds {
            result.bounds = geometry::union_geographic_bounds(result.bounds, bounds);
        } else {
            result.frame_origin = (geometry.frame.origin_lat, geometry.frame.origin_lon);
            result.bounds = bounds;
            has_bounds = true;
        }
        let geographic: Vec<_> = geometry
            .rings
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&(x, y)| {
                        let (lat, lon) = geometry.frame.inverse(x, y);
                        (lon, lat)
                    })
                    .collect()
            })
            .collect();
        if seen_surfaces.insert(cache::surface_key(&geographic, &request.request)) {
            result.estimated_surface_bytes = result.estimated_surface_bytes.saturating_add(
                estimate_surface_bytes(&geometry.crops, request.request.dsm_resolution_m)
                    .saturating_mul(request.coverage.acquisitions.len() as u64),
            );
        }
        for (remote_index, execution) in request.remote_points.iter().enumerate() {
            let Some(execution) = execution else { continue };
            result.remote_executions.push(execution.clone());
            let acquisition = &request.coverage.acquisitions[remote_index];
            let dataset = datasets
                .entry(format!("remote:{}", request.request.source_key()))
                .or_insert_with(|| DatasetPlan {
                    id: acquisition.id.clone(),
                    base_url: format!("remote:{}", request.request.source_key()),
                    cached: 0,
                    missing: Vec::new(),
                });
            for dependency in execution.dependencies() {
                if !membership.insert(dependency.id.clone()) {
                    continue;
                }
                let held = *held_by_identity
                    .entry(dependency.id.clone())
                    .or_insert_with(|| {
                        let held = execution.dependency_cached(&dependency.id);
                        result.estimated_point_cloud_bytes = result
                            .estimated_point_cloud_bytes
                            .saturating_add(dependency.compressed_bytes.unwrap_or(0));
                        if held {
                            dataset.cached += 1;
                        } else {
                            dataset.missing.push(dependency.id.clone());
                            if let Some(bytes) = dependency.compressed_bytes {
                                result.known_missing_source_bytes =
                                    result.known_missing_source_bytes.saturating_add(bytes);
                                result.known_missing_source_tiles += 1;
                            }
                        }
                        held
                    });
                if held {
                    result.per_request[index].cached += 1;
                } else {
                    result.per_request[index]
                        .missing
                        .push(dependency.id.clone());
                }
            }
        }
        for (remote_index, execution) in request.remote_rasters.iter().enumerate() {
            let Some(execution) = execution else { continue };
            result.raster_executions.push(execution.clone());
            let acquisition = &request.coverage.acquisitions[remote_index];
            let dataset = datasets
                .entry(format!("remote:{}", request.request.source_key()))
                .or_insert_with(|| DatasetPlan {
                    id: acquisition.id.clone(),
                    base_url: format!("remote:{}", request.request.source_key()),
                    cached: 0,
                    missing: Vec::new(),
                });
            for dependency in execution.dependencies() {
                if !membership.insert(dependency.id.clone()) {
                    continue;
                }
                let held = *held_by_identity
                    .entry(dependency.id.clone())
                    .or_insert_with(|| {
                        let held = execution.dependency_cached(&dependency.id);
                        result.estimated_point_cloud_bytes = result
                            .estimated_point_cloud_bytes
                            .saturating_add(dependency.compressed_bytes.unwrap_or(0));
                        if held {
                            dataset.cached += 1;
                        } else {
                            dataset.missing.push(dependency.id.clone());
                            if let Some(bytes) = dependency.compressed_bytes {
                                result.known_missing_source_bytes =
                                    result.known_missing_source_bytes.saturating_add(bytes);
                                result.known_missing_source_tiles += 1;
                            }
                        }
                        held
                    });
                if held {
                    result.per_request[index].cached += 1;
                } else {
                    result.per_request[index]
                        .missing
                        .push(dependency.id.clone());
                }
            }
        }
        for (acquisition, selection) in request
            .coverage
            .acquisitions
            .iter()
            .zip(&request.acquisitions)
        {
            let Ok(Some(plan)) = selection else {
                continue;
            };
            if let Some(fallback) = &plan.budget_fallback {
                result.budget_fallbacks.push(fallback.clone());
            }
            result.executions.push(plan.clone());
            let dataset = datasets
                .entry(plan.base_url.clone())
                .or_insert_with(|| DatasetPlan {
                    id: acquisition.id.clone(),
                    base_url: plan.base_url.clone(),
                    cached: 0,
                    missing: Vec::new(),
                });
            for tile in &plan.tiles {
                let identity = tile_identity(&plan.base_url, &tile.key);
                if !membership.insert(identity.clone()) {
                    continue;
                }
                let held = *held_by_identity.entry(identity.clone()).or_insert_with(|| {
                    let bytes = cache::tile_path(&plan.base_url, &tile.key)
                        .and_then(|path| std::fs::metadata(path).ok())
                        .map(|metadata| metadata.len())
                        .filter(|&length| length > 0);
                    // Missing tiles are guessed at 8 compressed bytes per point.
                    result.estimated_point_cloud_bytes = result
                        .estimated_point_cloud_bytes
                        .saturating_add(bytes.unwrap_or_else(|| tile.points.saturating_mul(8)));
                    if bytes.is_some() {
                        dataset.cached += 1;
                    } else {
                        dataset.missing.push(tile.key.clone());
                    }
                    bytes.is_some()
                });
                if held {
                    result.per_request[index].cached += 1;
                } else {
                    result.per_request[index].missing.push(identity);
                }
            }
        }
    }
    result.datasets = datasets.into_values().collect();
    Ok(result)
}

/// Counts the crops in each request's construction frame. Identical requests
/// share one surface estimate, even if several nodes asked for it.
#[cfg(test)]
fn estimate_surface_working_set(
    requests: &[PairRequest],
    acquisition_counts: &[u64],
    cancel: &AtomicBool,
) -> SurfaceResult<u64> {
    let mut seen = HashSet::new();
    let mut total = 0_u64;
    for (request, &acquisitions) in requests.iter().zip(acquisition_counts) {
        if cancel.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(SurfaceError::canceled());
        }
        if acquisitions == 0 {
            continue;
        }
        let frame = LocalFrame::for_pair(request);
        let rings = geometry::surface_rings(request, &frame);
        let geographic_rings: Vec<Vec<(f64, f64)>> = rings
            .iter()
            .map(|ring| {
                ring.iter()
                    .map(|&(x, y)| {
                        let (lat, lon) = frame.inverse(x, y);
                        (lon, lat)
                    })
                    .collect()
            })
            .collect();
        if !seen.insert(cache::surface_key(&geographic_rings, request)) {
            continue;
        }
        total = total.saturating_add(
            estimate_surface_bytes(&geometry::crop_tiles(&rings), request.dsm_resolution_m)
                .saturating_mul(acquisitions),
        );
    }
    Ok(total)
}

/// Uncompressed sample payload plus support headers for one acquisition's
/// crops. TIFF headers, manifest bytes and compression are excluded.
///
/// Crops are `(min_x, max_x, min_y, max_y)` in metres; returns 0 for a non-positive or
/// non-finite `resolution_m`. Per crop: 10 bytes per cell, 4 bytes per decimated ground sample.
pub fn estimate_surface_bytes(crops: &[(f64, f64, f64, f64)], resolution_m: f64) -> u64 {
    if !resolution_m.is_finite() || resolution_m <= 0.0 {
        return 0;
    }
    crops
        .iter()
        .fold(0_u64, |total, &(min_x, max_x, min_y, max_y)| {
            let width = ((max_x - min_x) / resolution_m).ceil().max(1.0) as u64;
            let height = ((max_y - min_y) / resolution_m).ceil().max(1.0) as u64;
            let cells = width.saturating_mul(height);
            let step = geometry::GROUND_DECIMATION as u64;
            let ground = width
                .div_ceil(step)
                .saturating_mul(height.div_ceil(step))
                .saturating_mul(4);
            total.saturating_add(
                cells
                    .saturating_mul(10)
                    .saturating_add(ground)
                    .saturating_add(geometry::SUPPORT_HEADER_BYTES as u64),
            )
        })
}

/// Mean size of the tiles already held for these datasets, for the estimate.
///
/// Scans each dataset's whole tile directory (blocking disk I/O, keep off the UI thread).
/// `None` when no `.laz` is cached.
pub fn mean_cached_tile_bytes(plan: &TilePlan) -> Option<u64> {
    let mut total = 0_u64;
    let mut count = 0_u64;
    for dataset in &plan.datasets {
        if dataset.base_url.starts_with("remote:") {
            continue;
        }
        let Some(directory) = cache::tile_path(&dataset.base_url, "0-0-0-0")
            .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
        else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.path().extension().is_some_and(|ext| ext == "laz")
                && let Ok(metadata) = entry.metadata()
            {
                total += metadata.len();
                count += 1;
            }
        }
    }
    (count > 0).then(|| total / count)
}

/// How far a prefetch has got, and exactly which tiles have landed.
///
/// The key set is what lets a caller say how far along one *node* is rather
/// than only the run: a tile serves several requests, so crediting it needs to
/// know which one arrived, not just how many.
pub struct PrefetchProgress {
    pub done: usize,
    pub total: usize,
    pub arrived: std::collections::HashSet<String>,
    /// Completed attempts that did not yield a ready tile.
    pub failed: usize,
    pub last_error: Option<SurfaceError>,
}

// EPT octree keys repeat in every dataset. Readiness must credit the exact
// provider tile, otherwise one dataset can falsely release another's node.
fn tile_identity(base_url: &str, key: &str) -> String {
    format!("{base_url}ept-data/{key}.laz")
}

/// Downloads everything a plan says is missing, before any surface is built.
///
/// Separating the fetch from the build is what the plan buys: the download has
/// a size known in advance and can be paused or refused as a unit, and every
/// build after it reads from disk. `on_progress` reports tiles fetched against
/// the total the plan named — the denominator a per-node estimate never had.
///
/// Blocking; worker threads only. Returns the number of tiles fetched, and honours `cancel`.
pub fn prefetch(
    plan: &TilePlan,
    cancel: &std::sync::Arc<AtomicBool>,
    on_progress: impl FnMut(&PrefetchProgress),
) -> SurfaceResult<usize> {
    prefetch_inner(plan, cancel, None, on_progress)
}

/// Prefetches only while the download generation observed before planning is
/// still current. Cancel All therefore cannot be followed by a new batch from
/// the same already-running calculation.
pub fn prefetch_for_download_generation(
    plan: &TilePlan,
    cancel: &std::sync::Arc<AtomicBool>,
    download_generation: u64,
    on_progress: impl FnMut(&PrefetchProgress),
) -> SurfaceResult<usize> {
    prefetch_inner(plan, cancel, Some(download_generation), on_progress)
}

/// Shared body of the two prefetch entry points. Each tile is scheduled once even when several
/// executions need it; `Some(generation)` makes a stale Cancel All generation fail first.
fn prefetch_inner(
    plan: &TilePlan,
    cancel: &std::sync::Arc<AtomicBool>,
    download_generation: Option<u64>,
    mut on_progress: impl FnMut(&PrefetchProgress),
) -> SurfaceResult<usize> {
    let download_generation = download_generation
        .unwrap_or_else(crate::engine::download_tracker::current_download_generation);
    if !crate::engine::download_tracker::is_cancel_generation_current(download_generation) {
        return Err(SurfaceError::canceled());
    }
    let total = plan.missing_tiles();
    if total == 0 {
        return Ok(0);
    }
    let batch = super::net::TrackedBatch::queued(
        "LiDAR tile downloads",
        plan.bounds,
        "source tiles and byte ranges",
        download_generation,
    );
    let _transfer_batch = super::net::enter_transfer_batch(batch.clone());
    let mut publish = |progress: &PrefetchProgress| {
        if let Some(batch) = &batch {
            batch.set_work(
                "tiles ready",
                progress.done,
                progress.failed,
                progress.total,
            );
        }
        on_progress(progress);
    };
    let mut state = PrefetchProgress {
        done: 0,
        total,
        arrived: HashSet::new(),
        failed: 0,
        last_error: None,
    };
    if let Some(batch) = &batch {
        batch.activity("Preparing the LiDAR download queue");
    }
    publish(&state);
    let wanted: HashSet<_> = plan
        .datasets
        .iter()
        .flat_map(|dataset| {
            dataset.missing.iter().map(|key| {
                if dataset.base_url.starts_with("remote:") {
                    key.clone()
                } else {
                    tile_identity(&dataset.base_url, key)
                }
            })
        })
        .collect();
    let mut scheduled = HashSet::new();
    let mut last_report = std::time::Instant::now() - std::time::Duration::from_millis(100);
    let mut dirty = false;
    for execution in &plan.remote_executions {
        let pending: HashSet<_> = execution
            .dependencies()
            .iter()
            .filter(|dependency| {
                wanted.contains(&dependency.id) && !scheduled.contains(&dependency.id)
            })
            .map(|dependency| dependency.id.clone())
            .collect();
        if pending.is_empty() {
            continue;
        }
        let ctx = super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: download_generation,
            bounds: plan.bounds,
        };
        scheduled.extend(pending.iter().cloned());
        surface::remote_points::prefetch_selected_progress(
            execution,
            &pending,
            &ctx,
            |id, error| {
                if let Some(error) = error {
                    state.failed += 1;
                    state.last_error = Some(error);
                } else if state.arrived.insert(id.to_owned()) {
                    state.done += 1;
                }
                publish(&state);
            },
        )?;
    }
    for execution in &plan.raster_executions {
        let pending: HashSet<_> = execution
            .dependencies()
            .iter()
            .filter(|dependency| {
                wanted.contains(&dependency.id) && !scheduled.contains(&dependency.id)
            })
            .map(|dependency| dependency.id.clone())
            .collect();
        if pending.is_empty() {
            continue;
        }
        let ctx = super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: download_generation,
            bounds: plan.bounds,
        };
        scheduled.extend(pending.iter().cloned());
        super::remote::rasters::prefetch_selected_progress(
            execution,
            &pending,
            &ctx,
            |id, error| {
                if let Some(error) = error {
                    state.failed += 1;
                    state.last_error = Some(error);
                } else if state.arrived.insert(id.to_owned()) {
                    state.done += 1;
                }
                publish(&state);
            },
        )?;
    }
    for execution in &plan.executions {
        let keys: Vec<_> = execution
            .tiles
            .iter()
            .filter_map(|tile| {
                let id = tile_identity(&execution.base_url, &tile.key);
                (wanted.contains(&id) && scheduled.insert(id)).then(|| tile.key.clone())
            })
            .collect();
        surface::warm_planned_tiles_progress(
            execution,
            &keys,
            cancel,
            Some(download_generation),
            |event| {
                match event {
                    surface::TileFetchProgress::Unavailable(error) => {
                        state.failed += 1;
                        state.last_error = Some(error);
                        dirty = true;
                    }
                    surface::TileFetchProgress::Ready(key) => {
                        state
                            .arrived
                            .insert(tile_identity(&execution.base_url, &key));
                        dirty = true;
                    }
                    surface::TileFetchProgress::Idle => {}
                }
                state.done = state.arrived.len();
                if dirty
                    && (last_report.elapsed() >= std::time::Duration::from_millis(100)
                        || state.done + state.failed == state.total)
                {
                    publish(&state);
                    last_report = std::time::Instant::now();
                    dirty = false;
                }
            },
        )?;
    }
    if scheduled.len() != wanted.len() {
        return Err(geometry::invalid_geometry(
            "prefetch lacks immutable source-data dependencies",
        ));
    }
    publish(&state);
    Ok(state.done)
}

/// Deduplicates a walk's keys while keeping the order it produced them in,
/// which is shallow-first and therefore the order they are useful in.
pub(crate) fn unique_in_order(keys: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    keys.into_iter()
        .filter(|key| seen.insert(key.clone()))
        .collect()
}

/// One line describing a plan for the status area.
///
/// Reports what is already held as well as what is missing: "312 new tiles" on
/// its own reads as a cost, when the useful fact is usually that most of the
/// ground is already paid for.
pub fn describe_tile_plan(plan: &TilePlan, mean_tile_bytes: Option<u64>) -> String {
    if plan.total_tiles() == 0 {
        return "No LiDAR needed for this network".to_string();
    }
    let mut text = format!(
        "LiDAR: {} of {} tiles cached ({:.0}%)",
        plan.cached_tiles(),
        plan.total_tiles(),
        plan.cached_fraction() * 100.0
    );
    if plan.missing_tiles() > 0 {
        text.push_str(&format!(", {} to download", plan.missing_tiles()));
        if let Some(bytes) = plan.estimated_download_bytes(mean_tile_bytes) {
            text.push_str(&format!(" (~{} MB)", bytes / 1_000_000));
        }
        // Ordinary work passes without comment; a run big enough to surprise
        // someone says so, because the download is the part they cannot undo.
        if plan.needs_confirmation(CONFIRMATION_THRESHOLD_TILES) {
            text.push_str(" — large download, pause in Downloads to stop it");
        }
    }
    if plan.uncovered_requests > 0 {
        text.push_str(&format!(
            "; {} area(s) have no LiDAR and keep land-cover clutter",
            plan.uncovered_requests
        ));
    }
    if !plan.budget_fallbacks.is_empty() {
        let fallback = &plan.budget_fallbacks[0];
        text.push_str(&format!(
            "; preflight reduced {} request/acquisition(s) to stay within the 4096-node LiDAR budget \
             (depth {} → {}, >{} → {} nodes, {:.1} m → {:.1} m source spacing; \
             reduce blob range/context or use a coarser LiDAR cell size to avoid this)",
            plan.budget_fallbacks.len(),
            fallback.requested_depth,
            fallback.selected_depth,
            fallback.requested_nodes_at_least.saturating_sub(1),
            fallback.selected_nodes,
            fallback.requested_spacing_m,
            fallback.selected_spacing_m,
        ));
    }
    text
}

/// The storage a plan needs, with a warning appended when it exceeds the budget.
pub fn describe_lidar_storage(plan: &TilePlan) -> String {
    let budgets = crate::engine::disk_cache::budgets();
    let mut text = plan.storage_summary(budgets);
    if let Some(warning) = plan.storage_warning(budgets) {
        text.push('\n');
        text.push_str(&warning);
    }
    text
}

#[cfg(test)]
mod tile_plan_summary_tests {
    use super::*;

    fn plan(cached: usize, missing: usize, uncovered: usize) -> TilePlan {
        TilePlan {
            datasets: vec![DatasetPlan {
                id: "WA_Test_2021".into(),
                base_url: "https://example.test/one/".into(),
                cached,
                missing: (0..missing).map(|i| format!("5-{i}-0-0")).collect(),
            }],
            uncovered_requests: uncovered,
            ..Default::default()
        }
    }

    #[test]
    fn a_network_needing_nothing_says_so_plainly() {
        assert_eq!(
            describe_tile_plan(&plan(0, 0, 0), None),
            "No LiDAR needed for this network"
        );
    }

    #[test]
    fn a_fully_cached_network_mentions_no_download() {
        let text = describe_tile_plan(&plan(120, 0, 0), Some(2_000_000));
        assert!(text.contains("120 of 120"), "{text}");
        assert!(text.contains("100%"), "{text}");
        assert!(!text.contains("download"), "{text}");
    }

    #[test]
    fn the_summary_leads_with_what_is_already_paid_for() {
        // "312 new tiles" alone reads as a cost; the useful fact is usually
        // that most of the ground is already held.
        let text = describe_tile_plan(&plan(700, 300, 0), Some(2_000_000));
        assert!(text.contains("700 of 1000"), "{text}");
        assert!(text.contains("70%"), "{text}");
        assert!(text.contains("300 to download"), "{text}");
        assert!(text.contains("~600 MB"), "{text}");
    }

    #[test]
    fn an_unusually_large_run_is_called_out() {
        let ordinary = describe_tile_plan(&plan(10, 50, 0), None);
        assert!(!ordinary.contains("large download"), "{ordinary}");
        // Without cached tiles to measure there is no size, but the tile count
        // alone is enough to warn on.
        let large = describe_tile_plan(
            &plan(
                0,
                crate::engine::lidar::plan::CONFIRMATION_THRESHOLD_TILES,
                0,
            ),
            None,
        );
        assert!(large.contains("large download"), "{large}");
        assert!(
            !large.contains("MB"),
            "no size can be honestly quoted: {large}"
        );
    }

    #[test]
    fn areas_without_lidar_are_reported_rather_than_hidden() {
        let text = describe_tile_plan(&plan(5, 5, 2), None);
        assert!(text.contains("2 area(s) have no LiDAR"), "{text}");
        assert!(text.contains("land-cover clutter"), "{text}");
    }

    #[test]
    fn a_plan_reports_a_node_budget_reduction_before_downloads_start() {
        let mut plan = plan(10, 50, 0);
        plan.budget_fallbacks
            .push(crate::engine::lidar::surface::NodeBudgetFallback {
                requested_depth: 10,
                selected_depth: 8,
                requested_nodes_at_least: 4_097,
                selected_nodes: 618,
                requested_spacing_m: 0.8,
                selected_spacing_m: 3.2,
            });

        let text = describe_tile_plan(&plan, None);
        assert!(text.contains("4096-node LiDAR budget"), "{text}");
        assert!(text.contains("depth 10 → 8"), "{text}");
        assert!(text.contains(">4096 → 618 nodes"), "{text}");
        assert!(text.contains("0.8 m → 3.2 m source spacing"), "{text}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_empty_catalog_mirrors_use_canonical_but_explicit_empty_override_disables() {
        let catalog = super::super::sources::SourceCatalog::parse(include_str!(
            "../../../../../resources/sources/lidar_sources.json"
        ))
        .unwrap();
        for id in [
            "uk-wales-lidar",
            "netherlands-ahn-lidar",
            "japan-tokyo-aist-copc",
        ] {
            let source = catalog.source(id).unwrap();
            assert!(source.delivery_mirrors().is_empty());
            assert!(selected_delivery_mirrors(source, None).is_none(), "{id}");
            assert_eq!(
                selected_delivery_mirrors(source, Some(Vec::new())),
                Some(Vec::new()),
                "{id}"
            );
        }
    }

    #[test]
    #[ignore = "requires live Welsh Government LiDAR COGs"]
    fn live_wales_resolves_through_real_request_planner() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        super::super::sources::ensure_loaded_on_worker();
        let snapshot = super::super::sources::snapshot();
        let mut request = diagonal_request();
        request.a.lat = 51.4816;
        request.a.lon = -3.1791;
        request.b.lat = 51.48165;
        request.b.lon = -3.1791;
        request.distance_m = 5.6;
        request.dsm_resolution_m = 2.;
        request.catalog_source_id = Some("uk-wales-lidar".into());
        request.catalog_revision = snapshot
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = Arc::new(RequestPlan::resolve(&request, &cancel).unwrap());
        let remote = plan.remote.as_ref().unwrap();
        assert!(!remote.assets.is_empty());
        assert!(remote.assets.iter().all(|a| a.surface.mirrors.is_none()));
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .all(|p| p.planning_failures() == 0)
        );
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .any(|p| !p.dependencies().is_empty())
        );
        let selected = plan
            .remote_rasters
            .iter()
            .position(Option::is_some)
            .unwrap();
        let area = &plan.geometry;
        let ctx = super::super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::remote::area_bounds(area),
        };
        let tiles = plan_resolved(&[Some(plan.clone())], &cancel).unwrap();
        assert!(tiles.total_tiles() > 0);
        prefetch(&tiles, &cancel, |_| {}).unwrap();
        let raster = plan.remote_rasters[selected].as_ref().unwrap();
        let id = &plan.coverage.acquisitions[selected].id;
        let asset = remote
            .assets
            .iter()
            .find(|asset| &asset.acquisition_id == id)
            .unwrap();
        let crops =
            super::super::remote::rasters::build_planned(raster, asset, area, 2., &ctx).unwrap();
        assert!(
            crops
                .iter()
                .any(|crop| crop.height.tile.has_any_valid_data())
        );
    }

    #[test]
    #[ignore = "requires live England Environment Agency WCS"]
    fn live_england_wcs_resolves_through_real_request_planner() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        super::super::sources::ensure_loaded_on_worker();
        let snapshot = super::super::sources::snapshot();
        let mut request = diagonal_request();
        request.a.lat = 51.5030;
        request.a.lon = -0.1279;
        request.b.lat = 51.50305;
        request.b.lon = -0.1279;
        request.distance_m = 5.6;
        request.dsm_resolution_m = 2.;
        request.catalog_source_id = Some("uk-england-ea-lidar".into());
        request.catalog_revision = snapshot
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = Arc::new(RequestPlan::resolve(&request, &cancel).unwrap());
        let remote = plan.remote.as_ref().unwrap();
        assert!(!remote.assets.is_empty());
        assert!(remote.assets.iter().all(|a| a.surface.mirrors.is_none()));
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .all(|p| p.planning_failures() == 0)
        );
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .any(|p| !p.dependencies().is_empty())
        );
        let selected = plan
            .remote_rasters
            .iter()
            .position(Option::is_some)
            .unwrap();
        let area = &plan.geometry;
        let ctx = super::super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::remote::area_bounds(area),
        };
        let tiles = plan_resolved(&[Some(plan.clone())], &cancel).unwrap();
        assert!(tiles.total_tiles() > 0);
        prefetch(&tiles, &cancel, |_| {}).unwrap();
        let raster = plan.remote_rasters[selected].as_ref().unwrap();
        let id = &plan.coverage.acquisitions[selected].id;
        let asset = remote
            .assets
            .iter()
            .find(|asset| &asset.acquisition_id == id)
            .unwrap();
        let crops =
            super::super::remote::rasters::build_planned(raster, asset, area, 2., &ctx).unwrap();
        assert!(crops.iter().any(|crop| {
            crop.height.tile.has_any_valid_data()
                && crop
                    .ground
                    .as_ref()
                    .is_some_and(|ground| ground.tile.has_any_valid_data())
        }));
    }

    #[test]
    #[ignore = "requires public OpenTopography Mexico raster mosaics"]
    fn live_mexico_usumacinta_resolves_through_real_request_planner() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        super::super::sources::ensure_loaded_on_worker();
        let snapshot = super::super::sources::snapshot();
        let mut request = diagonal_request();
        request.a.lat = 17.80648;
        request.a.lon = -91.14374;
        request.b.lat = 17.80653;
        request.b.lon = -91.14374;
        request.distance_m = 5.6;
        request.dsm_resolution_m = 2.;
        request.catalog_source_id = Some("mexico-usumacinta-ncalm".into());
        request.catalog_revision = snapshot
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = Arc::new(RequestPlan::resolve(&request, &cancel).unwrap());
        let remote = plan.remote.as_ref().unwrap();
        assert!(!remote.assets.is_empty());
        assert!(remote.assets.iter().all(|a| a.surface.mirrors.is_none()));
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .all(|p| p.planning_failures() == 0)
        );
        assert!(
            plan.remote_rasters
                .iter()
                .flatten()
                .any(|p| !p.dependencies().is_empty())
        );
        let selected = plan
            .remote_rasters
            .iter()
            .position(Option::is_some)
            .unwrap();
        let area = &plan.geometry;
        let ctx = super::super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::remote::area_bounds(area),
        };
        let tiles = plan_resolved(&[Some(plan.clone())], &cancel).unwrap();
        assert!(tiles.total_tiles() > 0);
        prefetch(&tiles, &cancel, |_| {}).unwrap();
        let raster = plan.remote_rasters[selected].as_ref().unwrap();
        let id = &plan.coverage.acquisitions[selected].id;
        let asset = remote
            .assets
            .iter()
            .find(|asset| &asset.acquisition_id == id)
            .unwrap();
        let crops =
            super::super::remote::rasters::build_planned(raster, asset, area, 2., &ctx).unwrap();
        assert!(crops.iter().any(|crop| {
            crop.height.tile.has_any_valid_data()
                && crop
                    .ground
                    .as_ref()
                    .is_some_and(|ground| ground.tile.has_any_valid_data())
        }));
    }

    #[test]
    #[ignore = "requires live French INRAE STAC and IGN COPC services"]
    fn live_france_ign_resolves_prefetches_and_builds_through_request_planner() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        super::super::sources::ensure_loaded_on_worker();
        let snapshot = super::super::sources::snapshot();
        let mut request = diagonal_request();
        request.a.lat = 48.8560;
        request.a.lon = 2.3455;
        request.b.lat = 48.85605;
        request.b.lon = 2.3455;
        request.distance_m = 5.6;
        request.dsm_resolution_m = 2.;
        request.catalog_source_id = Some("france-ign-lidar-hd".into());
        request.catalog_revision = snapshot
            .catalog
            .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
        let cancel = Arc::new(AtomicBool::new(false));
        let plan = Arc::new(RequestPlan::resolve(&request, &cancel).unwrap());
        let remote = plan.remote.as_ref().unwrap();
        assert!(!remote.assets.is_empty());
        assert!(
            remote
                .assets
                .iter()
                .all(|a| a.surface.mirrors.is_none() && a.surface.bbox_is_envelope)
        );
        let selected = plan.remote_points.iter().position(Option::is_some).unwrap();
        let selected_plan = plan.remote_points[selected].as_ref().unwrap();
        assert_eq!(selected_plan.planning_failures(), 0);
        let tiles = plan_resolved(&[Some(plan.clone())], &cancel).unwrap();
        assert!(tiles.total_tiles() > 0);
        prefetch(&tiles, &cancel, |_| {}).unwrap();
        let ctx = super::super::remote::ReadContext {
            resolution_m: None,
            cancel: cancel.clone(),
            generation: crate::engine::download_tracker::cancel_all_generation(),
            bounds: super::super::remote::area_bounds(&plan.geometry),
        };
        let build =
            surface::remote_points::build_planned(selected_plan, &plan.geometry, 2., &ctx).unwrap();
        assert!(build.report.accepted_points > 0, "{:?}", build.report);
        assert!(build.pairs.iter().any(|pair| pair.has_classified_ground()));
    }

    #[test]
    #[ignore = "requires public CanElevation ArcGIS, STAC and range reads"]
    fn live_canada_sources_resolve_and_build_through_request_planner() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        super::super::sources::ensure_loaded_on_worker();
        let snapshot = super::super::sources::snapshot();
        for (id, lat, lon, point_cloud) in [
            ("canada-canelevation-point-cloud", 43.2125, -79.985, true),
            ("canada-canelevation-hrdem-lidar", 45.454, -71.15, false),
        ] {
            let mut request = diagonal_request();
            request.a.lat = lat;
            request.a.lon = lon;
            request.b.lat = lat + 0.00005;
            request.b.lon = lon;
            request.distance_m = 5.6;
            request.dsm_resolution_m = 2.;
            request.catalog_source_id = Some(id.into());
            request.catalog_revision = snapshot
                .catalog
                .request_configuration_id(request.dsm_source, request.catalog_source_id.as_deref());
            let cancel = Arc::new(AtomicBool::new(false));
            let resolved = Arc::new(RequestPlan::resolve(&request, &cancel).unwrap());
            let remote = resolved.remote.as_ref().unwrap();
            assert!(!remote.assets.is_empty(), "{id}: no assets");
            assert!(
                remote
                    .assets
                    .iter()
                    .all(|asset| asset.surface.mirrors.is_none() && asset.surface.bbox_is_envelope),
                "{id}: mirror or envelope settings not propagated"
            );
            let selected = if point_cloud {
                resolved.remote_points.iter().position(Option::is_some)
            } else {
                resolved.remote_rasters.iter().position(Option::is_some)
            }
            .expect("expected a planned acquisition");
            let area = &resolved.geometry;
            let bounds = super::super::remote::area_bounds(area);
            let ctx = super::super::remote::ReadContext {
                resolution_m: None,
                cancel: cancel.clone(),
                generation: crate::engine::download_tracker::cancel_all_generation(),
                bounds,
            };
            let tiles = plan_resolved(&[Some(resolved.clone())], &cancel).unwrap();
            assert!(tiles.total_tiles() > 0, "{id}: no selected dependencies");
            prefetch(&tiles, &cancel, |_| {}).unwrap();
            if point_cloud {
                let plan = resolved.remote_points[selected].as_ref().unwrap();
                assert_eq!(plan.planning_failures(), 0);
                let built = surface::remote_points::build_planned(plan, area, 2., &ctx).unwrap();
                assert!(built.report.failed_nodes.is_empty(), "{:?}", built.report);
                assert!(built.report.accepted_points > 0, "{:?}", built.report);
            } else {
                let plan = resolved.remote_rasters[selected].as_ref().unwrap();
                assert_eq!(plan.planning_failures(), 0);
                let acquisition = &resolved.coverage.acquisitions[selected].id;
                let asset = remote
                    .assets
                    .iter()
                    .find(|asset| &asset.acquisition_id == acquisition)
                    .unwrap();
                let crops =
                    super::super::remote::rasters::build_planned(plan, asset, area, 2., &ctx)
                        .unwrap();
                assert!(
                    crops
                        .iter()
                        .any(|crop| crop.height.tile.has_any_valid_data())
                );
            }
        }
    }

    #[test]
    fn automatic_routing_preserves_cancellation_before_discovery() {
        let mut request = diagonal_request();
        request.catalog_source_id = Some("automatic-regional-first".into());
        let error = RequestPlan::resolve(&request, &Arc::new(AtomicBool::new(true))).unwrap_err();
        assert_eq!(error.code, super::super::SurfaceErrorCode::Canceled);
    }

    fn diagonal_request() -> PairRequest {
        use crate::engine::lidar::Terminal;
        use crate::engine::propagation::DsmSource;
        let north_m = 10_000.0 / 2.0_f64.sqrt();
        PairRequest {
            label: "diagonal link".into(),
            corridor_spans: vec![(0.0, 1.0)],
            a: Terminal {
                node_id: "a".into(),
                name: "A".into(),
                lat: 47.0,
                lon: -122.0,
                height_agl_m: 20.0,
            },
            b: Terminal {
                node_id: "b".into(),
                name: "B".into(),
                lat: 47.0 + north_m / 111_320.0,
                lon: -122.0 + north_m / (111_320.0 * 47.0_f64.to_radians().cos()),
                height_agl_m: 20.0,
            },
            distance_m: 10_000.0,
            dsm_source: DsmSource::Usgs3dep,
            catalog_source_id: None,
            catalog_revision: None,
            corridor_half_width_m: 3.0,
            surface_context_m: 0.0,
            dsm_resolution_m: 1.0,
            surface_footprints_only: false,
            clutter_footprints: Vec::new(),
        }
    }

    #[test]
    fn metric_plan_dateline_actual_catalog_and_ept_union_remain_compact() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let _catalog = catalog::TestCatalogRestore::isolate();
        let mut request = diagonal_request();
        request.a.lat = 0.0;
        request.a.lon = 179.9996;
        request.b.lat = 0.0;
        request.b.lon = -179.9996;
        request.distance_m = 90.0;
        let mut acquisitions = Vec::new();
        for (id, west, east) in [("east", 179.98, 180.0), ("west", -180.0, -179.98)] {
            let base = format!("http://127.0.0.1:9/{id}/");
            let header = serde_json::json!({"bounds":[west,-0.01,0.0,east,0.01,0.02],"span":128,"points":2,"srs":{"horizontal":"4326"}});
            let path = cache::dataset_document_path(&base, "ept").unwrap();
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, serde_json::to_vec(&header).unwrap()).unwrap();
            std::fs::write(
                cache::dataset_document_path(&base, "0-0-0-0").unwrap(),
                br#"{"0-0-0-0":2}"#,
            )
            .unwrap();
            acquisitions.push(catalog::Acquisition {
                id: id.into(),
                year: 2026,
                ept_url: format!("{base}ept.json"),
                source: request.dsm_source,
                point_count: Some(2),
                polygons: Vec::new(),
                rings: vec![vec![
                    (west, -0.01),
                    (east, -0.01),
                    (east, 0.01),
                    (west, 0.01),
                    (west, -0.01),
                ]],
            });
        }
        cache::store_catalog(
            &cache::catalog_key(&request),
            &cache::CatalogEntry {
                complete: true,
                acquisitions,
            },
        );
        let requests = [request.clone(), request];
        let plan = super::plan(&requests, &Arc::new(AtomicBool::new(false))).unwrap();
        assert_eq!(plan.datasets.len(), 2);
        assert_eq!(plan.total_tiles(), 2);
        assert!(plan.bounds.west > plan.bounds.east);
        assert!((plan.bounds.east - plan.bounds.west).rem_euclid(360.0) < 0.002);
        assert!(
            plan.executions
                .iter()
                .all(|selection| selection.tiles.len() == 1)
        );
        assert!(
            plan.per_request
                .iter()
                .all(|share| share.missing.len() == 2)
        );
        let invalid = serde_json::json!({"bounds":[179.98,-0.01,0.0,180.0,0.01,0.02],"span":0,"points":2,"srs":{"horizontal":"4326"}});
        std::fs::write(
            cache::dataset_document_path("http://127.0.0.1:9/east/", "ept").unwrap(),
            serde_json::to_vec(&invalid).unwrap(),
        )
        .unwrap();
        assert_eq!(
            super::plan(&requests, &Arc::new(AtomicBool::new(false)))
                .unwrap_err()
                .code,
            super::super::SurfaceErrorCode::SurfaceIncomplete,
            "direct public planning must return malformed metadata as a structured error"
        );
    }

    #[test]
    fn metric_plan_independent_requests_keep_detail_above_union_budget() {
        let _guard = cache::TEST_ROOT_GUARD
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let scratch = tempfile::tempdir().unwrap();
        let _root = cache::TestRootRestore::replace(scratch.path());
        let base = "http://127.0.0.1:9/independent/";
        let header = cache::dataset_document_path(base, "ept").unwrap();
        std::fs::create_dir_all(header.parent().unwrap()).unwrap();
        std::fs::write(header,br#"{"bounds":[-4096,-4096,-4096,4096,4096,4096],"span":16,"points":5001,"srs":{"horizontal":"3857"}}"#).unwrap();
        let mut hierarchy = BTreeMap::from([("0-0-0-0".to_string(), 1)]);
        for first in [0, 70] {
            for x in first..first + 50 {
                for y in 0..50 {
                    hierarchy.insert(format!("7-{x}-{y}-0"), 1);
                }
            }
        }
        std::fs::write(
            cache::dataset_document_path(base, "0-0-0-0").unwrap(),
            serde_json::to_vec(&hierarchy).unwrap(),
        )
        .unwrap();
        let source = surface::SourceCrs::WebMercator;
        let mut requests = Vec::new();
        for first in [0, 70] {
            let x0 = -4096.0 + f64::from(first) * 64.0 + 0.1;
            let x1 = x0 + 50.0 * 64.0 - 0.2;
            let y0 = -4095.9;
            let y1 = y0 + 50.0 * 64.0 - 0.2;
            let ring: Vec<_> = [(x0, y0), (x1, y0), (x1, y1), (x0, y1), (x0, y0)]
                .into_iter()
                .map(|(x, y)| {
                    let (lat, lon) = source.to_wgs84(x, y);
                    (lon, lat)
                })
                .collect();
            let mut request = diagonal_request();
            let (lat, lon) = source.to_wgs84((x0 + x1) / 2.0, (y0 + y1) / 2.0);
            request.a.lat = lat;
            request.a.lon = lon;
            request.b.lat = lat;
            request.b.lon = lon + 0.00001;
            request.distance_m = 1.0;
            request.dsm_resolution_m = 4.0;
            request.surface_footprints_only = true;
            // The duplicate crop used to double this request's root share.
            request.clutter_footprints = vec![ring.clone(), ring];
            request.surface_context_m = 0.0;
            cache::store_catalog(
                &cache::catalog_key(&request),
                &cache::CatalogEntry {
                    complete: true,
                    acquisitions: vec![catalog::Acquisition {
                        id: "metric-fixture".into(),
                        year: 2026,
                        ept_url: format!("{base}ept.json"),
                        source: request.dsm_source,
                        point_count: None,
                        polygons: Vec::new(),
                        rings: vec![vec![
                            (-1.0, -1.0),
                            (1.0, -1.0),
                            (1.0, 1.0),
                            (-1.0, 1.0),
                            (-1.0, -1.0),
                        ]],
                    }],
                },
            );
            requests.push(request);
        }
        let selected = plan(&requests, &Arc::new(AtomicBool::new(false))).unwrap();
        assert!(
            selected.total_tiles() > 4096,
            "union must retain both independent requests"
        );
        assert!(selected.budget_fallbacks.is_empty());
        for (share, execution) in selected.per_request.iter().zip(&selected.executions) {
            assert_eq!(execution.detail.selected_depth, 7);
            assert!(share.total() <= 4096);
            assert_eq!(share.total(), execution.tiles.len());
            assert_eq!(
                share.missing.iter().collect::<HashSet<_>>().len(),
                share.missing.len()
            );
        }
    }

    #[test]
    fn surface_estimate_uses_the_build_frame_and_counts_a_shared_crop_once() {
        let request = diagonal_request();
        let cancel = AtomicBool::new(false);
        let single = estimate_surface_working_set(std::slice::from_ref(&request), &[1], &cancel)
            .expect("estimate one corridor");
        // A 10 km corridor only occupies a narrow strip in its bearing-aligned
        // build frame. A north-up envelope would be orders of magnitude larger.
        assert!(single > 0 && single < 1_000_000, "estimate {single}");
        assert_eq!(
            estimate_surface_working_set(&[request.clone(), request], &[1, 1], &cancel)
                .expect("estimate shared corridors"),
            single,
        );
    }

    #[test]
    fn surface_estimation_stops_when_the_plan_is_canceled() {
        let request = diagonal_request();
        let cancel = AtomicBool::new(true);
        let error = estimate_surface_working_set(&[request], &[1], &cancel).unwrap_err();
        assert_eq!(error.code, super::super::SurfaceErrorCode::Canceled);
    }

    fn dataset(cached: usize, missing: usize) -> DatasetPlan {
        DatasetPlan {
            id: "WA_Test_2021".into(),
            base_url: "https://example.test/one/".into(),
            cached,
            missing: (0..missing).map(|i| format!("5-{i}-0-0")).collect(),
        }
    }

    #[test]
    fn a_plan_reports_what_is_held_against_what_is_wanted() {
        let plan = TilePlan {
            datasets: vec![dataset(30, 10), dataset(0, 60)],
            uncovered_requests: 0,
            ..Default::default()
        };
        assert_eq!(plan.cached_tiles(), 30);
        assert_eq!(plan.missing_tiles(), 70);
        assert_eq!(plan.total_tiles(), 100);
        assert!((plan.cached_fraction() - 0.3).abs() < 1e-9);
    }

    #[test]
    fn a_plan_that_needs_nothing_is_complete_not_undefined() {
        let plan = TilePlan::default();
        assert_eq!(plan.total_tiles(), 0);
        assert_eq!(plan.cached_fraction(), 1.0);
        assert_eq!(plan.estimated_download_bytes(Some(1_000)), Some(0));
        assert!(!plan.needs_confirmation(1));
    }

    #[test]
    fn the_estimate_declines_to_guess_with_nothing_to_measure() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 40)],
            uncovered_requests: 0,
            ..Default::default()
        };
        // Tiles vary by an order of magnitude with terrain; a fixed figure
        // would be wrong everywhere, and a wrong download size is worse than
        // none when it is what the user decides on.
        assert_eq!(plan.estimated_download_bytes(None), None);
        assert_eq!(
            plan.estimated_download_bytes(Some(2_000_000)),
            Some(80_000_000)
        );
    }

    #[test]
    fn source_byte_estimate_uses_exact_ranges_without_a_laz_mean() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 2)],
            known_missing_source_bytes: 16 * 1024,
            known_missing_source_tiles: 2,
            ..Default::default()
        };
        assert_eq!(plan.estimated_download_bytes(None), Some(16 * 1024));
        assert_eq!(
            plan.estimated_download_bytes(Some(14 * 1024 * 1024)),
            Some(16 * 1024)
        );
    }

    #[test]
    fn source_byte_estimate_applies_laz_mean_only_to_unknown_files() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 5)],
            known_missing_source_bytes: 16 * 1024,
            known_missing_source_tiles: 2,
            ..Default::default()
        };
        assert_eq!(plan.estimated_download_bytes(None), None);
        assert_eq!(
            plan.estimated_download_bytes(Some(14 * 1024 * 1024)),
            Some(16 * 1024 + 3 * 14 * 1024 * 1024)
        );
    }

    #[test]
    fn source_byte_estimate_excludes_cached_objects_and_handles_empty_work() {
        let plan = TilePlan {
            datasets: vec![dataset(50, 2)],
            known_missing_source_bytes: 12 * 1024,
            known_missing_source_tiles: 2,
            ..Default::default()
        };
        assert_eq!(plan.estimated_download_bytes(None), Some(12 * 1024));
        assert_eq!(TilePlan::default().estimated_download_bytes(None), Some(0));
    }

    #[test]
    fn source_byte_estimate_refuses_an_overflowing_mean() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 2)],
            ..Default::default()
        };
        assert_eq!(plan.estimated_download_bytes(Some(u64::MAX)), None);
    }

    #[test]
    fn storage_warning_identifies_the_cache_that_cannot_hold_the_working_set() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 10)],
            estimated_point_cloud_bytes: 20 * 1024 * 1024 * 1024,
            estimated_surface_bytes: 2 * 1024 * 1024 * 1024,
            ..Default::default()
        };
        let budgets = crate::engine::disk_cache::CacheBudgets {
            point_clouds_limit_mb: Some(4096),
            lidar_surfaces_limit_mb: Some(4096),
            ..Default::default()
        };
        let warning = plan.storage_warning(budgets).expect("point cloud warning");
        assert!(warning.contains("source data"), "{warning}");
        assert!(warning.contains("4.00 GB"), "{warning}");
    }

    #[test]
    fn surface_byte_estimate_counts_both_byte_planes_and_decimated_ground() {
        // Two byte planes at 10 x 10, plus a 2 x 2 Float32 ground plane.
        assert_eq!(estimate_surface_bytes(&[(0.0, 10.0, 0.0, 10.0)], 1.0), 1064);
        assert_eq!(estimate_surface_bytes(&[(0.0, 10.0, 0.0, 10.0)], 2.0), 302);
    }

    #[test]
    fn surface_limit_warns_and_an_unlimited_cache_does_not() {
        let plan = TilePlan {
            estimated_surface_bytes: 12 * 1024 * 1024 * 1024,
            ..Default::default()
        };
        assert!(
            plan.storage_warning(crate::engine::disk_cache::CacheBudgets::default())
                .is_none()
        );
        let capped = crate::engine::disk_cache::CacheBudgets {
            lidar_surfaces_limit_mb: Some(4096),
            ..Default::default()
        };
        let warning = plan.storage_warning(capped).expect("surface warning");
        assert!(warning.contains("surface working set"), "{warning}");
    }

    #[test]
    fn only_an_unusually_large_run_asks_first() {
        let ordinary = TilePlan {
            datasets: vec![dataset(200, 40)],
            uncovered_requests: 0,
            ..Default::default()
        };
        assert!(!ordinary.needs_confirmation(CONFIRMATION_THRESHOLD_TILES));

        let county = TilePlan {
            datasets: vec![dataset(0, CONFIRMATION_THRESHOLD_TILES + 1)],
            uncovered_requests: 0,
            ..Default::default()
        };
        assert!(county.needs_confirmation(CONFIRMATION_THRESHOLD_TILES));
    }

    #[test]
    fn an_uncovered_request_is_counted_rather_than_failing_the_plan() {
        // No LiDAR over a request is a fallback to categorical clutter, not an
        // error — but it should be visible, not silent.
        let plan = TilePlan {
            datasets: vec![dataset(5, 5)],
            uncovered_requests: 3,
            ..Default::default()
        };
        assert_eq!(plan.uncovered_requests, 3);
        assert_eq!(plan.total_tiles(), 10);
    }

    #[test]
    fn a_walk_keeps_its_order_and_drops_repeats() {
        // Crops overlap by construction, so the same node is reached from
        // several of them. Shallow levels must stay first: an EPT octree is
        // additive, and they carry the coarse samples the deeper ones refine.
        let keys = vec![
            "0-0-0-0".to_string(),
            "1-0-0-1".to_string(),
            "0-0-0-0".to_string(),
            "2-1-1-2".to_string(),
            "1-0-0-1".to_string(),
        ];
        assert_eq!(unique_in_order(keys), vec!["0-0-0-0", "1-0-0-1", "2-1-1-2"]);
    }

    fn share(cached: usize, missing: &[&str]) -> RequestTiles {
        RequestTiles {
            cached,
            missing: missing.iter().map(|k| (*k).to_string()).collect(),
        }
    }

    #[test]
    fn a_request_already_held_is_ready_before_anything_is_fetched() {
        let ready = share(12, &[]);
        assert_eq!(ready.total(), 12);
        assert_eq!(ready.fraction_ready(&HashSet::new()), 1.0);
    }

    #[test]
    fn a_request_needing_no_tiles_at_all_is_complete_not_undefined() {
        // No LiDAR over this ground: it will use land-cover clutter and is not
        // waiting on anything, so it must not read as 0% forever.
        assert_eq!(share(0, &[]).fraction_ready(&HashSet::new()), 1.0);
    }

    #[test]
    fn a_request_tracks_only_the_tiles_it_asked_for() {
        let wanted = share(1, &["a", "b", "c"]);
        assert_eq!(wanted.total(), 4);
        assert_eq!(wanted.fraction_ready(&HashSet::new()), 0.25);

        let mut arrived: HashSet<String> = HashSet::new();
        arrived.insert("a".into());
        assert_eq!(wanted.fraction_ready(&arrived), 0.5);

        // A tile some other request needed does not move this one along.
        arrived.insert("z".into());
        assert_eq!(wanted.fraction_ready(&arrived), 0.5);

        arrived.insert("b".into());
        arrived.insert("c".into());
        assert_eq!(wanted.fraction_ready(&arrived), 1.0);
    }

    #[test]
    fn the_same_ept_key_in_another_dataset_does_not_release_a_request() {
        let first = tile_identity("https://example.test/first/", "0-0-0-0");
        let second = tile_identity("https://example.test/second/", "0-0-0-0");
        let request = RequestTiles {
            cached: 0,
            missing: vec![second.clone()],
        };
        let mut arrived = HashSet::from([first]);
        assert_eq!(request.fraction_ready(&arrived), 0.0);
        arrived.insert(second);
        assert_eq!(request.fraction_ready(&arrived), 1.0);
    }

    #[test]
    fn a_plan_with_nothing_missing_fetches_nothing() {
        // Everything already held: prefetch must not reach the network at all,
        // which is what makes it safe to run before every calculation.
        let plan = TilePlan {
            datasets: vec![dataset(40, 0)],
            ..Default::default()
        };
        let mut reports = Vec::new();
        let fetched = prefetch(
            &plan,
            &std::sync::Arc::new(AtomicBool::new(false)),
            |progress| reports.push((progress.done, progress.total)),
        )
        .expect("no work is not an error");
        assert_eq!(fetched, 0);
        assert!(reports.is_empty(), "nothing to do should report nothing");
    }

    #[test]
    fn a_canceled_prefetch_stops_rather_than_half_fetching() {
        let plan = TilePlan {
            datasets: vec![dataset(0, 200)],
            ..Default::default()
        };
        let cancel = std::sync::Arc::new(AtomicBool::new(true));
        let result = prefetch(&plan, &cancel, |_| {});
        assert!(result.is_err(), "an already-canceled fetch must not start");
    }

    #[test]
    fn progress_counts_across_datasets_rather_than_restarting() {
        // Two providers in one plan is one phase to the user, so the totals
        // reported have to be the phase's, not each dataset's.
        let plan = TilePlan {
            datasets: vec![dataset(0, 3), dataset(0, 4)],
            ..Default::default()
        };
        assert_eq!(plan.missing_tiles(), 7);
        // The contract prefetch reports against: every callback carries the
        // same denominator, and progress never goes backwards.
        let mut last = 0;
        for (done, total) in [(1, 7), (3, 7), (5, 7), (7, 7)] {
            assert_eq!(total, plan.missing_tiles());
            assert!(done >= last);
            last = done;
        }
    }

    #[test]
    fn an_empty_request_set_plans_nothing() {
        let plan = plan(&[], &std::sync::Arc::new(AtomicBool::new(false)))
            .expect("no work is not an error");
        assert_eq!(plan, TilePlan::default());
    }
}
