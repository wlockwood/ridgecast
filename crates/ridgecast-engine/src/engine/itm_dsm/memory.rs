//! Capacity accounting for the graph actually kept alive by plans/contexts.
//! Equal content does not imply shared storage. Only identical Arc addresses
//! deduplicate; wrapper metadata, source selections and spare Vec capacity count.
use super::context::SurfaceContext;
use super::overlay::{FrozenLocalSurface, PreparedOverlay};
use super::plan::{ResolvedSurfaceRequest, SurfacePlan};
use crate::engine::lidar::PairRequest;
use std::collections::HashMap;
use std::sync::Arc;

/// Identity of one counted allocation: a kind tag (distinguishes overlay, raster, tile, plan and
/// so on, so a parent and its first field at the same address do not collide) and its address.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) struct Allocation(u8, usize);

#[derive(Clone, Debug, Default)]
pub(crate) struct ResidentGraph {
    entries: HashMap<Allocation, u64>,
}

/// Heap bytes reserved by `values` (capacity, not length) excluding anything its elements own.
pub(super) fn capacity<T>(values: &Vec<T>) -> u64 {
    (values.capacity() * std::mem::size_of::<T>()) as u64
}
fn rings(values: &Vec<Vec<(f64, f64)>>) -> u64 {
    capacity(values) + values.iter().map(capacity).sum::<u64>()
}
fn source(value: &crate::engine::local_raster::LocalRasterSource) -> u64 {
    (value.sha256.capacity()
        + value.name.capacity()
        + value.original_path.capacity()
        + value.cached_path.capacity()
        + value.vertical_units.capacity()
        + value.vertical_datum.capacity()) as u64
}
fn local_pair(value: &crate::engine::local_raster::LocalSurfacePair) -> u64 {
    source(&value.dsm) + source(&value.dtm) + value.derived.as_ref().map_or(0, source)
}
fn request(value: &PairRequest) -> u64 {
    (value.label.capacity()
        + value.a.node_id.capacity()
        + value.a.name.capacity()
        + value.b.node_id.capacity()
        + value.b.name.capacity()
        + value.catalog_source_id.as_ref().map_or(0, String::capacity)) as u64
        + capacity(&value.corridor_spans)
        + rings(&value.clutter_footprints)
}

impl ResidentGraph {
    /// Records `bytes` plus fixed overhead for `key`. A repeat key keeps the larger size and
    /// returns false, so shared allocations are counted once.
    fn insert(&mut self, key: Allocation, bytes: u64) -> bool {
        if let Some(previous) = self.entries.get_mut(&key) {
            *previous = (*previous).max(bytes.saturating_add(1024));
            return false;
        }
        // Reserve cache-key/allocator metadata and up to eight simultaneously
        // live ledger snapshots, including HashMap spare buckets and controls.
        self.entries.insert(key, bytes.saturating_add(1024));
        true
    }
    pub(crate) fn bytes(&self) -> u64 {
        self.entries
            .values()
            .fold(0u64, |sum, n| sum.saturating_add(*n))
    }
    pub(super) fn remove(&mut self, key: &Allocation) {
        self.entries.remove(key);
    }
    /// Keys present in `self` but not in `previous`.
    pub(super) fn added(&self, previous: &Self) -> Vec<Allocation> {
        self.entries
            .keys()
            .filter(|key| !previous.entries.contains_key(key))
            .copied()
            .collect()
    }
    pub(crate) fn extend(&mut self, other: &Self) {
        for (&key, &bytes) in &other.entries {
            self.entries
                .entry(key)
                .and_modify(|old| *old = (*old).max(bytes))
                .or_insert(bytes);
        }
    }
    #[cfg(test)]
    pub(super) fn opaque(&mut self, address: usize, bytes: u64) {
        if bytes != 0 {
            self.insert(Allocation(6, address), bytes);
        }
    }

