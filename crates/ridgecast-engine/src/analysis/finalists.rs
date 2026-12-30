//! Full CPU verification uses an independent mesh, complete link proof and two-way
//! coverage run for each membership. No search or refinement runs here.
use super::{
    assumptions::ServiceObjective,
    build_options::{
        BuildPlacement, BuildSettings, MAX_PROPOSALS, Overlay, PlacementStatus, PlacementStudy,
    },
    builder::margin_policy,
    comparison::{ComparisonBase, ComparisonLinks, ComparisonSources, LinkReceipt, LinkResources},
    coverage::DenseBitSet,
    evidence::{CoverageEvidence, CoverageNeed, CoverageSource, ServiceSettings},
    jobs::{AnalysisError, CancellationToken},
    readiness::participant,
    service_policy::ServicePolicy,
    sweep::ServiceDirection,
};
use crate::{
    coverage_run::{CoverageRun, CoverageRunPolicy, ServiceData},
    engine::{
        coverage_cache::CoverageCache,
        landcover::{LandCoverConfig, LandCoverManager},
        link_cache::LinkCache,
        population::PopulationManager,
        propagation::PropagationSettings,
        site_assumptions::{SiteOriginReference, SiteScanAssumptions, validate_radio_profile},
        site_finder::constraints::PlacementInput,
        terrain::TerrainManager,
    },
    graph::{
        models::{
            HeightReference, NodeId, NodeProfile, NodeType, ResolvedNodeProfile, SystemProfile,
        },
        routing::MeshNetwork,
    },
    jobs::{
        CoverageAlgorithm, CoverageMergeMode, CoverageMode, HexCell, ServiceReceipt,
        SiteFinderResult, Wake,
    },
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

fn invalid(reason: impl Into<String>) -> AnalysisError {
    AnalysisError::InvalidInput(reason.into())
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FinalistPin {
    pub radio: ResolvedNodeProfile,
    pub scan: Option<ScanScore>,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct ScanScore {
    pub score: f32,
    pub raw: f32,
    pub missing: u32,
    pub backend: String,
    pub radius_m: f64,
    pub placement_required: bool,
}

/// This list outlives scan generations but belongs to just one document.
/// Manual pins retain their project ID. Temporary IDs never consume the
/// project's ID counter or replace a project radio.
#[derive(Clone, Default, Debug, PartialEq, serde::Serialize)]
pub struct FinalistPins(Vec<FinalistPin>);

impl FinalistPins {
    pub fn sites(&self) -> &[FinalistPin] {
        &self.0
    }

    pub fn remove(&mut self, id: NodeId) {
        self.0.retain(|pin| pin.radio.id != id);
    }

    fn add(&mut self, pin: FinalistPin) -> Result<NodeId, AnalysisError> {
        let r = &pin.radio;
        if self.0.len() >= MAX_PROPOSALS {
            return Err(invalid("Keep at most ten finalist pins."));
        }
        if self
            .0
            .iter()
            .any(|p| p.radio.id == r.id || (p.radio.lat, p.radio.lon) == (r.lat, r.lon))
        {
            return Err(invalid(
                "Already pinned. Remove the old pin before replacing it.",
            ));
        }
        validate_radio_profile("pin", r).map_err(invalid)?;
        if !(-90. ..=90.).contains(&r.lat) || !(-180. ..=180.).contains(&r.lon) {
            return Err(invalid("Invalid pin coordinates."));
        }
        let id = r.id;
        self.0.push(pin);
        Ok(id)
    }

    pub fn manual(&mut self, mesh: &MeshNetwork, id: NodeId) -> Result<NodeId, AnalysisError> {
        BuildSettings {
            service: ServiceObjective::Local,
            ..Default::default()
        }
        .preflight(mesh, &[id])?;
        self.add(FinalistPin {
            radio: mesh
                .resolve_node(id)
                .ok_or_else(|| invalid("Missing proposal."))?,
            scan: None,
        })
    }

    pub fn scan(
        &mut self,
        mesh: &MeshNetwork,
        site: &SiteFinderResult,
        saved: &SiteScanAssumptions,
    ) -> Result<NodeId, AnalysisError> {
        if mesh.node_count() > 512
            || !site.score.is_finite()
            || !site.base_score.is_finite()
            || !site.resolution_m.is_finite()
            || site.resolution_m <= 0.
        {
            return Err(invalid(
                "Invalid scan score or too many nodes for verification.",
            ));
        }
        saved.radio.validate().map_err(invalid)?;
        saved.scan_mode().map_err(invalid)?;
        let origin = site
            .evaluated_origin
            .ok_or_else(|| invalid("This scan has no evaluated origin."))?;
        let mut radio = saved.radio.transmitter.clone();
        radio.lat = origin.lat;
        radio.lon = origin.lon;
        radio.node_type = NodeType::Repeater;
        // A search result records a bearing. Never turn that into a new live lock.
        radio.antenna_azimuth_target_id = None;
        if origin.reference == SiteOriginReference::CanopyTop {
            radio.antenna_height_reference = HeightReference::Surface;
        }
        radio.id = (1..=NodeId::MAX)
            .rev()
            .find(|id| mesh.get_node(*id).is_none() && !self.0.iter().any(|p| p.radio.id == *id))
            .ok_or_else(|| invalid("No temporary site ID available."))?;
        self.add(FinalistPin {
            radio,
            scan: Some(ScanScore {
                score: site.score,
                raw: site.base_score,
                missing: site.count_unavailable,
                backend: saved.backend.clone(),
                radius_m: site.resolution_m,
                placement_required: saved.placement.is_some(),
            }),
        })
    }
}

fn same_radio(a: &ResolvedNodeProfile, mut b: ResolvedNodeProfile) -> bool {
    b.name.clone_from(&a.name);
    a == &b
}

impl FinalistPin {
    pub(super) fn project(&self, mesh: &mut MeshNetwork) -> Result<(), AnalysisError> {
        let r = &self.radio;
        if self.scan.is_some() {
            if mesh.get_node(r.id).is_some() {
                return Err(invalid(
                    "A temporary pin ID is now in use. Remove and pin again.",
                ));
            }
            let system_id = if let Some(calibration) = r.calibration {
                let id = mesh.unused_system_id();
                mesh.add_system(SystemProfile {
                    id: id.clone(),
                    calibration: Some(calibration),
                    ..Default::default()
                });
                Some(id)
            } else {
                None
            };
            mesh.add_node(NodeProfile {
                id: r.id,
                lat: r.lat,
                lon: r.lon,
                name: r.name.clone(),
                radio: r.radio,
                system_id,
                tx_power_dbm: Some(r.tx_power_dbm),
                rx_sensitivity_dbm: Some(r.rx_sensitivity_dbm),
                receiver_noise_figure_db: Some(r.receiver_noise_figure_db),
                noise_equivalent_bandwidth_hz: Some(r.noise_equivalent_bandwidth_hz),
                equipment_configuration_id: Some(r.equipment_configuration_id.clone()),
                noise_floor_mode: r.noise_floor_mode,
                measured_noise_floors: r.measured_noise_floors.clone(),
                antenna_gain_dbi: Some(r.antenna_gain_dbi),
                antenna_height_agl: Some(r.antenna_height_agl),
                antenna_height_reference: Some(r.antenna_height_reference),
                system_loss_db: Some(r.system_loss_db),
                antenna_directional: Some(r.antenna_directional),
                antenna_azimuth_deg: Some(r.antenna_azimuth_deg),
                antenna_front_to_back_db: Some(r.antenna_front_to_back_db),
                antenna_elevation_deg: r.antenna_elevation_deg,
                antenna_pattern: r.antenna_pattern.clone(),
                antenna_vertical_response: r.antenna_vertical_response.clone(),
                coverage_range_m: r.coverage_range_m,
                coverage_resolution_m: r.coverage_resolution_m,
                coverage_angular_resolution_deg: r.coverage_angular_resolution_deg,
                ..Default::default()
            });
        }
        if !mesh
            .resolve_node(r.id)
            .is_some_and(|live| same_radio(r, live))
        {
            return Err(invalid(format!(
                "Proposal #{} changed. Review and pin again.",
                r.id
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct FinalistSettings {
    pub receiver: ResolvedNodeProfile,
    pub propagation: PropagationSettings,
    pub land_cover: LandCoverConfig,
    pub algorithm: CoverageAlgorithm,
    pub requested_radius_m: f64,
    pub range_m: f64,
    pub angular_resolution_deg: f64,
    pub margin_db: f64,
    pub direction: ServiceDirection,
    pub service: ServiceObjective,
}

#[derive(Clone)]
pub struct FinalistSources {
    root: PathBuf,
    terrain: Arc<TerrainManager>,
    land: Arc<LandCoverManager>,
    population: Arc<PopulationManager>,
    captured: ComparisonSources,
    deletion_revision: u64,
}

impl FinalistSources {
    /// Nonblocking desktop capture. Defer acceptance during crop refresh.
    pub fn ready(
        root: PathBuf,
        terrain: Arc<TerrainManager>,
        land: Arc<LandCoverManager>,
        population: Arc<PopulationManager>,
    ) -> Option<Self> {
        let captured = ComparisonSources::ready(&terrain, &land, &population)?;
        Some(Self {
            deletion_revision: terrain.scene_deletion_revision(),
            root,
            terrain,
            land,
            population,
            captured,
        })
    }

    pub fn new(
        root: PathBuf,
        terrain: Arc<TerrainManager>,
        land: Arc<LandCoverManager>,
        population: Arc<PopulationManager>,
    ) -> Self {
        let captured = ComparisonSources::capture(&terrain, &land, &population);
        Self {
            deletion_revision: terrain.scene_deletion_revision(),
            root,
            terrain,
            land,
            population,
            captured,
        }
    }

    pub(super) fn check(&self) -> Result<(), AnalysisError> {
        if self.deletion_revision != self.terrain.scene_deletion_revision() {
            return Err(ComparisonSources::changed());
        }
        self.captured.check(ComparisonSources::capture(
            &self.terrain,
            &self.land,
            &self.population,
        ))
    }

    pub fn current(&self, other: &Self) -> bool {
        self.root == other.root
            && self.deletion_revision == other.deletion_revision
            && Arc::ptr_eq(&self.terrain, &other.terrain)
            && Arc::ptr_eq(&self.land, &other.land)
            && Arc::ptr_eq(&self.population, &other.population)
            && self.captured.check(other.captured).is_ok()
    }
}

pub struct FinalistRequest {
    pub mesh: MeshNetwork,
    pub pins: FinalistPins,
    pub selected: Vec<NodeId>,
    pub placement: Option<PlacementInput>,
    pub sources: FinalistSources,
    pub settings: FinalistSettings,
}

pub type GridIndex = HashMap<(i32, i32), usize>;

/// Only the verifier can bind a row to its original project and source set.
/// Public report fields may be read or cloned without granting provenance
/// to changed settings, memberships, receipts or totals.
#[derive(Clone)]
struct VerifiedInput {
    baseline: [u8; 32],
    sources: FinalistSources,
}

impl std::fmt::Debug for VerifiedInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedInput")
            .field("baseline", &self.baseline)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct VerifiedOption {
    #[serde(skip)]
    input: Arc<VerifiedInput>,
    #[serde(skip)]
    evidence: [u8; 32],
    pub schema: u8,
    pub pins: Arc<FinalistPins>,
    pub sites: Vec<ResolvedNodeProfile>,
    pub contributors: Vec<NodeId>,
    pub hubs: Vec<NodeId>,
    pub connected: Vec<NodeId>,
    pub served_cells: usize,
    pub gained_cells: u64,
    pub lost_cells: u64,
    pub reconnected: Vec<NodeId>,
    /// Local pin footprint, before hub eligibility and overlap with baseline.
    pub local_cells: usize,
    pub overlap_cells: usize,
    pub base_digest: [u8; 32],
    pub grid_digest: [u8; 32],
    pub settings: Arc<FinalistSettings>,
    pub frequency_mhz: f64,
    pub effective_margin_db: f64,
    pub coverage: ServiceReceipt,
    pub link_receipt: Option<LinkReceipt>,
    pub link_digest: [u8; 32],
    pub placement: Option<Arc<BuildPlacement>>,
    #[serde(skip)]
    pub grid: Arc<GridIndex>,
    #[serde(skip)]
    pub overlay: Arc<Overlay>,
}

impl VerifiedOption {
    fn evidence_digest(&self) -> Result<[u8; 32], AnalysisError> {
        let mut hash = Sha256::new();
        hash.update(b"ridgecast/full-cpu-decision/v1");
        hash.update(self.input.baseline);
        hash.update((self.grid.len() as u64).to_le_bytes());
        serde_json::to_writer(&mut hash, self).map_err(|e| invalid(e.to_string()))?;
        Ok(hash.finalize().into())
    }

    pub(super) fn current_for(&self, baseline: [u8; 32]) -> bool {
        baseline == self.input.baseline
            && self.input.sources.check().is_ok()
            && self
                .placement
                .as_ref()
                .is_none_or(|p| p.check_terrain(&self.input.sources.terrain).is_ok())
            && self.evidence_digest().is_ok_and(|d| d == self.evidence)
    }
}

impl FinalistRequest {
    /// Used when checking the live project, including after display-only edits.
    pub fn same_network(&self, live: &MeshNetwork) -> bool {
        let saved = &self.mesh;
        if live.node_count() > 512
            || live.frequency_mhz != saved.frequency_mhz
            || live.config.ambient_noise != saved.config.ambient_noise
            || live.config.snr_color_marginal != saved.config.snr_color_marginal
        {
            return false;
        }
        if saved.topology_revision() == live.topology_revision()
            && saved.node_list_identity() == live.node_list_identity()
            && Arc::ptr_eq(&saved.systems, &live.systems)
        {
            return true;
        }
        live.nodes().filter(|p| participant(p)).count()
            == saved.nodes().filter(|p| participant(p)).count()
            && saved.nodes().filter(|p| participant(p)).all(|n| {
                live.get_node(n.id)
                    .is_some_and(|p| participant(p) && n.is_backbone == p.is_backbone)
                    && saved
                        .resolve_node(n.id)
                        .zip(live.resolve_node(n.id))
                        .is_some_and(|(a, b)| same_radio(&a, b))
            })
            && self
                .pins
                .sites()
                .iter()
                .all(|p| p.scan.is_none() || live.get_node(p.radio.id).is_none())
    }

    fn study_mesh(&self) -> Result<MeshNetwork, AnalysisError> {
        if self.mesh.node_count() > 512
            || self.mesh.link_count() > 512 * 511
            || !(1..=2).contains(&self.selected.len())
            || self.selected.first() == self.selected.get(1)
            || self
                .selected
                .iter()
                .any(|id| !self.pins.0.iter().any(|p| p.radio.id == *id))
        {
            return Err(invalid(
                "Choose one or two distinct pins. Verification supports up to 512 nodes.",
            ));
        }
        self.project_pins()
    }

    fn project_pins(&self) -> Result<MeshNetwork, AnalysisError> {
        let s = &self.settings;
        if !(10. ..=5000.).contains(&s.requested_radius_m)
            || !(100. ..=500000.).contains(&s.range_m)
            || !(0.1..=45.).contains(&s.angular_resolution_deg)
            || !(-300. ..=300.).contains(&s.margin_db)
            || !self.mesh.frequency_mhz.is_finite()
            || self.mesh.frequency_mhz <= 0.
        {
            return Err(invalid(
                "Check frequency, margin, coverage range, radius and angular resolution.",
            ));
        }
        validate_radio_profile("receiver", &s.receiver).map_err(invalid)?;
        let mut mesh = self.mesh.analysis_source_snapshot();
        mesh.clear_links();
        let mut ids = Vec::new();
        for p in &self.pins.0 {
            if self.selected.contains(&p.radio.id)
                && p.scan.as_ref().is_some_and(|v| v.placement_required)
                && !self
                    .placement
                    .as_ref()
                    .is_some_and(|x| x.settings().active())
            {
                return Err(invalid(
                    "Review and enable placement constraints for this constrained scan pin.",
                ));
            }
            p.project(&mut mesh)?;
            ids.push(p.radio.id);
        }
        // A dangling target ID or missing system must never bind a temporary
        // pin to a baseline antenna.
        for node in self.mesh.nodes().filter(|n| participant(n)) {
            if !self
                .mesh
                .resolve_node(node.id)
                .zip(mesh.resolve_node(node.id))
                .is_some_and(|(original, projected)| original == projected)
            {
                return Err(invalid(
                    "A temporary pin would change an existing radio. Review antenna locks and systems.",
                ));
            }
        }
        BuildSettings {
            service: s.service,
            ..Default::default()
        }
        .preflight(&mesh, &ids)?;
        if !mesh.nodes().any(|n| participant(n) && !ids.contains(&n.id)) {
            return Err(invalid(
                "Leave an enabled baseline radio outside the pinned shortlist.",
            ));
        }
        Ok(mesh)
    }

    pub(super) fn link_source(
        &self,
        footprint: &[ResolvedNodeProfile],
        cancel: &CancellationToken,
    ) -> Result<Option<[u8; 32]>, AnalysisError> {
        let s = &self.settings;
        let src = &self.sources;
        if s.service == ServiceObjective::Local {
            return Ok(None);
        }
        ComparisonLinks::check_propagation(&s.propagation)?;
        let digest = LinkCache::new(&src.root).source_fingerprint(
            &src.terrain,
            &src.land,
            &s.propagation,
            footprint,
            || !cancel.is_canceled(),
        );
        cancel.check()?;
        digest.map(Some).ok_or_else(|| AnalysisError::MissingData(
            "Cannot verify link terrain and surface sources. Check the enabled layers and retry.".into()
        ))
    }

    pub(super) fn data(&self) -> ServiceData<'_> {
        ServiceData {
            terrain: &self.sources.terrain,
            land_cover: &self.sources.land,
            settings: &self.settings.propagation,
            noise: &self.mesh.config.ambient_noise,
            range_m: self.settings.range_m,
        }
    }
}

struct Scenario {
    mesh: MeshNetwork,
    sites: Vec<ResolvedNodeProfile>,
    run: CoverageRun,
}

impl FinalistRequest {
    fn scenario(
        &self,
        mesh: &MeshNetwork,
        active: &[NodeId],
        version: u64,
    ) -> Result<Scenario, AnalysisError> {
        let mut mesh = mesh.analysis_source_snapshot();
        let mut sites = Vec::new();
        for pin in &self.pins.0 {
            if active.contains(&pin.radio.id) {
                sites.push(pin.radio.clone());
            } else {
                let mut node = mesh
                    .get_node(pin.radio.id)
                    .ok_or_else(|| invalid("Missing proposed site."))?
                    .clone();
                node.enabled = false;
                mesh.update_node(node.id, node);
            }
        }
        sites.sort_by_key(|n| n.id);
        let s = &self.settings;
        let mut nodes = Vec::new();
        for p in mesh.nodes().filter(|n| participant(n)) {
            let node = mesh
                .resolve_node(p.id)
                .ok_or_else(|| invalid("Missing contributor."))?;
            validate_radio_profile("contributor", &node).map_err(invalid)?;
            if !(-89. ..=89.).contains(&node.lat)
                || !(-180. ..=180.).contains(&node.lon)
                || !(100. ..=500000.).contains(&node.coverage_range_m.unwrap_or(s.range_m))
            {
                return Err(invalid(
                    "Use latitudes within ±89°, valid longitudes and ranges of 100–500,000 m.",
                ));
            }
            nodes.push(node);
        }
        nodes.sort_by_key(|node| node.id);
        let run = CoverageRun {
            shared_surface_context: Default::default(),
            nodes,
            is_preview: false,
            target_nodes: None,
            policy: CoverageRunPolicy::Verify,
            test_node: s.receiver.clone(),
            mode: CoverageMode::TwoWayCoverage,
            merge_mode: CoverageMergeMode::MaxFadeMargin,
            algorithm: s.algorithm,
            frequency_mhz: mesh.frequency_mhz,
            snr_threshold: f64::from(margin_policy(s.margin_db).minimum_margin_db_tenths) / 10.,
            best_unit_threshold: 0.,
            snr_good: 20.,
            snr_fair: 10.,
            snr_marginal: 0.,
            smooth_coverage_colors: false,
            hex_resolution_m: s.requested_radius_m,
            range_m: s.range_m,
            angular_resolution_deg: s.angular_resolution_deg,
            visible_bounds: None,
            best_unit_palette: crate::coverage_run::BEST_UNIT_PALETTE.to_vec(),
            land_cover_config: s.land_cover.clone(),
            propagation: s.propagation.clone(),
            ambient_noise: mesh.config.ambient_noise.clone(),
            terrain: self.sources.terrain.clone(),
            land_cover: self.sources.land.clone(),
            cache: Arc::new(Mutex::new(CoverageCache::new(&self.sources.root))),
            gpu: None,
            use_gpu_acceleration: false,
            lidar_storage: Default::default(),
            cancel_flag: Arc::new(AtomicU64::new(version)),
            version,
            is_height_study: false,
            study_budget: None,
            on_budget_exceeded: None,
            on_missing_terrain: None,
        };
        Ok(Scenario { mesh, sites, run })
    }
}

fn solve_coverage(
    run: CoverageRun,
    cancel: &CancellationToken,
) -> Result<(CoverageSource, Vec<HexCell>, CoverageNeed), AnalysisError> {
    let settings = ServiceSettings {
        receiver: &run.test_node,
        method: run.algorithm,
        frequency_mhz: run.frequency_mhz,
        range_m: run.range_m,
        requested_radius_m: run.hex_resolution_m,
        angular_resolution_deg: run.angular_resolution_deg,
        propagation: &run.propagation,
        land_cover: &run.land_cover_config,
        noise: &run.ambient_noise,
    };
    let digest = settings.digest(run.nodes.iter().map(Some), || !cancel.is_canceled());
    cancel.check()?;
    let need = CoverageNeed {
        version: run.version,
        contributors: run.nodes.iter().map(|n| n.id).collect(),
        input_digest: digest.ok_or_else(|| invalid("Cannot bind the finalist radio settings."))?,
    };
    let generation = run.cancel_flag.clone();
    let radius = run.hex_resolution_m;
    let (tx, rx) = mpsc::sync_channel(2);
    let worker = std::thread::Builder::new()
        .name("finalist-coverage".into())
        .spawn(move || run.run(tx, Wake::noop()))
        .map_err(|e| AnalysisError::ComputationFailed(e.to_string()))?;
    let result = (|| {
        let mut cells = Vec::new();
        let mut actual = None;
        loop {
            cancel.check()?;
            let update = match rx.recv_timeout(Duration::from_millis(20)) {
                Ok(v) => v,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err(AnalysisError::MissingData("Incomplete Full CPU coverage. Check local terrain and reduce range to fit the terrain cache.".into())),
            };
            if update.is_preview
                || update.version != need.version
                || update.grid_resolution_m.is_some_and(|r| r != radius)
            {
                return Err(invalid("Superseded or inconsistent Full CPU grid."));
            }
            if update.grid_resolution_m.is_some() {
                actual = update.grid_resolution_m;
            }
            let count = cells.len().saturating_add(update.hexes.len());
            super::evidence::check_storage(count, need.contributors.len())?;
            super::build_options::check_storage(count, 2, 2)?;
            cells.extend(update.hexes);
            if update.is_finished {
                let outcome = update.outcome.ok_or_else(|| {
                    AnalysisError::MissingData("No Full CPU completion receipt.".into())
                })?;
                if outcome.unavailable_paths > 0
                    || outcome.surface_fallback_radios > 0
                    || outcome.modeled_obstruction_missing_paths > 0
                {
                    return Err(AnalysisError::MissingData(format!(
                        "Incomplete Full CPU evidence. {} missing radio paths, {} radios using surface fallback, {} missing obstruction profiles. Prepare terrain, enabled land cover and surface layers and retry.",
                        outcome.unavailable_paths,
                        outcome.surface_fallback_radios,
                        outcome.modeled_obstruction_missing_paths
                    )));
                }
                if actual != Some(radius) || !update.solved_new_coverage {
                    return Err(invalid("No independent Full CPU grid was completed."));
                }
                return Ok((
                    CoverageSource {
                        version: need.version,
                        contributors: need.contributors.clone(),
                        mode: CoverageMode::TwoWayCoverage,
                        merge: CoverageMergeMode::MaxFadeMargin,
                        radius_m: radius,
                        outcome,
                    },
                    cells,
                    need,
                ));
            }
        }
    })();
    generation.fetch_add(1, Ordering::Release);
    drop(rx);
    worker
        .join()
        .map_err(|_| AnalysisError::ComputationFailed("Full CPU worker stopped.".into()))?;
    cancel.check()?;
    result
}

struct Solved {
    sites: Vec<ResolvedNodeProfile>,
    radios: Vec<ResolvedNodeProfile>,
    served: Vec<usize>,
    local: Vec<usize>,
    links: Option<LinkReceipt>,
    receipt: ServiceReceipt,
    link_digest: [u8; 32],
    hubs: Vec<NodeId>,
    connected: Vec<NodeId>,
}

/// The merged domain can be nonempty even if one radio's entire footprint
/// falls between grid centers. The coincident cell uses a placeholder, while
/// a sampled path below the service threshold still counts as evidence.
fn require_samples(
    radios: &[ResolvedNodeProfile],
    cells: &[HexCell],
    radius_m: f64,
    range_m: f64,
    cancel: &CancellationToken,
) -> Result<(), AnalysisError> {
    let mut sampled = vec![false; radios.len()];
    for (i, cell) in cells.iter().enumerate() {
        if i.is_multiple_of(1024) {
            cancel.check()?;
        }
        if let Some(details) = &cell.best_unit {
            for path in &details.directional_margins {
                let index = path.node_index as usize;
                if path.tx_margin_db.is_some_and(f32::is_finite)
                    && path.rx_margin_db.is_some_and(f32::is_finite)
                    && let Some(found) = sampled.get_mut(index)
                    && !*found
                {
                    let radio = &radios[index];
                    let (lat, lon) = cell.center();
                    *found = crate::engine::terrain::haversine_distance_m(
                        radio.lat, radio.lon, lat, lon,
                    ) >= CoverageRun::MIN_PATH_DISTANCE_M;
                }
            }
        }
    }
    if let Some(index) = sampled.iter().position(|found| !found) {
        let radio = &radios[index];
        return Err(AnalysisError::MissingData(format!(
            "No two-way samples away from radio #{} with range {} m on the actual {radius_m} m radius grid. Use a finer grid, reduce the study extent or review the radio range.",
            radio.id,
            radio.coverage_range_m.unwrap_or(range_m)
        )));
    }
    Ok(())
}

/// Inspect validated evidence before the raw paths are released. Observations
/// must stay private until the whole batch passes its final source checks.
type Observe<'a> =
    dyn FnMut(NodeId, &ComparisonBase<'_>, &CoverageSource) -> Result<(), AnalysisError> + 'a;
type ObserveMembers<'a> = dyn FnMut(&[ResolvedNodeProfile], &ComparisonBase<'_>, &CoverageSource) -> Result<(), AnalysisError>
    + 'a;

impl FinalistRequest {
    fn solve(
        &self,
        scenario: Scenario,
        grid: &mut GridIndex,
        cancel: &CancellationToken,
        observe: &mut ObserveMembers<'_>,
    ) -> Result<Solved, AnalysisError> {
        let Scenario {
            mesh,
            sites,
            mut run,
        } = scenario;
        let src = &self.sources;
        src.check()?;
        let radios = run.nodes.clone();
        let hubs: Vec<_> = radios
            .iter()
            .filter(|n| mesh.get_node(n.id).is_some_and(|p| p.is_backbone))
            .map(|n| n.id)
            .collect();
        let s = &self.settings;
        let mut policy = ServicePolicy::mesh(hubs.clone(), s.direction, margin_policy(s.margin_db));
        policy.objective = s.service;
        let links = ComparisonLinks::fresh(
            &mesh,
            policy.clone(),
            LinkResources {
                root: &src.root,
                terrain: &src.terrain,
                land_cover: &src.land,
                population: &src.population,
                propagation: &s.propagation,
                config: &s.land_cover,
            },
            cancel,
        )?;
        // Use fresh worker reads as for the link proof. Keep the terrain
        // view shared with placement throughout the batch.
        cancel.check()?;
        run.land_cover = Arc::new(
            src.land
                .fork_for_link_cache()
                .ok_or_else(ComparisonSources::changed)?,
        );
        let terrain = run.terrain.clone();
        let land = run.land_cover.clone();
        let (source, cells, need) = solve_coverage(run, cancel)?;
        let receipt = source.outcome.service.ok_or_else(|| {
            AnalysisError::MissingData(
                "No stable terrain and coverage receipt. Check source layers and retry.".into(),
            )
        })?;
        if receipt.method != s.algorithm
            || receipt.live_data != Some(super::evidence::live_data(&terrain, &land))
        {
            return Err(ComparisonSources::changed());
        }
        require_samples(&radios, &cells, source.radius_m, s.range_m, cancel)?;
        let evidence = CoverageEvidence::build(
            source.clone(),
            &cells,
            links.graph(),
            &policy.links,
            None,
            cancel,
        )?;
        let base = ComparisonBase::new(links.inputs(Some(evidence), Some(&need), None)?, cancel)?;
        observe(&sites, &base, &source)?;
        let masks = policy.site_masks(base.snapshot(), &base.domain().grid.index)?;
        let mut footprint = DenseBitSet::new(cells.len());
        for site in &sites {
            let index = base
                .snapshot()
                .node_project_ids
                .binary_search(&site.id)
                .map_err(|_| invalid("Missing finalist footprint."))?;
            footprint.union_with(&masks[index]);
        }
        let mut served = Vec::new();
        let mut local = Vec::new();
        for (i, &cell) in base.domain().ids.iter().enumerate() {
            if i.is_multiple_of(1024) {
                cancel.check()?;
                super::build_options::check_storage(grid.len() + 1024, 2, 2)?;
            }
            let next = grid.len();
            let index = *grid.entry(cell).or_insert(next);
            if base.baseline_served().get_bit(i) {
                served.push(index);
            }
            if footprint.get_bit(i) {
                local.push(index);
            }
        }
        let connected = base
            .snapshot()
            .node_project_ids
            .iter()
            .zip(base.baseline_connected())
            .filter_map(|(&id, &yes)| yes.then_some(id))
            .collect();
        src.check()?;
        Ok(Solved {
            sites,
            radios,
            served,
            local,
            links: base.study().link_receipt,
            receipt,
            link_digest: base.study().link_digest,
            hubs,
            connected,
        })
    }
}

/// Each scenario uses the same actual grid. A completed sparse join covers
/// every in-range cell, so an absent cell lies outside all of that scenario's
/// footprints. Missing paths inside a footprint fail the whole verification.
pub fn verify_finalists(
    request: &FinalistRequest,
    cancel: &CancellationToken,
) -> Result<Vec<VerifiedOption>, AnalysisError> {
    verify_observing(request, cancel, &mut |_, _, _| Ok(()))
}

pub(super) fn verify_observing(
    request: &FinalistRequest,
    cancel: &CancellationToken,
    observe: &mut Observe<'_>,
) -> Result<Vec<VerifiedOption>, AnalysisError> {
    verify_batch(request, None, cancel, &mut |sites, base, source| {
        if let [site] = sites {
            observe(site.id, base, source)?;
        }
        Ok(())
    })
}

/// A sensitivity proof cannot be applied as a build. In particular, the
/// all-host domain is evidence of the grid, never an extra competing option.
#[derive(serde::Serialize)]
pub(super) struct PairStudy {
    pub baseline: PairReceipt,
    pub choices: [PairReceipt; 2],
    pub domain: PairReceipt,
    pub grid_digest: [u8; 32],
    pub grid_cells: usize,
}

#[derive(serde::Serialize)]
pub(super) struct PairReceipt {
    pub sites: Vec<NodeId>,
    pub contributors: Vec<NodeId>,
    pub coverage: ServiceReceipt,
    pub link_receipt: Option<LinkReceipt>,
    pub link_digest: [u8; 32],
}

impl From<VerifiedOption> for PairReceipt {
    fn from(row: VerifiedOption) -> Self {
        Self {
            sites: row.sites.iter().map(|s| s.id).collect(),
            contributors: row.contributors,
            coverage: row.coverage,
            link_receipt: row.link_receipt,
            link_digest: row.link_digest,
        }
    }
}

type ObservePair<'a> =
    dyn FnMut([NodeId; 2], &ComparisonBase<'_>, &CoverageSource) -> Result<(), AnalysisError> + 'a;

/// Here selected is the entire willing-host pool. Preserve A/B order and
/// normalize IDs within each pair. Publish observations only after success.
pub(super) fn verify_pairs(
    request: &FinalistRequest,
    mut pairs: [[NodeId; 2]; 2],
    cancel: &CancellationToken,
    observe: &mut ObservePair<'_>,
) -> Result<PairStudy, AnalysisError> {
    cancel.check()?;
    let pool = &request.selected;
    for pair in &mut pairs {
        pair.sort_unstable();
    }
    if !(3..=8).contains(&pool.len())
        || request.pins.sites().len() != pool.len()
        || request
            .pins
            .sites()
            .iter()
            .any(|p| p.scan.is_some() || !pool.contains(&p.radio.id))
        || request.placement.is_some()
        || request.mesh.node_count() > 32
        || request.mesh.link_count() > 32 * 31
        || pairs[0] == pairs[1]
        || pairs
            .iter()
            .any(|[a, b]| a == b || !pool.contains(a) || !pool.contains(b))
    {
        return Err(invalid(
            "Choose two different pairs from all 3–8 pinned project hosts, without placement screening. Maximum 32 project nodes.",
        ));
    }
    let rows = verify_batch(request, Some(pairs), cancel, &mut |sites, base, source| {
        if let [a, b] = sites {
            observe([a.id, b.id], base, source)?;
        }
        Ok(())
    })?;
    let [baseline, a, b, domain]: [VerifiedOption; 4] = rows
        .try_into()
        .map_err(|_| invalid("Incomplete pair study."))?;
    Ok(PairStudy {
        grid_digest: domain.grid_digest,
        grid_cells: domain.grid.len(),
        baseline: baseline.into(),
        choices: [a.into(), b.into()],
        domain: domain.into(),
    })
}

fn verify_batch(
    request: &FinalistRequest,
    pairs: Option<[[NodeId; 2]; 2]>,
    cancel: &CancellationToken,
    observe: &mut ObserveMembers<'_>,
) -> Result<Vec<VerifiedOption>, AnalysisError> {
    cancel.check()?;
    let src = &request.sources;
    src.check()?;
    let s = &request.settings;
    let _guard = crate::engine::propagation::enter_settings_snapshot(s.propagation.clone());
    let mesh = if pairs.is_some() {
        request.project_pins()?
    } else {
        request.study_mesh()?
    };
    let input = Arc::new(VerifiedInput {
        baseline: super::alternative::baseline_digest(&request.mesh, &|| cancel.is_canceled())
            .map_err(|e| {
                if cancel.is_canceled() {
                    AnalysisError::Canceled
                } else {
                    invalid(e)
                }
            })?,
        sources: src.clone(),
    });
    let mut ids = request.selected.clone();
    ids.sort_unstable();
    // Freeze all selected sites, even those later screened out. The service
    // footprint covers at least 100 m around each site, including E4's four
    // 30 m slope samples. Connected runs also bind the full link corridors.
    let data = request.data();
    let footprint = request.scenario(&mesh, &ids, 0)?.run.nodes;
    let expected = data.analysis_digest(&footprint, cancel)?;
    let links = || request.link_source(&footprint, cancel);
    let expected_links = links()?;
    src.check()?;
    let terrain = Arc::new(src.terrain.fork_for_link_cache());
    let placement = request
        .placement
        .as_ref()
        .filter(|p| p.settings().active())
        .map(|input| {
            PlacementStudy {
                mesh: &mesh,
                input,
                terrain: &src.terrain,
            }
            .screen_with_terrain(&ids, 2, &terrain, cancel)
            .map(Arc::new)
        })
        .transpose()?;
    let mut scenarios = vec![request.scenario(&mesh, &[], 1)?];
    // Both paths keep at most four rows, including the baseline. The pool
    // fixes the study radius and sparse union even for disjoint finalists.
    let choices = if let Some([a, b]) = &pairs {
        vec![a.as_slice(), b.as_slice(), ids.as_slice()]
    } else {
        let mut choices = ids.iter().map(std::slice::from_ref).collect::<Vec<_>>();
        if ids.len() == 2 {
            choices.push(&ids);
        }
        choices
    };
    for sites in choices {
        if let Some(check) = &placement
            && check.decisions.iter().any(|d| {
                d.status != PlacementStatus::Eligible && d.sites.iter().all(|id| sites.contains(id))
            })
        {
            continue;
        }
        scenarios.push(request.scenario(&mesh, sites, scenarios.len() as u64 + 1)?);
    }
    if scenarios.len() == 1 {
        let reasons = placement
            .as_ref()
            .map(|check| {
                check
                    .decisions
                    .iter()
                    .map(|d| d.reason.as_str())
                    .collect::<Vec<_>>()
                    .join(" · ")
            })
            .unwrap_or_default();
        return Err(invalid(format!("No eligible finalist. {reasons}")));
    }
    let mut radius = s.requested_radius_m;
    for scenario in &scenarios {
        radius = radius.max(
            scenario
                .run
                .minimum_map_cell_radius_m()
                .ok_or_else(|| invalid("Empty study grid."))?,
        );
    }
    // Bind all participating source footprints before any RF work. Recheck
    // every receipt, including link-only corridors, after the final scenario.
    let inputs = scenarios
        .iter()
        .map(|v| data.analysis_digest(&v.run.nodes, cancel))
        .collect::<Result<Vec<_>, _>>()?;
    let mut grid = GridIndex::new();
    let mut rows = Vec::new();
    for (mut scenario, expected) in scenarios.into_iter().zip(inputs) {
        cancel.check()?;
        scenario.run.hex_resolution_m = radius;
        scenario.run.terrain = terrain.clone();
        let row = request.solve(scenario, &mut grid, cancel, observe)?;
        if row.receipt.data_digest != expected {
            return Err(ComparisonSources::changed());
        }
        rows.push(row);
    }
    let mut keys = vec![(0, 0); grid.len()];
    for (&key, &i) in &grid {
        if i.is_multiple_of(1024) {
            cancel.check()?;
        }
        keys[i] = key;
    }
    keys.sort_unstable();
    let mut hash = Sha256::new();
    hash.update(radius.to_le_bytes());
    for (i, (q, r)) in keys.into_iter().enumerate() {
        if i.is_multiple_of(1024) {
            cancel.check()?;
        }
        hash.update(q.to_le_bytes());
        hash.update(r.to_le_bytes());
    }
    let grid_digest = hash.finalize().into();
    let grid = Arc::new(grid);
    let mut hash = Sha256::new();
    let baseline = &rows[0];
    let before = baseline.connected.clone();
    hash.update(baseline.receipt.input_digest);
    hash.update(baseline.receipt.data_digest);
    hash.update(baseline.link_digest);
    hash.update(grid_digest);
    for hub in &baseline.hubs {
        hash.update(hub.to_le_bytes());
    }
    hash.update(s.margin_db.to_le_bytes());
    hash.update([s.direction as u8, s.service as u8]);
    let base_digest = hash.finalize().into();
    let settings = Arc::new(s.clone());
    let pins = Arc::new(request.pins.clone());
    let mut results = Vec::new();
    let mut original = DenseBitSet::new(grid.len());
    for (i, row) in rows.into_iter().enumerate() {
        cancel.check()?;
        data.recheck_analysis_sources(&row.radios, row.receipt.data_digest, cancel)?;
        if row.links.map(|receipt| receipt.data_digest) != expected_links {
            return Err(ComparisonSources::changed());
        }
        let mut gained = DenseBitSet::new(grid.len());
        for (j, &cell) in row.served.iter().enumerate() {
            if j.is_multiple_of(1024) {
                cancel.check()?;
            }
            gained.set_bit(cell);
        }
        if i == 0 {
            original = gained.clone();
        }
        let mut lost = original.clone();
        lost.difference_with(&gained);
        gained.difference_with(&original);
        let mut overlap_cells = 0;
        for (j, &cell) in row.local.iter().enumerate() {
            if j.is_multiple_of(1024) {
                cancel.check()?;
            }
            overlap_cells += usize::from(original.get_bit(cell));
        }
        let reconnected = row
            .connected
            .iter()
            .copied()
            .filter(|id| {
                before.binary_search(id).is_err() && !row.sites.iter().any(|p| p.id == *id)
            })
            .collect();
        let mut result = VerifiedOption {
            input: input.clone(),
            evidence: [0; 32],
            schema: 1,
            pins: pins.clone(),
            sites: row.sites,
            contributors: row.radios.iter().map(|r| r.id).collect(),
            served_cells: row.served.len(),
            gained_cells: gained.count_ones(),
            lost_cells: lost.count_ones(),
            reconnected,
            local_cells: row.local.len(),
            overlap_cells,
            hubs: row.hubs,
            connected: row.connected,
            base_digest,
            grid_digest,
            settings: settings.clone(),
            frequency_mhz: mesh.frequency_mhz,
            effective_margin_db: f64::from(margin_policy(s.margin_db).minimum_margin_db_tenths)
                / 10.,
            coverage: row.receipt,
            link_receipt: row.links,
            link_digest: row.link_digest,
            placement: placement.clone(),
            grid: grid.clone(),
            overlay: Arc::new(Overlay {
                gained,
                lost,
                unknown: DenseBitSet::new(grid.len()),
            }),
        };
        result.evidence = result.evidence_digest()?;
        results.push(result);
    }
    data.recheck_analysis_sources(&footprint, expected, cancel)?;
    if links()? != expected_links {
        return Err(ComparisonSources::changed());
    }
    if let Some(report) = placement {
        report.check_terrain(&src.terrain)?;
    }
    src.check()?;
    cancel.check()?;
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis::fixtures::{service_report_network, service_report_run};
    use crate::headless::{SessionStore, engine::TestEngine, link::default_receiver};

    fn synthetic_request(
        engine: &crate::headless::Engine,
        session: &mut crate::headless::Session,
    ) -> FinalistRequest {
        service_report_network(session, engine);
        let mut candidate = session.mesh.get_node(7).unwrap().clone();
        candidate.lon += 0.008;
        session.mesh.update_node(7, candidate);
        let mut pins = FinalistPins::default();
        pins.manual(&session.mesh, 7).unwrap();
        FinalistRequest {
            mesh: session.mesh.analysis_source_snapshot(),
            pins,
            selected: vec![7],
            placement: None,
            sources: FinalistSources::new(
                engine.cache_root().to_owned(),
                engine.terrain().clone(),
                engine.land_cover().clone(),
                engine.population().clone(),
            ),
            settings: FinalistSettings {
                receiver: default_receiver(),
                algorithm: CoverageAlgorithm::VertexGrid,
                propagation: engine.propagation(),
                land_cover: engine.land_cover_config(),
                requested_radius_m: 100.,
                range_m: 1000.,
                angular_resolution_deg: 1.,
                margin_db: 0.,
                direction: super::super::sweep::ServiceDirection::TwoWay,
                service: super::super::assumptions::ServiceObjective::Local,
            },
        }
    }

    fn fixture(engine: &crate::headless::Engine) -> FinalistRequest {
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let session = store.handle(&id).unwrap();
        synthetic_request(engine, &mut session.lock().unwrap())
    }

    fn project_pool(engine: &crate::headless::Engine, last: NodeId) -> FinalistRequest {
        let mut r = fixture(engine);
        for id in 8..=last {
            let mut host = r.mesh.get_node(7).unwrap().clone();
            host.id = id;
            host.lon += f64::from(id - 7) * 0.005;
            // A distant, strong proposal must never leak into the baseline.
            if id == 14 {
                host.tx_power_dbm = Some(50.);
                host.lon += 0.03;
            }
            r.mesh.add_node(host);
            r.pins.manual(&r.mesh, id).unwrap();
            r.selected.push(id);
        }
        r.selected.reverse();
        r
    }

    #[test]
    fn pinned_finalists_pairs_exclude_all_eight_and_match_independent_builds() {
        let engine = TestEngine::new();
        let mut r = project_pool(&engine, 14);
        let cancel = CancellationToken::new();
        assert!(verify_finalists(&r, &cancel).is_err());
        let mut observed = Vec::new();
        let shared = verify_pairs(&r, [[10, 7], [7, 8]], &cancel, &mut |pair, base, _| {
            observed.push((pair, base.baseline_served().count_ones()));
            Ok(())
        })
        .unwrap();
        assert_eq!(observed.len(), 2);
        assert_eq!(shared.baseline.contributors, [3]);
        assert_eq!(shared.choices[0].contributors, [3, 7, 10]);
        assert_eq!(shared.choices[1].contributors, [3, 7, 8]);
        assert_eq!(shared.domain.contributors, [3, 7, 8, 9, 10, 11, 12, 13, 14]);
        let disjoint = verify_pairs(&r, [[9, 8], [7, 10]], &cancel, &mut |_, _, _| Ok(())).unwrap();
        assert_eq!(disjoint.choices[0].sites, [8, 9]);
        assert_eq!(disjoint.choices[1].sites, [7, 10]);
        assert_eq!(shared.grid_digest, disjoint.grid_digest);
        assert_eq!(shared.grid_cells, disjoint.grid_cells);
        assert_eq!(
            shared.domain.coverage.input_digest,
            disjoint.domain.coverage.input_digest
        );
        for (i, ids) in [[7, 10], [7, 8]].into_iter().enumerate() {
            // Ordinary C4 excludes every other pin, even those outside this pair.
            r.selected = ids.to_vec();
            let independent = verify_finalists(&r, &cancel).unwrap();
            assert_eq!(independent.len(), 4);
            assert_eq!(observed[i], (ids, independent[3].served_cells as u64));
            assert_eq!(
                shared.choices[i].coverage.input_digest,
                independent[3].coverage.input_digest
            );
            assert_eq!(
                shared.baseline.coverage.input_digest,
                independent[0].coverage.input_digest
            );
            assert!(shared.grid_cells > independent[3].grid.len());
        }
        assert!(r.mesh.get_node(14).unwrap().enabled);
    }

    #[test]
    fn pinned_finalists_pairs_validate_membership_before_observing() {
        use crate::engine::site_finder::constraints::PlacementSettings;
        let cancel = CancellationToken::new();
        let valid = [[7, 8], [8, 9]];
        let reject = |r: &FinalistRequest, pairs| {
            assert!(matches!(
                verify_pairs(r, pairs, &cancel, &mut |_, _, _| panic!(
                    "invalid pairs observed"
                )),
                Err(AnalysisError::InvalidInput(_))
            ));
        };
        reject(&project_pool(&TestEngine::new(), 15), valid);
        let engine = TestEngine::new();
        let mut r = project_pool(&engine, 9);
        reject(&r, [[7, 7], [8, 9]]);
        reject(&r, [[7, 8], [8, 7]]);
        reject(&r, [[7, 8], [8, 3]]);
        r.selected = vec![7, 8, 8];
        reject(&r, valid);
        r.selected = vec![7, 8];
        reject(&r, valid);
        r.selected.push(9);
        r.placement = Some(PlacementInput::capture(&PlacementSettings::default(), &[]).unwrap());
        reject(&r, valid);
        r.placement = None;
        r.settings.service = ServiceObjective::HubConnected;
        r.mesh.config.snr_color_marginal = -20.;
        let proof = verify_pairs(&r, valid, &cancel, &mut |_, _, _| Ok(())).unwrap();
        assert!(proof.choices.iter().all(|c| c.link_receipt.is_some()));
        cancel.cancel();
        assert!(matches!(
            verify_pairs(&r, valid, &cancel, &mut |_, _, _| panic!(
                "canceled pairs observed"
            )),
            Err(AnalysisError::Canceled)
        ));
    }

    #[test]
    fn alternative_stale_evidence_cannot_follow_matching_membership() {
        use super::super::alternative::{
            AlternativeV1, decision_sheet, finalist_edits, preview_apply,
        };
        let engine = TestEngine::new();
        let request = fixture(&engine);
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        let row = &rows[1];
        let check = |base: &MeshNetwork, row: &VerifiedOption| {
            let edits = finalist_edits(base, row).unwrap();
            let option = AlternativeV1::new(base, "Proposed".into(), edits, &|| false).unwrap();
            let preview = preview_apply(base, &option).unwrap();
            let text = decision_sheet(base, &option, &preview, Some(row)).unwrap();
            let sheet: serde_json::Value = serde_json::from_str(&text).unwrap();
            assert!(sheet["verified"].is_null());
            assert!(
                sheet["verification_status"]
                    .as_str()
                    .unwrap()
                    .contains("historical")
            );
        };
        let mut base = request.mesh.clone();
        base.frequency_mhz += 1.;
        check(&base, row);
        let mut base = request.mesh.clone();
        let mut other = base.get_node(3).unwrap().clone();
        other.lon += 0.001;
        base.add_node(other);
        check(&base, row);
        let mut changed = row.clone();
        Arc::make_mut(&mut changed.settings).range_m += 10.;
        check(&request.mesh, &changed);
        let mut changed = row.clone();
        changed.gained_cells += 1;
        check(&request.mesh, &changed);
        let base = &request.mesh;
        let option = AlternativeV1::new(
            base,
            "Other".into(),
            finalist_edits(base, row).unwrap(),
            &|| false,
        )
        .unwrap();
        let mut preview = preview_apply(base, &option).unwrap();
        preview.network.frequency_mhz += 1.;
        let sheet: serde_json::Value =
            serde_json::from_str(&decision_sheet(base, &option, &preview, Some(row)).unwrap())
                .unwrap();
        assert!(sheet["verified"].is_null());
    }

    #[test]
    fn alternative_trial_rehearsal_keeps_full_cpu_evidence_separate() {
        use super::super::alternative::{
            AlternativeV1, decision_sheet, finalist_edits, preview_apply,
        };
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        let mut hill = request.mesh.get_node(7).unwrap().clone();
        hill.id = 81;
        hill.lon -= 0.016;
        request.mesh.add_node(hill);
        request.pins.manual(&request.mesh, 81).unwrap();
        request.selected.push(81);
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        assert_eq!(rows.len(), 4);
        // Dry run of the same shortlist under three pre-recorded synthetic
        // choices. These are regression inputs, never planner observations.
        for (pick, reason) in [(1, "One kit"), (2, "Second host"), (3, "Both hosts")] {
            let row = &rows[pick];
            let edits = finalist_edits(&request.mesh, row).unwrap();
            let mut option =
                AlternativeV1::new(&request.mesh, format!("Pick {pick}"), edits, &|| false)
                    .unwrap();
            option.reasons = reason.into();
            let preview = preview_apply(&request.mesh, &option).unwrap();
            for id in [7, 81] {
                assert_eq!(
                    preview.network.get_node(id).unwrap().enabled,
                    row.sites.iter().any(|r| r.id == id)
                );
                assert!(request.mesh.get_node(id).unwrap().enabled);
            }
            let sheet = |r| {
                serde_json::from_str::<serde_json::Value>(
                    &decision_sheet(&request.mesh, &option, &preview, Some(r)).unwrap(),
                )
                .unwrap()
            };
            assert_eq!(sheet(row)["verified"]["gained_cells"], row.gained_cells);
            assert_eq!(sheet(row)["alternative"]["reasons"], reason);
            assert!(sheet(&rows[0])["verified"].is_null());
        }
    }

    #[test]
    fn pinned_finalists_replaced_terrain() {
        use crate::engine::site_finder::constraints::PlacementSettings;
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        let rules = PlacementSettings {
            max_slope_deg: Some(0.1),
            ..Default::default()
        };
        request.placement = Some(PlacementInput::capture(&rules, &[]).unwrap());
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        let placement = rows[1].placement.as_ref().unwrap();
        assert_eq!(placement.evidence[0].slope_deg, Some(0.));
        let path = engine
            .terrain()
            .cache_dir()
            .join("3dep13/USGS_13_n44w079.tif");
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .new_image::<tiff::encoder::colortype::Gray32Float>(3, 3)
            .unwrap()
            .write_data(&[0., 2000., 4000.].repeat(3))
            .unwrap();
        assert_eq!(engine.terrain().get_elevation_blocking(43.25, -78.75), 120.);
        assert!(placement.current(&rules, &[], engine.terrain()));
        let result = verify_finalists(&request, &Default::default());
        assert!(
            matches!(result, Err(AnalysisError::InvalidInput(ref message)) if message.contains("No eligible finalist") && message.contains("Slope limit exceeded"))
        );
    }

    fn water_tile(engine: &crate::headless::Engine) {
        let path = engine.land_cover().cache_dir().join("nlcd_n43_w079.tif");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        tiff::encoder::TiffEncoder::new(std::fs::File::create(path).unwrap())
            .unwrap()
            .new_image::<tiff::encoder::colortype::Gray8>(4, 4)
            .unwrap()
            .write_data(&[11; 16])
            .unwrap();
    }

    #[test]
    fn pinned_finalists_coincident_centers() {
        use crate::engine::site_finder::hex_to_latlon_global;
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        request.settings.range_m = 100.;
        for (id, q) in [(3, -51837), (7, -51833)] {
            let mut site = request.mesh.get_node(id).unwrap().clone();
            (site.lat, site.lon) = hex_to_latlon_global(q, 32097, 100.);
            request.mesh.update_node(id, site);
        }
        request.pins = FinalistPins::default();
        request.pins.manual(&request.mesh, 7).unwrap();
        request.settings.land_cover.enabled = true;
        let missing = verify_finalists(&request, &Default::default());
        assert!(
            matches!(missing, Err(AnalysisError::MissingData(ref reason)) if reason.contains("land cover"))
        );

        // Ordinary coverage still draws the coincident cell for each site.
        let mut ordinary = request
            .scenario(&request.study_mesh().unwrap(), &[7], 1)
            .unwrap()
            .run;
        ordinary.policy = CoverageRunPolicy::Recompute;
        let (_, cells, _) = solve_coverage(ordinary, &Default::default()).unwrap();
        assert_eq!(cells.len(), 2);

        water_tile(&engine);
        for enabled in [false, true] {
            request.settings.land_cover.enabled = enabled;
            for algorithm in [
                CoverageAlgorithm::VertexGrid,
                CoverageAlgorithm::RadialSweep,
            ] {
                request.settings.algorithm = algorithm;
                request.settings.range_m = 100.;
                let result = verify_finalists(&request, &Default::default());
                assert!(
                    matches!(result, Err(AnalysisError::MissingData(ref reason)) if reason.contains("#3") && reason.contains("100 m")),
                    "{algorithm:?}: {:?}",
                    result.err()
                );
                // The first ring of real two-way neighbors supplies evidence,
                // including when every sampled margin is below the threshold.
                request.settings.range_m = 180.;
                let rows = verify_finalists(&request, &Default::default()).unwrap();
                assert!(rows[1].served_cells > 2);
                request.settings.margin_db = 290.;
                let rows = verify_finalists(&request, &Default::default()).unwrap();
                assert_eq!(rows[1].served_cells, 0);
                request.settings.margin_db = 0.;
            }
        }
    }

    #[test]
    fn pinned_finalists_coarse_obstruction_repair() {
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        request.settings.service = ServiceObjective::HubConnected;
        request.settings.propagation.model =
            crate::engine::propagation::PropagationModel::ItmLongleyRice;
        request
            .settings
            .propagation
            .itm_dsm
            .coarse_global_obstruction = true;
        let result = verify_finalists(&request, &Default::default());
        assert!(
            matches!(result, Err(AnalysisError::MissingData(ref reason)) if reason.contains("coarse global obstructions") && reason.contains("Disable"))
        );
    }

    #[test]
    fn pinned_finalists_land_cover_evidence() {
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        assert!(!request.settings.land_cover.enabled);
        assert!(verify_finalists(&request, &Default::default()).is_ok());
        request.settings.land_cover.enabled = true;
        for algorithm in [
            CoverageAlgorithm::VertexGrid,
            CoverageAlgorithm::RadialSweep,
        ] {
            request.settings.algorithm = algorithm;
            let missing = verify_finalists(&request, &Default::default());
            assert!(
                matches!(missing, Err(AnalysisError::MissingData(ref message)) if message.contains("land cover")),
                "{algorithm:?} missing evidence: {:?}",
                missing.err()
            );
        }
        request.settings.algorithm = CoverageAlgorithm::VertexGrid;
        request.settings.service = ServiceObjective::HubConnected;
        request.mesh.config.snr_color_marginal = 0.;
        // Run the two-radio membership directly. The sole baseline radio
        // would otherwise fail coverage first, without testing the link.
        let scenario = request
            .scenario(&request.study_mesh().unwrap(), &[7], 1)
            .unwrap();
        let missing = request.solve(
            scenario,
            &mut GridIndex::new(),
            &Default::default(),
            &mut |_, _, _| Ok(()),
        );
        assert!(
            matches!(missing, Err(ref e) if e.to_string().contains("No complete link evidence")),
            "{:?}",
            missing.err()
        );
        // Open water has a known class with zero clutter height.
        water_tile(&engine);
        verify_finalists(&request, &Default::default()).unwrap();
        request.settings.algorithm = CoverageAlgorithm::RadialSweep;
        verify_finalists(&request, &Default::default()).unwrap();
    }

    #[test]
    fn pinned_finalists_grid_sampling() {
        let engine = TestEngine::new();
        let mut request = fixture(&engine);
        request.settings.margin_db = 290.;
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        assert_eq!(rows[1].served_cells, 0);
        let mut candidate = request.mesh.get_node(7).unwrap().clone();
        candidate.coverage_range_m = Some(100.);
        // This footprint raises the shared radius from 100 to about 110 m.
        // The nearest center is then outside the candidate's 100 m range.
        candidate.lat = 43.98;
        candidate.lon = -78.035;
        request.mesh.update_node(7, candidate);
        request.pins = FinalistPins::default();
        request.pins.manual(&request.mesh, 7).unwrap();
        request.settings.range_m = 19_600.;
        let actual = request
            .scenario(&request.study_mesh().unwrap(), &[7], 1)
            .unwrap()
            .run
            .minimum_map_cell_radius_m()
            .unwrap();
        assert!(actual > request.settings.requested_radius_m);
        let result = verify_finalists(&request, &Default::default());
        assert!(
            matches!(result, Err(AnalysisError::MissingData(ref message)) if message.contains("#7") && message.contains("100 m") && message.contains(&format!("{actual} m"))),
            "{:?}",
            result.err()
        );
    }

    #[test]
    fn pinned_finalists_full_cpu() {
        let engine = TestEngine::new();
        let store = SessionStore::new();
        let id = store.create(None).unwrap();
        let session = store.handle(&id).unwrap();
        let mut session = session.lock().unwrap();
        let mut request = synthetic_request(&engine, &mut session);
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        let standalone = service_report_run(&session, &engine, 100., false);
        let verified = &rows[1];
        let served_cells = standalone
            .cells
            .iter()
            .filter(|c| !c.unavailable_offline && c.snr_db >= 0.)
            .count();
        assert_eq!(verified.served_cells, served_cells);
        assert_eq!(rows[0].contributors, vec![3]);
        assert_eq!(verified.contributors, vec![3, 7]);
        assert!(verified.served_cells > rows[0].served_cells);
        assert_eq!(verified.coverage.radius_m, standalone.resolution_m);
        assert_eq!(verified.sites[0].lon, session.mesh.get_node(7).unwrap().lon);
        assert!(Arc::ptr_eq(&verified.grid, &rows[0].grid));
        // The first coarse winner overlaps the hub. A later ranking can drop
        // it entirely, but the exact sampled origin and radio survive.
        use crate::engine::site_assumptions::{EvaluatedSiteOrigin, test_snapshot};
        let mut saved = test_snapshot();
        saved.backend = "fast_cpu_gpu_v1".into();
        let mut ranked = vec![SiteFinderResult {
            lat: 43.249,
            lon: -78.751,
            resolution_m: 1000.,
            score: 99.,
            base_score: 100.,
            count_good: 20,
            count_fair: 0,
            count_marg: 0,
            count_none: 0,
            count_unavailable: 1,
            explanation: Default::default(),
        }];
        ranked[0].evaluated_origin = Some(EvaluatedSiteOrigin {
            lat: 43.25,
            lon: -78.74999,
            elevation_m: 120.,
            reference: SiteOriginReference::Terrain,
        });
        let first = request
            .pins
            .scan(&request.mesh, &ranked[0], &saved)
            .unwrap();
        ranked[0].score = 4.;
        ranked[0].evaluated_origin.as_mut().unwrap().lon = -78.758;
        let second = request
            .pins
            .scan(&request.mesh, &ranked[0], &saved)
            .unwrap();
        ranked.clear();
        assert_ne!(first, second);
        request.selected = vec![first, second];
        request.settings.margin_db = 0.04;
        request.settings.service = ServiceObjective::HubConnected;
        request.mesh.config.snr_color_marginal = 0.;
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].contributors, [3]);
        assert_eq!(rows[1].sites[0].id, second);
        assert_eq!(rows[2].sites[0].lon, -78.74999);
        assert_eq!(
            rows[2].sites[0].antenna_height_agl,
            saved.radio.transmitter.antenna_height_agl
        );
        assert!(rows[1].served_cells > rows[2].served_cells);
        assert!(rows[2].overlap_cells > rows[1].overlap_cells);
        assert_eq!(
            rows[2].local_cells - rows[2].overlap_cells,
            rows[2].overlay.gained.count_ones() as usize
        );
        assert_eq!(rows[3].link_receipt.unwrap().checked_directions, 6);
        assert_eq!(
            rows[3].overlay.gained.count_ones() as usize,
            rows[3].served_cells - rows[0].served_cells
        );
        for row in &rows {
            assert_eq!(row.base_digest, rows[0].base_digest);
            assert_eq!(row.grid_digest, rows[0].grid_digest);
            assert_eq!(row.effective_margin_db, 0.);
            assert_eq!(row.coverage.radius_m, 100.);
            assert!(!row.contributors.contains(&7));
        }
        use crate::engine::site_finder::constraints::PlacementSettings;
        let mut rules = PlacementSettings {
            cost_per_site: Some(80.),
            budget: Some(100.),
            ..Default::default()
        };
        request.placement = Some(PlacementInput::capture(&rules, &[]).unwrap());
        let rows = verify_finalists(&request, &Default::default()).unwrap();
        assert_eq!(rows.len(), 3);
        let screen = rows[0].placement.as_ref().unwrap();
        assert_eq!(screen.decisions[2].status, PlacementStatus::Excluded);
        assert!(screen.current(&rules, &[], engine.terrain()));
        rules.require_permission = true;
        request.placement = Some(PlacementInput::capture(&rules, &[]).unwrap());
        assert!(!screen.current(&rules, &[], engine.terrain()));
        assert!(
            verify_finalists(&request, &Default::default())
                .unwrap_err()
                .to_string()
                .contains("No eligible finalist")
        );
        request.placement = None;
        let stopped = CancellationToken::new();
        stopped.cancel();
        assert!(matches!(
            verify_finalists(&request, &stopped),
            Err(AnalysisError::Canceled)
        ));
        request.settings.service = ServiceObjective::Local;
        // A wide variant forces a common radius above the requested value,
        // including the smaller baseline which would fit at 10 m alone.
        request.settings.requested_radius_m = 10.;
        request.pins.0[1].radio.lon = -78.30;
        request.selected = vec![first];
        let wide = verify_finalists(&request, &Default::default()).unwrap();
        assert!(wide[0].coverage.radius_m > request.settings.requested_radius_m);
        assert_eq!(wide[0].coverage.radius_m, wide[1].coverage.radius_m);
        request.settings.requested_radius_m = 100.;
        request.pins.0[1].radio.lon = -79.75;
        request.selected = vec![first];
        let missing = verify_finalists(&request, &Default::default()).unwrap_err();
        assert!(
            matches!(missing, AnalysisError::MissingData(_)),
            "{missing}"
        );
        let mut edit = session.mesh.get_node(7).unwrap().clone();
        edit.hidden = true;
        edit.name = "Display".into();
        session.mesh.update_node(7, edit.clone());
        assert!(request.same_network(&session.mesh));
        edit.lon += 0.001;
        session.mesh.update_node(7, edit);
        assert!(!request.same_network(&session.mesh));
        request.pins.0[1].radio.lon = -78.74999;
        engine.terrain().update_config(engine.terrain().config());
        assert!(
            verify_finalists(&request, &Default::default())
                .unwrap_err()
                .to_string()
                .contains("sources changed")
        );
    }
}
