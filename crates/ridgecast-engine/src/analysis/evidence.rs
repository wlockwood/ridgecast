//! Bind service calculations to a completed, accepted two-way solve.
use super::{
    coverage::DenseBitSet,
    jobs::{AnalysisError, CancellationToken},
    population_weights::ServiceGrid,
    snapshot::{LinkPolicy, NetworkSnapshot},
};
use crate::engine::{
    ambient_noise::AmbientNoiseConfig,
    landcover::{LandCoverConfig, LandCoverManager},
    population::PopulationManager,
    propagation::PropagationSettings,
    site_finder::{hex_cell_polygon, latlon_to_hex_global},
    terrain::TerrainManager,
};
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::{CoverageAlgorithm, CoverageMergeMode, CoverageMode, CoverageOutcome, HexCell};
use sha2::{Digest, Sha256};
use std::{borrow::Borrow, collections::HashSet, sync::Arc};

#[derive(serde::Serialize)]
pub struct ServiceSettings<'a> {
    pub receiver: &'a ResolvedNodeProfile,
    pub method: CoverageAlgorithm,
    pub frequency_mhz: f64,
    pub range_m: f64,
    pub requested_radius_m: f64,
    pub angular_resolution_deg: f64,
    pub propagation: &'a PropagationSettings,
    pub land_cover: &'a LandCoverConfig,
    pub noise: &'a AmbientNoiseConfig,
}

impl ServiceSettings<'_> {
    /// Stream the exact source order on a worker. A missing resolved radio
    /// invalidates the run, even when all the other settings still match.
    pub fn digest<T: Borrow<ResolvedNodeProfile>>(
        &self,
        nodes: impl Iterator<Item = Option<T>>,
        current: impl Fn() -> bool,
    ) -> Option<[u8; 32]> {
        let mut hash = Sha256::new();
        // Configuration includes HashMaps. Sort keys so reloading the same
        // archive in a different process has exactly the same identity.
        let mut settings = serde_json::to_value(self).ok()?;
        settings
            .get_mut("receiver")?
            .as_object_mut()?
            .remove("name");
        settings.sort_all_objects();
        serde_json::to_writer(&mut hash, &settings).ok()?;
        for node in nodes {
            if !current() {
                return None;
            }
            let mut radio = serde_json::to_value(node?.borrow()).ok()?;
            radio.as_object_mut()?.remove("name");
            radio.sort_all_objects();
            serde_json::to_writer(&mut hash, &radio).ok()?;
        }
        current().then(|| hash.finalize().into())
    }
}

pub fn live_data(terrain: &TerrainManager, land: &LandCoverManager) -> [u64; 4] {
    [
        terrain.configuration_revision(),
        terrain.terrain_data_version(),
        land.data_revision() as u64,
        crate::engine::itm_dsm::data_revision(),
    ]
}

/// Five per-site masks, whole-domain masks, Arc allocations and per-cell
/// centers, axial IDs, uniqueness table and optional population. Existing
/// polygons and margins stay borrowed from the accepted run.
pub fn check_storage(cells: usize, nodes: usize) -> Result<(), AnalysisError> {
    let estimate = || {
        let masks = nodes.checked_mul(5)?.checked_add(4)?;
        let bytes = cells.div_ceil(64).checked_mul(8)?.checked_add(128)?;
        masks
            .checked_mul(bytes)?
            .checked_add(cells.checked_mul(96)?)
    };
    if estimate().is_none_or(|bytes| bytes > 256 * 1024 * 1024) {
        return Err(AnalysisError::InvalidInput(
            "Coverage evidence exceeds the 256 MiB analysis limit. Use a coarser grid.".into(),
        ));
    }
    Ok(())
}

/// Pinned once on acceptance. A missing completion receipt is never sufficient.
#[derive(Clone, Debug)]
pub struct CoverageSource {
    pub version: u64,
    pub contributors: Arc<[NodeId]>,
    pub mode: CoverageMode,
    pub merge: CoverageMergeMode,
    pub radius_m: f64,
    pub outcome: CoverageOutcome,
}

/// Expected identities come from the analysis snapshot, independently of the solve.
#[derive(Clone)]
pub struct CoverageNeed {
    pub version: u64,
    pub input_digest: [u8; 32],
    pub contributors: Arc<[NodeId]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageIssue {
    Incomplete,
    Superseded,
    StaleInputs,
    Contributors,
    Direction,
    Grid,
}

impl CoverageIssue {
    pub fn message(self) -> &'static str {
        match self {
            Self::Incomplete => {
                "A completed full coverage calculation with per-path availability is required."
            }
            Self::Superseded => "A newer coverage calculation superseded this result.",
            Self::StaleInputs => "Coverage inputs have changed. Recalculate coverage.",
            Self::Contributors => {
                "Calculate two-way coverage for all enabled radios together, including hidden radios used by the graph."
            }
            Self::Direction => "Two-way service requires both directions from the same radio.",
            Self::Grid => "The retained coverage grid does not match the completed solve.",
        }
    }
}