    /// Counts an overlay, its local-surface rasters (deduplicated by `Arc` address) and any
    /// public fallback overlay.
    pub(super) fn overlay(&mut self, value: &PreparedOverlay) {
        let key = Allocation(0, value as *const _ as usize);
        let owned = std::mem::size_of::<PreparedOverlay>() as u64
            + 16
            + value
                .disk_identity
                .as_ref()
                .map_or(0, |(path, _)| path.capacity() as u64)
            + value
                .catalog_source_id
                .as_ref()
                .map_or(0, |id| id.capacity() as u64)
            + capacity(&value.local_surfaces)
            + capacity(&value.source_order)
            + value
                .local_surfaces
                .iter()
                .map(|s| s.pair.as_ref().map_or(0, local_pair) + capacity(&s.leases))
                .sum::<u64>()
            + capacity(&value.coverage_ring)
            + capacity(&value.coverage_rings)
            + value.coverage_rings.iter().map(capacity).sum::<u64>()
            + capacity(&value.obstruction)
            + value
                .obstruction
                .iter()
                .map(|r| capacity(&r.levels))
                .sum::<u64>()
            + capacity(&value.ground)
            + value
                .ground
                .iter()
                .map(|r| capacity(&r.values))
                .sum::<u64>()
            + capacity(&value.density)
            + value
                .density
                .iter()
                .map(|r| capacity(&r.percent))
                .sum::<u64>()
            + capacity(&value.support)
            + value
                .support
                .iter()
                .map(|r| capacity(&r.cells))
                .sum::<u64>()
            + capacity(&value.acquisition_ids)
            + value
                .acquisition_ids
                .iter()
                .map(|s| s.capacity() as u64)
                .sum::<u64>()
            + value.preparation_report.decoded_bytes()
            + capacity(&value.source_details)
            + value
                .source_details
                .iter()
                .map(|d| d.dataset.capacity() as u64)
                .sum::<u64>();
        self.insert(key, owned);
        self.local_surface_payloads(&value.local_surfaces);
        if let Some(fallback) = &value.public_fallback {
            self.overlay(fallback);
        }
    }

    fn local_surface_payloads(&mut self, surfaces: &[FrozenLocalSurface]) {
        for local in surfaces {
            for snapshot in std::iter::once(&local.height).chain(local.ground.as_ref()) {
                let raster = &snapshot.raster;
                self.insert(
                    Allocation(1, Arc::as_ptr(raster) as usize),
                    std::mem::size_of_val(raster.as_ref()) as u64 + 16 + source(&raster.source),
                );
                self.insert(
                    Allocation(2, Arc::as_ptr(&raster.tile) as usize),
                    std::mem::size_of_val(raster.tile.as_ref()) as u64
                        + 16
                        + raster.tile.mem_bytes() as u64,
                );
            }
            for lease in &local.leases {
                self.insert(
                    Allocation(8, Arc::as_ptr(lease) as usize),
                    std::mem::size_of_val(lease.as_ref()) as u64
                        + 16
                        + 2 * lease.path().as_os_str().len() as u64
                            * std::mem::size_of::<u16>() as u64
                        + 128,
                );
            }
        }
    }

    pub(super) fn request_plan(&mut self, value: &Arc<crate::engine::lidar::plan::RequestPlan>) {
        self.insert(
            Allocation(3, Arc::as_ptr(value) as usize),
            value.retained_bytes(),
        );
        for selection in value
            .acquisitions
            .iter()
            .filter_map(|a| a.as_ref().ok().and_then(Option::as_ref))
        {
            self.insert(
                Allocation(4, Arc::as_ptr(selection) as usize),
                selection.retained_bytes(),
            );
        }
    }

    /// Counts a plan, deliberately over-estimating: two copies of the owned data plus four times
    /// the queued per-owner partitions, then everything its resolved entries keep alive.
    pub(crate) fn plan(&mut self, value: &SurfacePlan) {
        let settings = capacity(&value.settings.itm_dsm.local_surfaces)
            + value
                .settings
                .itm_dsm
                .local_surfaces
                .iter()
                .map(local_pair)
                .sum::<u64>()
            + value
                .settings
                .p1812_complete
                .as_ref()
                .map_or(0, |s| s.revision.capacity() as u64);
        let owned = std::mem::size_of::<SurfacePlan>() as u64
            + settings
            + capacity(&value.requests)
            + value.requests.iter().map(request).sum::<u64>()
            + capacity(&value.links)
            + value
                .links
                .iter()
                .map(|l| {
                    (l.a.name.capacity() + l.b.name.capacity()) as u64
                        + capacity(&l.obstructable_spans)
                })
                .sum::<u64>()
            + capacity(&value.owners)
            + value.owners.iter().map(capacity).sum::<u64>()
            + value
                .input_error
                .as_ref()
                .map_or(0, |e| e.detail.capacity() as u64)
            + value.resolved.as_ref().map_or(0, |entries| {
                capacity(entries)
                    + entries
                        .iter()
                        .map(|e| {
                            capacity(&e.cached)
                                + e.build
                                    .as_ref()
                                    .and_then(|b| b.as_ref().err())
                                    .map_or(0, |error| error.detail.capacity() as u64)
                        })
                        .sum::<u64>()
            });
        // Reserve all queued partitions and their published intent copies up
        // front: readiness callbacks can enqueue them after a builder starts.
        // Owner incidences conservatively bound distinct per-node partitions.
        let partitions = value.owners.iter().map(|o| o.len() as u64).sum::<u64>();
        let mut queued = partitions.saturating_mul(
            std::mem::size_of::<SurfacePlan>() as u64
                + settings
                + value
                    .input_error
                    .as_ref()
                    .map_or(0, |e| e.detail.capacity() as u64),
        );
        for (index, (req, owners)) in value.requests.iter().zip(&value.owners).enumerate() {
            let resolved = value
                .resolved
                .as_ref()
                .and_then(|entries| entries.get(index));
            let bytes = request(req)
                + std::mem::size_of::<PairRequest>() as u64
                + capacity(owners)
                + std::mem::size_of::<Vec<crate::graph::models::NodeId>>() as u64
                + resolved.map_or(0, |e| {
                    std::mem::size_of::<ResolvedSurfaceRequest>() as u64
                        + capacity(&e.cached)
                        + e.build
                            .as_ref()
                            .and_then(|b| b.as_ref().err())
                            .map_or(0, |e| e.detail.capacity() as u64)
                });
            queued = queued.saturating_add(bytes.saturating_mul(owners.len() as u64));
        }
        // Two copies plus growth headroom for push-built partition containers.
        self.insert(
            Allocation(5, value as *const _ as usize),
            owned
                .saturating_mul(2)
                .saturating_add(queued.saturating_mul(4)),
        );
        if let Some(entries) = &value.resolved {
            for entry in entries {
                for surface in entry.cached.iter().chain(entry.surface.as_ref()) {
                    self.overlay(surface);
                }
                if let Some(Ok(build)) = &entry.build {
                    self.request_plan(build);
                }
            }
        }
    }