pub(super) fn validate_source(
    source: &CoverageSource,
    count: usize,
    need: &CoverageNeed,
) -> Result<(), CoverageIssue> {
    if source.mode != CoverageMode::TwoWayCoverage {
        return Err(CoverageIssue::Direction);
    }
    let receipt = source
        .outcome
        .service
        .filter(|r| r.schema == 2)
        .ok_or(CoverageIssue::Incomplete)?;
    if receipt.version != source.version || source.version != need.version {
        return Err(CoverageIssue::Superseded);
    }
    if receipt.input_digest != need.input_digest {
        return Err(CoverageIssue::StaleInputs);
    }
    if count == 0
        || receipt.cells != count
        || !source.radius_m.is_finite()
        || source.radius_m <= 0.
        || receipt.radius_m != source.radius_m
    {
        return Err(CoverageIssue::Grid);
    }
    if source.contributors.is_empty()
        || source.contributors.len() != need.contributors.len()
        || source.contributors.len() > u16::MAX as usize
    {
        return Err(CoverageIssue::Contributors);
    }
    let mut actual: HashSet<_> = source.contributors.iter().copied().collect();
    if !need.contributors.iter().all(|id| actual.remove(id)) {
        return Err(CoverageIssue::Contributors);
    }
    Ok(())
}

/// All arrays and masks use retained cell positions, including offline cells.
/// Missing directions are indexed by dense snapshot node, independently from
/// the network verdict. Polygons and raw margins are borrowed without copying.
pub struct ServiceDomain<'a> {
    pub cells: &'a [HexCell],
    pub ids: Vec<(i32, i32)>,
    pub extent: crate::headless::session::Bounds,
    pub centers: Vec<(f64, f64)>,
    pub grid: ServiceGrid,
    pub served: DenseBitSet,
    pub unknown: DenseBitSet,
    pub missing_tx: Arc<[DenseBitSet]>,
    pub missing_rx: Arc<[DenseBitSet]>,
    pub missing_directions: usize,
}

pub struct CoverageEvidence<'a> {
    pub source: CoverageSource,
    pub domain: ServiceDomain<'a>,
    pub minimum_margin_db_tenths: i16,
}

pub fn validate_coverage(
    source: &CoverageEvidence<'_>,
    need: &CoverageNeed,
) -> Result<(), CoverageIssue> {
    validate_source(&source.source, source.domain.cells.len(), need)?;
    if !source.domain.grid.index.has_two_way_inputs() {
        return Err(CoverageIssue::Direction);
    }
    Ok(())
}

impl<'a> CoverageEvidence<'a> {
    /// Build once on a worker. The sparse path convention is used only after
    /// checking the producer schema, grid and contributor set.
    pub fn build(
        source: CoverageSource,
        cells: &'a [HexCell],
        snapshot: &NetworkSnapshot,
        policy: &LinkPolicy,
        manager: Option<&PopulationManager>,
        cancel: &CancellationToken,
    ) -> Result<Self, AnalysisError> {
        cancel.check()?;
        let unavailable = |issue: CoverageIssue| AnalysisError::MissingData(issue.message().into());
        let bad = || unavailable(CoverageIssue::Grid);
        let receipt = source
            .outcome
            .service
            .ok_or_else(|| unavailable(CoverageIssue::Incomplete))?;
        let expected = CoverageNeed {
            version: source.version,
            input_digest: receipt.input_digest,
            contributors: snapshot.node_project_ids.clone(),
        };
        validate_source(&source, cells.len(), &expected).map_err(unavailable)?;
        let n = snapshot.nodes.len();
        check_storage(cells.len(), n)?;
        let (mut grid, centers) =
            ServiceGrid::with_centers(cells, snapshot, policy, manager, cancel)?;
        let masks = || {
            (0..n)
                .map(|_| {
                    cancel.check()?;
                    Ok(DenseBitSet::new(cells.len()))
                })
                .collect::<Result<Vec<_>, AnalysisError>>()
        };
        let mut missing_tx = masks()?;
        let mut missing_rx = masks()?;
        let mut served = DenseBitSet::new(cells.len());
        let mut unknown = DenseBitSet::new(cells.len());
        let mut ids = Vec::with_capacity(cells.len());
        let mut unique = HashSet::with_capacity(cells.len());
        let mut missing_directions = 0;
        let mut seen = vec![usize::MAX; n];
        let dense: std::collections::HashMap<_, _> = snapshot
            .node_project_ids
            .iter()
            .enumerate()
            .map(|(ix, &id)| (id, ix))
            .collect();
        let mut extent = crate::headless::session::Bounds {
            min_lat: f64::INFINITY,
            min_lon: f64::INFINITY,
            max_lat: f64::NEG_INFINITY,
            max_lon: f64::NEG_INFINITY,
        };
        let mut last_nodes = None;
        for (i, cell) in cells.iter().enumerate() {
            if i.is_multiple_of(1024) {
                cancel.check()?;
            }
            let (lat, lon) = centers[i];
            if cell.polygon.len() != 6
                || !(-90.0..=90.).contains(&lat)
                || !(-180.0..=180.).contains(&lon)
            {
                return Err(bad());
            }
            let (q, r) = latlon_to_hex_global(lat, lon, source.radius_m);
            if !unique.insert((q, r))
                || !cell
                    .polygon
                    .iter()
                    .zip(hex_cell_polygon(q, r, source.radius_m))
                    .all(|(&(y, x), (dy, dx))| (y - dy).abs() < 1e-11 && (x - dx).abs() < 1e-11)
            {
                return Err(bad());
            }
            for &(lat, lon) in &cell.polygon {
                extent.min_lat = extent.min_lat.min(lat);
                extent.max_lat = extent.max_lat.max(lat);
                extent.min_lon = extent.min_lon.min(lon);
                extent.max_lon = extent.max_lon.max(lon);
            }
            ids.push((q, r));
            let details = cell.best_unit.as_ref().ok_or_else(bad)?;
            if details.nodes.len() != n
                || details.directional_margins.is_empty()
                || details.directional_margins.len() > n
            {
                return Err(bad());
            }
            if !last_nodes.is_some_and(|nodes| Arc::ptr_eq(nodes, &details.nodes)) {
                for (j, node) in details.nodes.iter().enumerate() {
                    if j.is_multiple_of(1024) {
                        cancel.check()?;
                    }
                    if node.id != source.contributors[j] {
                        return Err(unavailable(CoverageIssue::Contributors));
                    }
                }
                last_nodes = Some(&details.nodes);
            }
            let mut missing = false;
            let mut paired = false;
            for (j, path) in details.directional_margins.iter().enumerate() {
                if j.is_multiple_of(1024) {
                    cancel.check()?;
                }
                let node = details
                    .nodes
                    .get(path.node_index as usize)
                    .ok_or_else(bad)?;
                let ix = *dense.get(&node.id).ok_or_else(bad)?;
                if seen[ix] == i {
                    return Err(bad());
                }
                seen[ix] = i;
                let tx = path.tx_margin_db.is_some_and(f32::is_finite);
                let rx = path.rx_margin_db.is_some_and(f32::is_finite);
                if !tx {
                    missing_tx[ix].set_bit(i);
                }
                if !rx {
                    missing_rx[ix].set_bit(i);
                }
                // The generic coverage index skips offline cells. In a
                // completed two-way solve, offline means no paired path.
                // A measured direction can still support a one-way study.
                if cell.unavailable_offline {
                    let floor = policy.minimum_margin_db_tenths as f32 / 10.;
                    for (margin, masks) in [
                        (path.tx_margin_db, &mut grid.index.downlink_masks),
                        (path.rx_margin_db, &mut grid.index.uplink_masks),
                    ] {
                        if margin.is_some_and(|m| m.is_finite() && m >= floor)
                            && let Some(masks) = masks
                        {
                            Arc::make_mut(&mut masks[ix]).set_bit(i);
                        }
                    }
                }
                missing_directions += usize::from(!tx) + usize::from(!rx);
                missing |= !tx || !rx;
                paired |= tx && rx;
                if grid.index.two_way_masks[ix].get_bit(i) {
                    served.set_bit(i);
                }
            }
            if cell.unavailable_offline == paired {
                return Err(bad());
            }
            if missing && !served.get_bit(i) {
                unknown.set_bit(i);
            }
        }
        cancel.check()?;
        if missing_directions != source.outcome.unavailable_paths {
            return Err(unavailable(CoverageIssue::Incomplete));
        }
        let missing_tx: Arc<[_]> = missing_tx.into();
        let missing_rx: Arc<[_]> = missing_rx.into();
        grid.index.evidence = Some(super::coverage::ServiceMasks {
            receipt,
            extent,
            minimum_margin_db_tenths: policy.minimum_margin_db_tenths,
            missing_directions,
            tx: missing_tx.clone(),
            rx: missing_rx.clone(),
        });
        Ok(Self {
            source,
            minimum_margin_db_tenths: policy.minimum_margin_db_tenths,
            domain: ServiceDomain {
                cells,
                ids,
                extent,
                centers,
                grid,
                served,
                unknown,
                missing_tx,
                missing_rx,
                missing_directions,
            },
        })
    }
}

/// Compatibility for analyses that can only express complete service loss.
/// A partial domain remains usable through CoverageEvidence, but cannot be
/// reduced to a positive-only grid without changing the meaning of a failure.
pub fn complete_grid(
    source: CoverageSource,
    need: &CoverageNeed,
    cells: &[HexCell],
    snapshot: &NetworkSnapshot,
    policy: &LinkPolicy,
    manager: Option<&PopulationManager>,
    cancel: &CancellationToken,
) -> Result<Option<ServiceGrid>, AnalysisError> {
    cancel.check()?;
    if validate_source(&source, cells.len(), need).is_err() {
        return Ok(None);
    }
    let evidence = match CoverageEvidence::build(source, cells, snapshot, policy, manager, cancel) {
        Ok(value) => value,
        Err(AnalysisError::MissingData(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    Ok(
        (validate_coverage(&evidence, need).is_ok() && evidence.domain.missing_directions == 0)
            .then_some(evidence.domain.grid),
    )
}