    pub(super) fn context(&mut self, value: &SurfaceContext) {
        self.plan(&value.plan);
        self.insert(
            Allocation(7, value as *const _ as usize),
            std::mem::size_of::<SurfaceContext>() as u64
                + 16
                + capacity(&value.overlays)
                + capacity(&value.preparation_failures)
                + value
                    .preparation_failures
                    .iter()
                    .map(|f| {
                        f.error.detail.capacity() as u64
                            + f.source
                                .as_ref()
                                .map_or(0, |s| s.preparation.decoded_bytes())
                    })
                    .sum::<u64>(),
        );
        for overlay in &value.overlays {
            self.overlay(overlay);
        }
    }
}

pub(super) fn overlay_bytes(value: &PreparedOverlay) -> u64 {
    let mut graph = ResidentGraph::default();
    graph.overlay(value);
    graph.bytes()
}

/// Capacity held by decoded supplied crops before native planes are admitted.
/// Shared snapshot/tile/lease Arcs are charged once, including lease bookkeeping.
pub(super) fn local_surfaces_bytes(values: &Vec<FrozenLocalSurface>) -> u64 {
    let mut graph = ResidentGraph::default();
    graph.local_surface_payloads(values);
    capacity(values)
        + values
            .iter()
            .map(|value| value.pair.as_ref().map_or(0, local_pair) + capacity(&value.leases))
            .sum::<u64>()
        + graph.bytes()
}

/// Publish allocation identities rather than whole-overlay totals: local
/// raster payloads and fallback surfaces may be shared by several overlays.
pub(super) fn track_overlay(value: &Arc<PreparedOverlay>) {
    track_overlay_in(value, &crate::engine::decoded_memory::budget());
}

pub(super) fn track_overlay_in(
    value: &Arc<PreparedOverlay>,
    budget: &crate::engine::decoded_memory::Budget,
) {
    let mut graph = ResidentGraph::default();
    graph.overlay(value);
    let address = Arc::as_ptr(value) as usize;
    if let Some(&bytes) = graph.entries.get(&Allocation(0, address)) {
        budget.track_allocation(value, (10, address), bytes);
    }
    for local in &value.local_surfaces {
        for lease in &local.leases {
            let address = Arc::as_ptr(lease) as usize;
            if let Some(&bytes) = graph.entries.get(&Allocation(8, address)) {
                budget.track_allocation(lease, (18, address), bytes);
            }
        }
        for snapshot in std::iter::once(&local.height).chain(local.ground.as_ref()) {
            let raster = &snapshot.raster;
            let address = Arc::as_ptr(raster) as usize;
            if let Some(&bytes) = graph.entries.get(&Allocation(1, address)) {
                budget.track_allocation(raster, (11, address), bytes);
            }
            let address = Arc::as_ptr(&raster.tile) as usize;
            if let Some(&bytes) = graph.entries.get(&Allocation(2, address)) {
                // Terrain providers use the same TerrainTile Arc identity.
                budget.track_allocation(&raster.tile, (0, address), bytes);
            }
        }
    }
    if let Some(fallback) = &value.public_fallback {
        track_overlay_in(fallback, budget);
    }
}
