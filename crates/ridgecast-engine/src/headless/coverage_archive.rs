//! Versioned, bounded durable coverage artifacts; run only on workers.
//!
//! On-disk layout: an 8-byte magic, the uncompressed payload length (u64 little-endian), the
//! SHA-256 of the uncompressed payload (32 bytes), then the payload as a zstd stream of JSON
//! (`StoredCoverage`). Every read is bounded (file size, expanded size, cell and node counts)
//! because the file is untrusted input.
use super::artifacts::{CoverageArtifact, CoverageId};
use super::coverage::CoverageRequest;
use super::link::LinkEvaluationSettings;
use super::session::{Bounds, SessionId};
use super::{Engine, Session};
use crate::analysis::{evidence::CoverageSource, jobs::CancellationToken};
use crate::export_job::ExportControl;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::{BestUnitCoverage, CoverageMergeMode, CoverageMode, HexCell};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAGIC: &[u8; 8] = b"RCCOV001";
/// Cap on the uncompressed JSON payload, checked on save and again on load (zip-bomb guard).
const MAX_BYTES: u64 = 1024 * 1024 * 1024;
/// Cap on the compressed file as stored on disk.
const MAX_FILE: u64 = 256 * 1024 * 1024;
const MAX_CELLS: usize = crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS;

/// Atomic-only generation sample. Do not call live_data here, as its land
/// cover read can synchronize a decoded cache, taking a write lock.
#[derive(PartialEq)]
pub struct ArchiveSources {
    terrain_config: u64,
    terrain_data: u64,
    terrain_deletions: u64,
    registered: u64,
    decoded: usize,
    crops: u64,
    surfaces: u64,
    disk: [(u64, u64); 3],
}

impl ArchiveSources {
    pub fn capture(
        terrain: &crate::engine::terrain::TerrainManager,
        land: &crate::engine::landcover::LandCoverManager,
    ) -> Self {
        use crate::engine::disk_cache::{self, CacheCategory};
        Self {
            terrain_config: terrain.configuration_revision(),
            terrain_data: terrain.terrain_data_version(),
            terrain_deletions: terrain.scene_deletion_revision(),
            registered: land.worldcover_configuration_revision(),
            decoded: land.decoded_revision(),
            crops: disk_cache::land_cover_crop_generation(),
            surfaces: crate::engine::itm_dsm::data_revision(),
            disk: [
                CacheCategory::Terrain,
                CacheCategory::LandCover,
                CacheCategory::LidarSurfaces,
            ]
            .map(|category| {
                (
                    disk_cache::content_revision(category),
                    disk_cache::clear_revision(category),
                )
            }),
        }
    }

    pub fn matches(
        &self,
        terrain: &crate::engine::terrain::TerrainManager,
        land: &crate::engine::landcover::LandCoverManager,
    ) -> bool {
        self.registered.is_multiple_of(2)
            && self.terrain_config.is_multiple_of(2)
            && self == &Self::capture(terrain, land)
    }
}

/// A donor's project_workspace flag describes its origin. The receiving
/// session independently chooses the settings against which it is checked.
struct AttachmentModel {
    settings: LinkEvaluationSettings,
    from_workspace: bool,
}

enum BindingCheck<'a> {
    Analysis,
    Export,
    Service(&'a AttachmentModel),
}

/// What a coverage result was computed from, so a later load can tell whether it still matches
/// the current network, model settings and cached source data before it is used for analysis.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoverageProvenance {
    /// Versioned portable extension. Never promote an older donor on re-export.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub domain_sha256_v1: Option<[u8; 32]>,
    /// Separate from the legacy whole-project hash. Only portable attachments
    /// with independent policy and source checks can use the narrower identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rf_network_v1: Option<[u8; 32]>,
    #[serde(skip)]
    matched_request: Option<Box<CoverageRequest>>,
    #[serde(skip)]
    loaded: bool,
    #[serde(skip)]
    pub(super) historical: Option<String>,
    /// Carried between reads and writes without changing the RF fingerprint.
    #[serde(skip)]
    pub archive_extensions: crate::schema::Extensions,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    /// Older archives remain exportable. Service analysis requires a completed receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<crate::jobs::CoverageOutcome>,
    pub network_sha256: String,
    pub model_data_sha256: String,
    pub source_extent: Option<Bounds>,
    pub source_data_fingerprint: Option<[u8; 32]>,
    #[serde(deserialize_with = "read_transmitters")]
    pub transmitters: Vec<super::coverage::CoverageTransmitter>,
    /// Run-time labels and positions, independent of the current network.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_map_sites"
    )]
    pub map_sites: Option<Vec<crate::coverage_map::MapSite>>,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub terrain: serde_json::Value,
    pub land_cover: serde_json::Value,
    pub direction: CoverageMode,
    #[serde(default)]
    pub algorithm: Option<crate::jobs::CoverageAlgorithm>,
    #[serde(default)]
    pub project_workspace: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unique_target: Option<crate::graph::models::NodeId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minimum_margin_db: Option<f64>,
    pub receiver: ResolvedNodeProfile,
    pub angular_resolution_deg: f64,
    pub application_version: String,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

/// Sorted authored state, excluding solved links and allocator bookkeeping. Node IDs
/// deliberately remain part of the identity: compacting them invalidates per-node margins.
pub fn network_fingerprint(session: &Session) -> Result<String, String> {
    // Solved edges and their provenance never enter the authored identity. The zeroed
    // `next_node_id` and cleared coverage fields are allocator/UI state, not network content.
    let mut state = crate::graph::routing::MeshState {
        schema_version: Default::default(),
        extensions: session.mesh.config.file_extensions.clone(),
        nodes: session.mesh.nodes().cloned().collect(),
        links: Vec::new(),
        systems: session.mesh.systems.as_ref().clone(),
        groups: session.mesh.groups.as_ref().clone(),
        frequency_mhz: session.mesh.frequency_mhz,
        config: session.mesh.config.clone(),
        next_node_id: 0,
        coverage_hex_resolution_m: None,
        coverage_range_m: None,
        links_inputs: None,
        network_link_cache: None,
    };
    state.nodes.sort_by_key(|node| node.id);

    serde_json::to_value(&state)
        .and_then(|canonical| serde_json::to_vec(&canonical))
        .map(|bytes| digest(&bytes))
        .map_err(|e| e.to_string())
}
fn rf_network(session: &Session, current: impl Fn() -> bool) -> Option<[u8; 32]> {
    let mut ids: Vec<_> = session
        .mesh
        .nodes()
        .filter(|n| n.enabled && n.node_type != crate::graph::models::NodeType::Marker)
        .map(|n| n.id)
        .take(4097)
        .collect();
    if ids.len() > 4096 {
        return None;
    }
    ids.sort_unstable();
    let mut hash = Sha256::new();
    let mut network = serde_json::to_value((
        session.mesh.frequency_mhz,
        &session.mesh.config.ambient_noise,
    ))
    .ok()?;
    network.sort_all_objects();
    serde_json::to_writer(&mut hash, &network).ok()?;
    for id in ids {
        if !current() {
            return None;
        }
        let mut radio = serde_json::to_value(session.mesh.resolve_node(id)?).ok()?;
        radio.as_object_mut()?.remove("name");
        radio.sort_all_objects();
        serde_json::to_writer(&mut hash, &radio).ok()?;
    }
    Some(hash.finalize().into())
}

fn model_values_from(
    terrain_config: &crate::engine::terrain::TerrainManagerConfig,
    land_config: &crate::engine::landcover::LandCoverConfig,
) -> Result<(serde_json::Value, serde_json::Value), String> {
    let mut terrain = serde_json::to_value(terrain_config).map_err(|e| e.to_string())?;
    if let Some(fields) = terrain.as_object_mut() {
        // Download behavior and cache sizing do not change computed values, so they must not
        // invalidate a stored result (going offline would otherwise "change the model").
        for key in [
            "downloads_offline",
            "request_timeout_seconds",
            "max_concurrent_downloads",
            "tile_cache_budget_mb",
            "tile_cache_auto",
            "ask_to_enable_missing_terrain",
        ] {
            fields.remove(key);
        }
    }
    let land = serde_json::to_value(land_config).map_err(|e| e.to_string())?;
    Ok((terrain, land))
}
/// SHA-256 (hex) of the propagation, terrain and clutter settings currently in force, with
/// download-only terrain options excluded.
pub fn model_fingerprint(engine: &Engine) -> Result<String, String> {
    fingerprint_with_land(engine, &engine.land_cover_config())
}

fn fingerprint_with_land(
    engine: &Engine,
    land_cover: &crate::engine::landcover::LandCoverConfig,
) -> Result<String, String> {
    fingerprint_with_models(engine, &engine.propagation(), land_cover)
}

fn fingerprint_with_models(
    engine: &Engine,
    propagation: &crate::engine::propagation::PropagationSettings,
    land_cover: &crate::engine::landcover::LandCoverConfig,
) -> Result<String, String> {
    let (terrain, land) = model_values_from(&engine.terrain().config(), land_cover)?;
    serde_json::to_vec(&(propagation, terrain, land))
        .map(|bytes| digest(&bytes))
        .map_err(|e| e.to_string())
}
/// Fingerprint of the cached terrain and land-cover revisions under `bounds`, taken from a
/// circle centered on the box and reaching its corner. `None` when no data is cached there.
fn data_identity(
    engine: &Engine,
    bounds: Bounds,
    radio: &ResolvedNodeProfile,
    current: impl Fn() -> bool,
) -> Option<[u8; 32]> {
    let mut center = radio.clone();
    center.lat = (bounds.min_lat + bounds.max_lat) * 0.5;
    center.lon = (bounds.min_lon + bounds.max_lon) * 0.5;
    let radius = crate::engine::terrain::haversine_distance_m(
        center.lat,
        center.lon,
        bounds.max_lat,
        bounds.max_lon,
    )
    .max(1.0);
    crate::engine::coverage_cache::data_fingerprint(
        engine.terrain(),
        engine.land_cover(),
        &center,
        radius,
        current,
    )
}
impl CoverageProvenance {
    /// Uses the exact settings handed to CoverageRun, before any calculation.
    pub fn from_models(
        session: &Session,
        request: &CoverageRequest,
        propagation: &crate::engine::propagation::PropagationSettings,
        terrain_config: &crate::engine::terrain::TerrainManagerConfig,
        land_config: &crate::engine::landcover::LandCoverConfig,
    ) -> Result<Self, String> {
        let (terrain, land_cover) = model_values_from(terrain_config, land_config)?;
        let model_data_sha256 = digest(
            &serde_json::to_vec(&(propagation, &terrain, &land_cover))
                .map_err(|e| e.to_string())?,
        );
        Ok(Self {
            domain_sha256_v1: None,
            rf_network_v1: rf_network(session, || true),
            matched_request: None,
            loaded: false,
            historical: None,
            archive_extensions: Default::default(),
            extensions: Default::default(),
            outcome: None,
            network_sha256: network_fingerprint(session)?,
            model_data_sha256,
            source_extent: None,
            source_data_fingerprint: None,
            transmitters: request.transmitters.clone(),
            map_sites: None,
            propagation: propagation.clone(),
            terrain,
            land_cover,
            direction: request.mode,
            algorithm: Some(request.algorithm),
            project_workspace: request.project.is_some(),
            unique_target: request.unique_target(),
            minimum_margin_db: Some(request.minimum_margin_db(&session.mesh.config)),
            receiver: request.receiver.clone(),
            angular_resolution_deg: request.angular_resolution_deg,
            application_version: env!("CARGO_PKG_VERSION").into(),
        })
    }
    /// Completes provenance after a run: fails if the model changed mid-calculation, otherwise
    /// records the solved extent and the source-data fingerprint for that extent.
    fn current_model_fingerprint(
        &self,
        engine: &Engine,
        session: &Session,
    ) -> Result<String, String> {
        if !self.project_workspace {
            return model_fingerprint(engine);
        }
        let land_cover = &session
            .mesh
            .config
            .coverage_workspace
            .as_ref()
            .ok_or("The saved coverage workspace is unavailable.")?
            .land_cover;
        fingerprint_with_land(
            engine,
            &super::coverage::replay_land_cover(engine, land_cover)?,
        )
    }

    pub fn finish_run(
        self,
        engine: &Engine,
        session: &Session,
        bounds: Option<Bounds>,
    ) -> Result<Self, String> {
        self.finish_current(engine, session, bounds, || true)
    }

    fn finish_current(
        mut self,
        engine: &Engine,
        session: &Session,
        bounds: Option<Bounds>,
        current: impl Fn() -> bool,
    ) -> Result<Self, String> {
        if self.model_data_sha256 != self.current_model_fingerprint(engine, session)? {
            return Err("Coverage model/source settings changed during calculation; the obsolete result was not retained. Recalculate using current settings.".into());
        }
        self.source_extent = bounds;
        self.source_data_fingerprint =
            bounds.and_then(|b| data_identity(engine, b, &self.receiver, &current));
        if !current() {
            return Err("Coverage capture canceled.".into());
        }
        if let Some(outcome) = &mut self.outcome
            && outcome.service.is_some_and(|receipt| {
                receipt.live_data
                    != Some(crate::analysis::evidence::live_data(
                        engine.terrain(),
                        engine.land_cover(),
                    ))
            })
        {
            outcome.service = None;
        }
        Ok(self)
    }
}
/// Only Current has a service interpretation. An intact but unrelated solve
/// remains inspectable. Rejection is reserved for structurally invalid input.
#[derive(Clone, Debug, PartialEq)]
pub enum AttachmentStatus {
    Current {
        served: u64,
        unknown: u64,
        minimum_margin_db: f64,
    },
    Historical(String),
    Rejected(String),
}

impl AttachmentStatus {
    pub fn is_current(&self) -> bool {
        matches!(self, Self::Current { .. })
    }
    pub fn is_historical(&self) -> bool {
        matches!(self, Self::Historical(_))
    }
}

/// Compare independent completed evidence when one is available. Version
/// counters are process-local, but each receipt must match its own run.
pub fn classify_attachment(
    artifact: &CoverageArtifact,
    current: &crate::analysis::evidence::CoverageEvidence<'_>,
) -> AttachmentStatus {
    use AttachmentStatus::*;
    let Some(identity) = &artifact.provenance else {
        return Historical("No coverage provenance.".into());
    };
    if let Some(reason) = &identity.historical {
        return Historical(reason.clone());
    }
    let Some(a) = identity.outcome.and_then(|o| o.service) else {
        return Historical("No completed two-way solve.".into());
    };
    let Some(b) = current.source.outcome.service else {
        return Historical("Current evidence is incomplete.".into());
    };
    if !artifact.resolution_m.is_finite() || artifact.resolution_m <= 0. {
        return Rejected("Invalid cell radius.".into());
    }
    if a.schema != 2
        || b.schema != 2
        || b.version != current.source.version
        || a.input_digest != b.input_digest
        || a.data_digest != b.data_digest
        || a.data_digest == [0; 32]
        || a.method != b.method
        || a.requested_radius_m != b.requested_radius_m
        || a.radius_m != artifact.resolution_m
        || artifact.resolution_m != current.source.radius_m
        || a.cells != artifact.cells.len()
        || a.cells != current.domain.cells.len()
        || identity.direction != current.source.mode
        || artifact.merge_mode != current.source.merge
        || artifact.node_ids != current.source.contributors.as_ref()
        || identity.minimum_margin_db.is_none_or(|margin| {
            crate::analysis::builder::margin_policy(margin).minimum_margin_db_tenths
                != current.minimum_margin_db_tenths
        })
        || (!std::ptr::eq(artifact.cells.as_slice(), current.domain.cells)
            && artifact
                .cells
                .iter()
                .zip(current.domain.cells)
                .any(|(a, b)| a.polygon != b.polygon))
    {
        return Historical("The coverage inputs, contributors, cutoff or grid differ.".into());
    }
    Current {
        served: current.domain.served.count_ones(),
        unknown: current.domain.unknown.count_ones(),
        minimum_margin_db: f64::from(current.minimum_margin_db_tenths) / 10.,
    }
}

impl CoverageRequest {
    /// The desktop can solve all sites independently of its saved selection.
    pub fn set_desktop_policy(
        &mut self,
        cutoff_db: f64,
        unique_target: Option<NodeId>,
        land_cover: crate::engine::landcover::LandCoverConfig,
    ) {
        self.project = Some(super::coverage::ProjectCoverageInputs {
            land_cover,
            minimum_margin_db: cutoff_db,
            unique_target,
        });
    }

    fn matches_contributors(&self, ids: &[NodeId]) -> bool {
        self.transmitters.len() == ids.len() && self.transmitters.iter().zip(ids).all(
            |(transmitter, expected)| matches!(transmitter, super::CoverageTransmitter::Node(id) if id == expected),
        )
    }
}

impl CoverageArtifact {
    /// Integrity of the exact ordered domain and the policy it was solved
    /// under. The outer checksum protects the remaining serialized bytes.
    fn domain_digest(&self, control: &ExportControl) -> Result<[u8; 32], String> {
        let id = self.provenance.as_ref().ok_or("No coverage provenance.")?;
        let mut hash = Sha256::new();
        serde_json::to_writer(
            &mut hash,
            &(
                self.resolution_m,
                self.range_m,
                self.merge_mode,
                &self.node_ids,
                self.bounds,
                id.direction,
                id.minimum_margin_db,
                id.unique_target,
                id.outcome,
                &id.network_sha256,
                &id.model_data_sha256,
                id.source_data_fingerprint,
            ),
        )
        .map_err(|e| e.to_string())?;
        let mut node_entries = 0u64;
        if let Some(rf) = id.rf_network_v1 {
            hash.update(rf);
        }
        for cell in &self.cells {
            control.check()?;
            if !(3..=64).contains(&cell.polygon.len()) {
                return Err("Invalid coverage polygon.".into());
            }
            hash.update([u8::from(cell.unavailable_offline), cell.polygon.len() as u8]);
            for (lat, lon) in &cell.polygon {
                hash.update(lat.to_le_bytes());
                hash.update(lon.to_le_bytes());
            }
            // A path's indexes refer to this cell's ordered radio list.
            // Bind the mapping and missing-direction masks as well as geometry.
            if let Some(details) = &cell.best_unit {
                // Even {"id":0,"name":""} exceeds 16 bytes. Reject an
                // impossible expansion before repeatedly hashing shared lists.
                node_entries = node_entries.saturating_add(details.nodes.len() as u64);
                if node_entries > MAX_BYTES / 16 {
                    return Err("Expanded coverage exceeds 1024 MiB.".into());
                }
                hash.update((details.nodes.len() as u64).to_le_bytes());
                for node in details.nodes.iter() {
                    hash.update(node.id.to_le_bytes());
                }
                hash.update((details.directional_margins.len() as u64).to_le_bytes());
                for path in &details.directional_margins {
                    hash.update(path.node_index.to_le_bytes());
                    hash.update([
                        u8::from(path.tx_margin_db.is_some()),
                        u8::from(path.rx_margin_db.is_some()),
                    ]);
                }
            }
        }
        Ok(hash.finalize().into())
    }

    /// Freeze the accepted raw desktop run on a worker. The receipt identifies
    /// the actual ordered contributors independently of the selection widget.
    pub fn from_completed_run(
        session: &Session,
        engine: &Engine,
        request: &CoverageRequest,
        source: CoverageSource,
        cells: &[HexCell],
        cancel: &CancellationToken,
    ) -> Result<Self, String> {
        if cells.len() > MAX_CELLS || source.contributors.len() > 4096 {
            return Err(format!(
                "Coverage exceeds {MAX_CELLS} cells or 4096 radios."
            ));
        }
        let receipt = source
            .outcome
            .service
            .ok_or("Save a completed two-way solve.")?;
        let failed = "Coverage inputs changed. Recalculate before saving.";
        if receipt.schema != 2
            || !request.matches_contributors(&source.contributors)
            || source.version != receipt.version
            || cells.len() != receipt.cells
            || source.radius_m != receipt.radius_m
            || request.mode != source.mode
            || request.merge_mode != source.merge
            || request.algorithm != receipt.method
            || request.resolution_m != receipt.requested_radius_m
            || receipt.live_data
                != Some(crate::analysis::evidence::live_data(
                    engine.terrain(),
                    engine.land_cover(),
                ))
        {
            return Err(failed.into());
        }
        let mut provenance = CoverageProvenance::from_models(
            session,
            request,
            &engine.propagation(),
            &engine.terrain().config(),
            &engine.land_cover_config(),
        )?;
        provenance.transmitters = source
            .contributors
            .iter()
            .copied()
            .map(super::CoverageTransmitter::Node)
            .collect();
        // A desktop run can include all sites even with an empty saved selection.
        provenance.project_workspace = false;
        provenance.outcome = Some(source.outcome);
        let mut bounds: Option<Bounds> = None;
        let mut owned = Vec::with_capacity(cells.len());
        for cell in cells {
            cancel.check().map_err(|e| e.to_string())?;
            owned.push(cell.clone());
            if !cell.unavailable_offline {
                let (lat, lon) = cell.center();
                let b = bounds.get_or_insert(Bounds {
                    min_lat: lat,
                    max_lat: lat,
                    min_lon: lon,
                    max_lon: lon,
                });
                b.min_lat = b.min_lat.min(lat);
                b.max_lat = b.max_lat.max(lat);
                b.min_lon = b.min_lon.min(lon);
                b.max_lon = b.max_lon.max(lon);
            }
        }
        let bounds = bounds.filter(|b| b.validate().is_ok());
        let mut result = Self {
            id: CoverageId::placeholder(),
            session_id: session.id.clone(),
            node_ids: source.contributors.to_vec(),
            cells: owned,
            bounds,
            resolution_m: source.radius_m,
            range_m: request.range_m,
            merge_mode: source.merge,
            snr_good: session.mesh.config.snr_color_good,
            snr_fair: session.mesh.config.snr_color_fair,
            snr_marginal: session.mesh.config.snr_color_marginal,
            created_unix: crate::timestamp::now_unix_seconds(),
            provenance: None,
        };
        result.provenance =
            Some(provenance.finish_current(engine, session, bounds, || !cancel.is_canceled())?);
        let models = super::link::LinkEvaluationSettings::snapshot(engine);
        result.validate_study_binding(session, engine, &models, cancel)?;
        let digest = result.input_digest(session, cancel).ok_or(failed)?;
        if receipt.input_digest != digest
            || result
                .provenance
                .as_ref()
                .and_then(|p| p.outcome?.service)
                .is_none()
        {
            return Err(failed.into());
        }
        Ok(result)
    }

    /// Resolve the expected policy independently of the donor. A desktop
    /// request or independently validated live result takes the place of a
    /// saved workspace only when explicitly supplied.
    fn validate_attachment_policy(
        &self,
        session: &Session,
        engine: &Engine,
        expected: Option<&CoverageRequest>,
        current: impl Fn() -> bool,
    ) -> Result<AttachmentModel, String> {
        let id = self
            .provenance
            .as_ref()
            .ok_or("Missing coverage provenance.")?;
        let receipt = id
            .outcome
            .and_then(|o| o.service)
            .ok_or("No complete two-way evidence.")?;
        let project;
        let request = if let Some(request) = expected {
            request
        } else if let Some(request) = &id.matched_request {
            if self.session_id != session.id {
                return Err("The reference calculation belongs to another session.".into());
            }
            request.as_ref()
        } else {
            if session.mesh.config.coverage_workspace.is_none() {
                return Err("No saved coverage workspace. Supply expected_coverage_id from a current calculation in this session.".into());
            }
            project = CoverageRequest::from_project(session)?;
            &project
        };
        let mut receiver = request.receiver.clone();
        receiver.name.clone_from(&id.receiver.name);
        if request.mode != id.direction
            || request.merge_mode != self.merge_mode
            || request.algorithm != receipt.method
            || receiver != id.receiver
            || request.range_m != self.range_m
            || request.resolution_m != receipt.requested_radius_m
            || request.angular_resolution_deg != id.angular_resolution_deg
            || Some(request.minimum_margin_db(&session.mesh.config)) != id.minimum_margin_db
            || request.unique_target() != id.unique_target
            || !request.matches_contributors(&self.node_ids)
        {
            return Err("The active coverage request differs from this archive.".into());
        }
        let land = match &request.project {
            Some(project) => super::coverage::replay_land_cover(engine, &project.land_cover)?,
            None => engine.land_cover_config(),
        };
        if id.rf_network_v1.is_none() {
            return Err(
                "Missing portable RF identity. Recalculate coverage to verify this archive.".into(),
            );
        }
        if id.model_data_sha256 != fingerprint_with_land(engine, &land)?
            || id.rf_network_v1 != rf_network(session, &current)
        {
            return Err("The coverage radios or active model differ from this archive.".into());
        }
        let nodes = self
            .node_ids
            .iter()
            .map(|&id| {
                if !current() {
                    return Err("Coverage validation canceled.");
                }
                session
                    .mesh
                    .resolve_node(id)
                    .ok_or("Coverage radio missing.")
            })
            .collect::<Result<Vec<_>, _>>()?;
        let effective = if request.cell_budget.is_some() {
            request.resolution_m
        } else {
            crate::coverage_run::two_way_radius_m(&nodes, request.range_m, request.resolution_m)
        };
        if effective != self.resolution_m || effective != receipt.radius_m {
            return Err("The active coverage grid radius differs from this archive.".into());
        }
        Ok(AttachmentModel {
            settings: LinkEvaluationSettings {
                propagation: engine.propagation(),
                land_cover: land,
            },
            from_workspace: request.project.is_some(),
        })
    }

    /// A live MCP run can independently specify an ad hoc request. Never
    /// allow another archive, session or expired source to vouch for a donor.
    pub fn attach_to_session(
        &mut self,
        session: &Session,
        engine: &Engine,
        reference: Option<&Self>,
        cancel: &CancellationToken,
    ) -> AttachmentStatus {
        let request = if let Some(reference) = reference {
            let invalid = || {
                AttachmentStatus::Historical(
                    "The expected coverage must be a fresh calculation from this session.".into(),
                )
            };
            let Some(id) = reference.provenance.as_ref() else {
                return invalid();
            };
            let Some(receipt) = id.outcome.and_then(|o| o.service) else {
                return invalid();
            };
            if reference.session_id != session.id
                || id.loaded
                || id.historical.is_some()
                || receipt.live_data
                    != Some(crate::analysis::evidence::live_data(
                        engine.terrain(),
                        engine.land_cover(),
                    ))
            {
                return invalid();
            }
            let mut request = CoverageRequest::new(id.receiver.clone());
            request.mode = id.direction;
            request.merge_mode = reference.merge_mode;
            request.algorithm = receipt.method;
            request.range_m = reference.range_m;
            request.resolution_m = receipt.requested_radius_m;
            request.angular_resolution_deg = id.angular_resolution_deg;
            request.transmitters.clone_from(&id.transmitters);
            if id.project_workspace {
                let Ok(project) = CoverageRequest::from_project(session) else {
                    return invalid();
                };
                request = project;
            }
            if !reference
                .inspect_attachment(session, engine, Some(&request), cancel)
                .is_current()
            {
                return invalid();
            }
            if reference.resolution_m != self.resolution_m
                || self.cells.len() != reference.cells.len()
                || self
                    .cells
                    .iter()
                    .zip(&reference.cells)
                    .any(|(a, b)| cancel.is_canceled() || a.polygon != b.polygon)
            {
                return AttachmentStatus::Historical(
                    "The expected coverage grid differs from this archive.".into(),
                );
            }
            Some(request)
        } else {
            None
        };
        let status = self.inspect_attachment(session, engine, request.as_ref(), cancel);
        if status.is_current()
            && let Some(id) = &mut self.provenance
        {
            self.session_id = session.id.clone();
            id.matched_request = request.filter(|r| r.project.is_none()).map(Box::new);
        }
        status
    }

    /// Builds a service summary only after independent resolution of the
    /// enabled radios, model, registered rasters and grid. Worker threads only.
    pub fn inspect_attachment(
        &self,
        session: &Session,
        engine: &Engine,
        expected: Option<&CoverageRequest>,
        cancel: &CancellationToken,
    ) -> AttachmentStatus {
        use crate::analysis::{
            builder::{build_snapshot_cancellable, margin_policy},
            evidence::{CoverageEvidence, validate_coverage},
        };
        let inspect = || -> Result<AttachmentStatus, String> {
            let id = self
                .provenance
                .as_ref()
                .ok_or("Missing coverage provenance.")?;
            if let Some(reason) = &id.historical {
                return Err(reason.clone());
            }
            let receipt = id
                .outcome
                .and_then(|o| o.service)
                .ok_or("No complete two-way evidence.")?;
            let cutoff = id.minimum_margin_db.ok_or("No coverage cutoff.")?;
            if id.source_extent.is_none()
                || id.source_extent != self.bounds
                || id.transmitters.len() != self.node_ids.len()
                || receipt.schema != 2
            {
                return Err("Coverage extent or contributors are incomplete.".into());
            }
            let model = self
                .validate_attachment_policy(session, engine, expected, || !cancel.is_canceled())?;
            let (snapshot, _) =
                build_snapshot_cancellable(&session.mesh, &Default::default(), cancel)
                    .map_err(|e| e.to_string())?;
            let (source, need) = self
                .service_binding(session, &snapshot, cancel)
                .ok_or("Coverage radios are missing.")?;
            let evidence = CoverageEvidence::build(
                source,
                &self.cells,
                &snapshot,
                &margin_policy(cutoff),
                None,
                cancel,
            )
            .map_err(|e| e.to_string())?;
            validate_coverage(&evidence, &need).map_err(|issue| issue.message())?;
            self.validate_service_sources(session, engine, &evidence, cancel, Some(model))?;
            Ok(classify_attachment(self, &evidence))
        };
        inspect().unwrap_or_else(AttachmentStatus::Historical)
    }

    fn input_digest(&self, session: &Session, cancel: &CancellationToken) -> Option<[u8; 32]> {
        use crate::analysis::evidence::ServiceSettings;
        let identity = self.provenance.as_ref()?;
        let receipt = identity.outcome?.service?;
        let land_cover = serde_json::from_value(identity.land_cover.clone()).ok()?;
        ServiceSettings {
            receiver: &identity.receiver,
            method: identity.algorithm?,
            range_m: self.range_m,
            requested_radius_m: receipt.requested_radius_m,
            angular_resolution_deg: identity.angular_resolution_deg,
            frequency_mhz: session.mesh.frequency_mhz,
            propagation: &identity.propagation,
            land_cover: &land_cover,
            noise: &session.mesh.config.ambient_noise,
        }
        .digest(
            self.node_ids
                .iter()
                .map(|&id| session.mesh.resolve_node(id)),
            || !cancel.is_canceled(),
        )
    }

    /// Call after validate_binding checked the network, model and source data.
    /// Re-resolve the pinned transmitter IDs in solve order on the worker.
    pub(super) fn service_binding(
        &self,
        session: &Session,
        snapshot: &crate::analysis::snapshot::NetworkSnapshot,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Option<(
        crate::analysis::evidence::CoverageSource,
        crate::analysis::evidence::CoverageNeed,
    )> {
        use crate::analysis::evidence::CoverageNeed;
        let identity = self.provenance.as_ref()?;
        if identity.historical.is_some() {
            return None;
        }
        let outcome = identity.outcome?;
        let receipt = outcome.service?;
        let input_digest = self.input_digest(session, cancel)?;
        let source = CoverageSource {
            version: receipt.version,
            contributors: self.node_ids.clone().into(),
            mode: identity.direction,
            merge: self.merge_mode,
            radius_m: self.resolution_m,
            outcome,
        };
        let need = CoverageNeed {
            version: receipt.version,
            input_digest,
            contributors: snapshot.node_project_ids.clone(),
        };
        Some((source, need))
    }

    /// Checks that this artifact still describes `session`'s network and the engine's current
    /// model and cached data. An `Err` explains why the coverage must be recalculated.
    pub fn validate_binding(&self, session: &Session, engine: &Engine) -> Result<(), String> {
        self.validate_binding_current(session, engine, || true)
    }

    /// A project-bound CLI export can include one-way and partial maps.
    /// Require the original authored network, model and source checks without
    /// promoting the archive to a current two-way service result.
    pub fn validate_export_binding(
        &self,
        session: &Session,
        engine: &Engine,
    ) -> Result<(), String> {
        self.validate_binding_inner(session, engine, || true, None, BindingCheck::Export)
    }

    pub(super) fn validate_binding_current(
        &self,
        session: &Session,
        engine: &Engine,
        current: impl Fn() -> bool,
    ) -> Result<(), String> {
        self.validate_binding_inner(session, engine, current, None, BindingCheck::Analysis)
    }

    pub(super) fn validate_study_binding(
        &self,
        session: &Session,
        engine: &Engine,
        models: &super::link::LinkEvaluationSettings,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Result<(), String> {
        cancel.check().map_err(|e| e.to_string())?;
        let result = self.validate_binding_inner(
            session,
            engine,
            || !cancel.is_canceled(),
            Some((models, cancel)),
            BindingCheck::Analysis,
        );
        cancel.check().map_err(|e| e.to_string())?;
        result
    }

    /// Only after validating resolved radios, input digest, masks and grid
    /// geometry. Retained portable results also recheck the active policy.
    pub(super) fn validate_route_sources(
        &self,
        session: &Session,
        engine: &Engine,
        evidence: &crate::analysis::evidence::CoverageEvidence<'_>,
        cancel: &crate::analysis::jobs::CancellationToken,
    ) -> Result<(), String> {
        let resolved = if self
            .provenance
            .as_ref()
            .is_some_and(|p| p.loaded && p.rf_network_v1.is_some())
        {
            Some(self.validate_attachment_policy(session, engine, None, || !cancel.is_canceled())?)
        } else {
            None
        };
        self.validate_service_sources(session, engine, evidence, cancel, resolved)
    }

    fn validate_service_sources(
        &self,
        session: &Session,
        engine: &Engine,
        evidence: &crate::analysis::evidence::CoverageEvidence<'_>,
        cancel: &CancellationToken,
        resolved: Option<AttachmentModel>,
    ) -> Result<(), String> {
        cancel.check().map_err(|e| e.to_string())?;
        let id = self
            .provenance
            .as_ref()
            .ok_or("Coverage provenance unavailable.")?;
        let missing = "Route coverage requires a completed service receipt. Recalculate coverage.";
        let receipt = id
            .outcome
            .and_then(|o| o.service)
            .filter(|r| r.schema == 2)
            .ok_or(missing)?;
        let same_sources = |list: &[super::coverage::CoverageTransmitter]| {
            list.len() == self.node_ids.len()
                && list.iter().zip(&self.node_ids).all(
                    |(t, id)| matches!(t,super::coverage::CoverageTransmitter::Node(n) if n==id),
                )
        };
        if !std::ptr::eq(evidence.domain.cells, self.cells.as_slice())
            || receipt.data_digest == [0; 32]
            || id.algorithm != Some(receipt.method)
            || id.source_extent.is_none()
            || (!id.transmitters.is_empty() && !same_sources(&id.transmitters))
            || digest(
                &serde_json::to_vec(&(&id.propagation, &id.terrain, &id.land_cover))
                    .map_err(|e| e.to_string())?,
            ) != id.model_data_sha256
        {
            return Err(missing.into());
        }
        let model = if let Some(resolved) = resolved {
            resolved
        } else {
            let mut models = LinkEvaluationSettings::snapshot(engine);
            if id.project_workspace {
                let mut request = CoverageRequest::from_project(session)?;
                request.receiver.name.clone_from(&id.receiver.name);
                if !same_sources(&request.transmitters)
                    || request.receiver != id.receiver
                    || request.algorithm != receipt.method
                    || request.mode != id.direction
                    || request.resolution_m != receipt.requested_radius_m
                    || request.range_m != self.range_m
                    || request.angular_resolution_deg != id.angular_resolution_deg
                {
                    return Err("The saved coverage inputs changed. Recalculate coverage.".into());
                }
                models.land_cover = super::coverage::replay_land_cover(
                    engine,
                    &request.project.ok_or(missing)?.land_cover,
                )?;
            }
            AttachmentModel {
                settings: models,
                from_workspace: id.project_workspace,
            }
        };
        self.validate_binding_inner(
            session,
            engine,
            || !cancel.is_canceled(),
            Some((&model.settings, cancel)),
            BindingCheck::Service(&model),
        )?;
        cancel.check().map_err(|e| e.to_string())
    }

    fn validate_binding_inner(
        &self,
        session: &Session,
        engine: &Engine,
        current: impl Fn() -> bool,
        study: Option<(
            &super::link::LinkEvaluationSettings,
            &crate::analysis::jobs::CancellationToken,
        )>,
        check: BindingCheck<'_>,
    ) -> Result<(), String> {
        let Some(identity) = &self.provenance else {
            return Err("Coverage has no durable network/model identity; recalculate before binding it to this network. Historical standalone export is allowed.".into());
        };
        if let Some(reason) = &identity.historical {
            return Err(format!("Historical coverage only. {reason}"));
        }
        let resolved;
        let attachment = match check {
            BindingCheck::Service(model) => Some(model),
            BindingCheck::Analysis if identity.loaded && identity.rf_network_v1.is_some() => {
                resolved = self.validate_attachment_policy(session, engine, None, &current)?;
                Some(&resolved)
            }
            _ => {
                if identity.network_sha256 != network_fingerprint(session)? {
                    return Err("Coverage belongs to a different or edited network (including node IDs); recalculate coverage. Historical standalone export remains available.".into());
                }
                None
            }
        };
        // The live engine and a saved workspace can each differ from the
        // settings captured for links and facility paths. Check both bindings.
        if let Some((models, _)) = study
            && identity.model_data_sha256
                != fingerprint_with_models(engine, &models.propagation, &models.land_cover)?
        {
            return Err("Coverage and study model settings differ. Recalculate coverage.".into());
        }
        if self.has_node_margins() {
            let check = |i: usize| -> Result<(), String> {
                if i.is_multiple_of(256) && !current() {
                    return Err("Coverage validation cancelled.".into());
                }
                Ok(())
            };
            let validate = |id| {
                session.mesh.get_node(id).map(|_|()).ok_or_else(||"Coverage per-node margins contain IDs absent from the current network; recalculate before analysis.".to_owned())
            };
            for (i, &id) in self.node_ids.iter().enumerate() {
                check(i)?;
                validate(id)?;
            }
            let mut previous = None;
            for (i, cell) in self.cells.iter().enumerate() {
                check(i)?;
                if let Some(details) = &cell.best_unit
                    && !previous.is_some_and(|nodes| std::sync::Arc::ptr_eq(nodes, &details.nodes))
                {
                    for (j, node) in details.nodes.iter().enumerate() {
                        check(j)?;
                        validate(node.id)?;
                    }
                    previous = Some(&details.nodes);
                }
            }
        }
        if identity
            .source_extent
            .and_then(|bounds| data_identity(engine, bounds, &identity.receiver, &current))
            != identity.source_data_fingerprint
        {
            return Err("Coverage source cache revisions changed; recalculate before binding this historical artifact.".into());
        }
        if identity
            .transmitters
            .iter()
            .any(|t| matches!(t, super::coverage::CoverageTransmitter::Place(_)))
            && self.has_node_margins()
        {
            return Err("Coverage contains synthetic place transmitters; export it historically or recompute using current network nodes before per-node analysis.".into());
        }
        // An archive-wide bounding box may omit a transmitter's source
        // padding and never includes measured DSM identities. Recheck the
        // same ordered footprints that supplied the joined directional grids.
        if let Some(receipt) = identity
            .outcome
            .and_then(|outcome| outcome.service)
            .filter(|receipt| receipt.schema == 2)
        {
            let nodes = self
                .node_ids
                .iter()
                .map(|id| session.mesh.resolve_node(*id))
                .collect::<Option<Vec<_>>>()
                .ok_or("Coverage contributors changed. Recalculate coverage.")?;
            let settings = study.map_or_else(
                || engine.propagation(),
                |(models, _)| models.propagation.clone(),
            );
            let data = crate::coverage_run::ServiceData {
                terrain: engine.terrain(),
                land_cover: engine.land_cover(),
                // Local source paths come only from the active engine.
                settings: &settings,
                noise: &session.mesh.config.ambient_noise,
                range_m: self.range_m,
            };
            if let Some((_, cancel)) = study {
                data.recheck_analysis_sources(&nodes, receipt.data_digest, cancel)
                    .map_err(|e| e.to_string())?;
            } else if data.digest(&nodes, current) != Some(receipt.data_digest) {
                return Err("Coverage terrain, land cover or measured surfaces changed. Recalculate coverage.".into());
            }
        }
        let live_model = match attachment {
            Some(model) if model.from_workspace => {
                let land = super::coverage::replay_land_cover(engine, &model.settings.land_cover)?;
                fingerprint_with_land(engine, &land)?
            }
            Some(_) => model_fingerprint(engine)?,
            None => identity.current_model_fingerprint(engine, session)?,
        };
        if identity.model_data_sha256 != live_model {
            return Err("Coverage model or registered source identity has changed; recalculate coverage before analysis.".into());
        }
        Ok(())
    }
}

/// Deserializes a sequence of at most `MAX` elements, failing instead of allocating past it.
/// Used as `deserialize_with` so a hostile file cannot make serde grow a vector unbounded.
fn read_bounded<'de, D, T, const MAX: usize>(decoder: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    struct Sequence<T, const MAX: usize>(std::marker::PhantomData<T>);
    impl<'de, T: Deserialize<'de>, const MAX: usize> serde::de::Visitor<'de> for Sequence<T, MAX> {
        type Value = Vec<T>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            write!(f, "at most {MAX} entries")
        }
        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<T>, A::Error> {
            if seq.size_hint().is_some_and(|n| n > MAX) {
                return Err(serde::de::Error::custom(
                    "Coverage sequence exceeds its supported bound",
                ));
            }
            let mut values = Vec::new();
            while values.len() < MAX {
                let Some(value) = seq.next_element()? else {
                    return Ok(values);
                };
                values.push(value);
            }
            if seq.next_element::<serde::de::IgnoredAny>()?.is_some() {
                Err(serde::de::Error::custom(
                    "Coverage sequence exceeds its supported bound",
                ))
            } else {
                Ok(values)
            }
        }
    }
    decoder.deserialize_seq(Sequence::<T, MAX>(std::marker::PhantomData))
}
fn read_cells<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<StoredCell>, D::Error> {
    read_bounded::<D, StoredCell, MAX_CELLS>(d)
}
fn read_polygon<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<(f64, f64)>, D::Error> {
    read_bounded::<D, (f64, f64), 64>(d)
}
#[derive(Serialize, Deserialize)]
struct StoredBestUnit {
    #[serde(deserialize_with = "read_nodes")]
    nodes: std::sync::Arc<[crate::jobs::CoverageNodeSummary]>,
    winner_index: u32,
    #[serde(deserialize_with = "read_margins")]
    margins: Vec<crate::jobs::CoverageNodeMargin>,
    #[serde(default, deserialize_with = "read_directions")]
    directional_margins: Vec<crate::jobs::CoverageNodeDirectionalMargins>,
}
fn read_nodes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<std::sync::Arc<[crate::jobs::CoverageNodeSummary]>, D::Error> {
    read_bounded::<D, crate::jobs::CoverageNodeSummary, 4096>(d).map(std::sync::Arc::from)
}
fn read_margins<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<crate::jobs::CoverageNodeMargin>, D::Error> {
    read_bounded::<D, crate::jobs::CoverageNodeMargin, 4096>(d)
}
fn read_directions<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<crate::jobs::CoverageNodeDirectionalMargins>, D::Error> {
    read_bounded::<D, crate::jobs::CoverageNodeDirectionalMargins, 4096>(d)
}
fn read_ids<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<NodeId>, D::Error> {
    read_bounded::<D, NodeId, 4096>(d)
}
fn read_transmitters<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<super::coverage::CoverageTransmitter>, D::Error> {
    read_bounded::<D, _, 4096>(d)
}
fn read_map_sites<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<Vec<crate::coverage_map::MapSite>>, D::Error> {
    let sites = read_bounded::<D, crate::coverage_map::MapSite, 4096>(d)?;
    if sites
        .iter()
        .any(|site| !(-90.0..=90.0).contains(&site.lat) || !(-180.0..=180.0).contains(&site.lon))
    {
        return Err(serde::de::Error::custom(
            "Invalid coverage map site coordinates",
        ));
    }
    Ok(Some(sites))
}
impl From<StoredBestUnit> for BestUnitCoverage {
    fn from(best: StoredBestUnit) -> Self {
        Self {
            nodes: best.nodes,
            winner_index: best.winner_index,
            margins: best.margins,
            directional_margins: best.directional_margins,
        }
    }
}
#[derive(Serialize, Deserialize)]
struct StoredCell {
    #[serde(deserialize_with = "read_polygon")]
    polygon: Vec<(f64, f64)>,
    color_rgba: (u8, u8, u8, u8),
    /// `None` stands for a non-finite signal (JSON cannot hold NaN); load maps it back to NaN.
    snr_db: Option<f64>,
    unavailable_offline: bool,
    best_unit: Option<StoredBestUnit>,
}

enum ArchiveCells<'a> {
    Borrowed(&'a [HexCell]),
    Loaded(Vec<StoredCell>),
}

impl Serialize for ArchiveCells<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq;
        #[derive(Serialize)]
        struct Cell<'a> {
            polygon: &'a [(f64, f64)],
            color_rgba: (u8, u8, u8, u8),
            snr_db: Option<f64>,
            unavailable_offline: bool,
            best_unit: Option<&'a BestUnitCoverage>,
        }
        match self {
            Self::Borrowed(cells) => {
                let mut sequence = serializer.serialize_seq(Some(cells.len()))?;
                for cell in *cells {
                    sequence.serialize_element(&Cell {
                        polygon: &cell.polygon,
                        color_rgba: cell.color_rgba,
                        snr_db: cell.snr_db.is_finite().then_some(cell.snr_db),
                        unavailable_offline: cell.unavailable_offline,
                        best_unit: cell.best_unit.as_ref(),
                    })?;
                }
                sequence.end()
            }
            Self::Loaded(cells) => cells.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for ArchiveCells<'_> {
    fn deserialize<D: serde::Deserializer<'de>>(decoder: D) -> Result<Self, D::Error> {
        read_cells(decoder).map(Self::Loaded)
    }
}

#[derive(Serialize, Deserialize)]
struct StoredCoverage<'a> {
    #[serde(default)]
    pub schema_version: crate::schema::Version,
    #[serde(flatten)]
    pub extensions: crate::schema::Extensions,
    version: u32,
    session_id: SessionId,
    cells: ArchiveCells<'a>,
    resolution_m: f64,
    range_m: f64,
    snr_good: f64,
    snr_fair: f64,
    snr_marginal: f64,
    merge_mode: CoverageMergeMode,
    #[serde(deserialize_with = "read_ids")]
    node_ids: Vec<NodeId>,
    created_unix: u64,
    bounds: Option<Bounds>,
    provenance: CoverageProvenance,
}

/// Writes `artifact` to `path` atomically via `control.publish`. Refuses to replace an existing
/// file unless `overwrite`, and refuses artifacts without provenance. Worker threads only.
pub fn save(
    path: &Path,
    artifact: &CoverageArtifact,
    overwrite: bool,
    control: &ExportControl,
) -> Result<(), String> {
    control.check()?;
    if path.exists() && !overwrite {
        return Err("Destination exists; set overwrite explicitly to replace it.".into());
    }
    if artifact.node_ids.len() > 4096
        || artifact
            .provenance
            .as_ref()
            .is_some_and(|p| p.transmitters.len() > 4096)
    {
        return Err("Coverage artifact exceeds 4096 nodes.".into());
    }
    let mut provenance = artifact
        .provenance
        .clone()
        .ok_or("This legacy result lacks RF provenance; recalculate before durable save.")?;
    if artifact.cells.len() > MAX_CELLS {
        return Err(format!("Coverage artifact exceeds {MAX_CELLS} cells."));
    }
    if !provenance.loaded {
        provenance.domain_sha256_v1 = Some(artifact.domain_digest(control)?);
    }
    for cell in &artifact.cells {
        control.check()?;
        if cell.best_unit.as_ref().is_some_and(|b| {
            b.nodes.len() > 4096
                || b.margins.len() > b.nodes.len()
                || b.directional_margins.len() > b.nodes.len()
        }) {
            return Err("Coverage artifact exceeds per-cell bounds.".into());
        }
    }
    let stored = StoredCoverage {
        schema_version: Default::default(),
        extensions: provenance.archive_extensions.clone(),
        version: 1,
        session_id: artifact.session_id.clone(),
        cells: ArchiveCells::Borrowed(&artifact.cells),
        resolution_m: artifact.resolution_m,
        range_m: artifact.range_m,
        snr_good: artifact.snr_good,
        snr_fair: artifact.snr_fair,
        snr_marginal: artifact.snr_marginal,
        merge_mode: artifact.merge_mode,
        node_ids: artifact.node_ids.clone(),
        created_unix: artifact.created_unix,
        bounds: artifact.bounds,
        provenance,
    };
    control.publish_file(path, overwrite, |staged| {
        let file = std::fs::File::create(staged).map_err(|e| e.to_string())?;
        let mut writer = control.writer(file);
        writer.write_all(&[0; 48]).map_err(|e| e.to_string())?;
        let encoder = zstd::stream::write::Encoder::new(writer, 3).map_err(|e| e.to_string())?;
        let mut payload = std::io::BufWriter::with_capacity(
            64 * 1024,
            LimitedWriter {
                inner: HashWriter {
                    inner: encoder,
                    hash: Sha256::new(),
                    control,
                },
                bytes: 0,
                maximum: MAX_BYTES,
            },
        );
        serde_json::to_writer(&mut payload, &stored).map_err(|e| e.to_string())?;
        let payload = payload.into_inner().map_err(|e| e.to_string())?;
        let checksum = payload.inner.hash.finalize();
        let mut writer = payload.inner.inner.finish().map_err(|e| e.to_string())?;
        if writer.seek(SeekFrom::End(0)).map_err(|e| e.to_string())? > MAX_FILE {
            return Err("Compressed coverage exceeds 256 MiB.".into());
        }
        writer.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
        writer
            .write_all(MAGIC)
            .and_then(|_| writer.write_all(&payload.bytes.to_le_bytes()))
            .and_then(|_| writer.write_all(&checksum))
            .and_then(|_| writer.flush())
            .map_err(|e| e.to_string())
    })
}
/// Reads and validates a coverage archive. Every size, checksum, finiteness and geometry check
/// returns `Err` rather than panicking; the result is not yet bound to any network (see
/// `validate_binding`). Worker threads only.
pub fn load(path: &Path, control: &ExportControl) -> Result<CoverageArtifact, String> {
    control.check()?;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_FILE {
        return Err("Coverage file exceeds 256 MiB.".into());
    }
    let mut header = [0u8; 48];
    file.read_exact(&mut header)
        .map_err(|e| format!("Truncated coverage header: {e}"))?;
    if &header[..8] == b"RCCOV002" {
        return Err(
            "This is a machine-local coverage cache. Choose a portable RCCOV001 archive.".into(),
        );
    }
    if &header[..8] != MAGIC {
        return Err("Unsupported coverage archive format/version.".into());
    }
    let length = u64::from_le_bytes(header[8..16].try_into().map_err(|_| "Invalid length")?);
    if length > MAX_BYTES {
        return Err("Expanded coverage exceeds 1024 MiB.".into());
    }
    let mut reader = std::io::BufReader::new(CancelReader {
        inner: HashReader {
            inner: archive_decoder(&mut file, length + 1)?,
            hash: Sha256::new(),
            bytes: 0,
        },
        control,
    });
    let parsed = serde_json::from_reader::<_, StoredCoverage<'_>>(&mut reader);
    std::io::copy(&mut reader, &mut std::io::sink())
        .map_err(|e| format!("Invalid compressed coverage: {e}"))?;
    let hashed = reader.into_inner().inner;
    if hashed.bytes != length || hashed.hash.finalize().as_slice() != &header[16..] {
        return Err("Coverage length or integrity checksum mismatch.".into());
    }
    control.check()?;
    let mut stored = parsed.map_err(|e| format!("Invalid coverage payload: {e}"))?;
    stored.provenance.archive_extensions = stored.extensions;
    if stored.version != 1 {
        return Err("Unsupported coverage payload version.".into());
    }
    let ArchiveCells::Loaded(stored_cells) = stored.cells else {
        return Err("Coverage archive has no decoded cells.".into());
    };
    if stored_cells.len() > MAX_CELLS || stored.node_ids.len() > 4096 {
        return Err("Coverage artifact exceeds cell/node bounds.".into());
    }
    if !stored.resolution_m.is_finite()
        || stored.resolution_m <= 0.
        || !stored.range_m.is_finite()
        || stored.range_m <= 0.
    {
        return Err("Invalid coverage dimensions.".into());
    }
    if [
        stored.snr_good,
        stored.snr_fair,
        stored.snr_marginal,
        stored.provenance.angular_resolution_deg,
    ]
    .iter()
    .any(|v| !v.is_finite())
        || stored.provenance.angular_resolution_deg <= 0.
    {
        return Err("Invalid coverage thresholds/angular resolution.".into());
    }
    if let Some(bounds) = stored.bounds {
        bounds.validate()?;
    }
    if let Some(bounds) = stored.provenance.source_extent {
        bounds.validate()?;
    }
    let mut cells = Vec::with_capacity(stored_cells.len());
    for cell in stored_cells {
        control.check()?;
        if cell.polygon.len() < 3
            || cell.polygon.len() > 64
            || cell.polygon.iter().any(|(lat, lon)| {
                !lat.is_finite()
                    || !lon.is_finite()
                    || !(-90.0..=90.0).contains(lat)
                    || !(-180.0..=180.0).contains(lon)
            })
        {
            return Err("Invalid coverage polygon.".into());
        }
        if let Some(best) = &cell.best_unit {
            if best.directional_margins.len() > best.nodes.len()
                || best.directional_margins.iter().any(|m| {
                    m.node_index as usize >= best.nodes.len()
                        || m.tx_margin_db.is_some_and(|v| !v.is_finite())
                        || m.rx_margin_db.is_some_and(|v| !v.is_finite())
                })
            {
                return Err("Invalid directional per-node margin/index.".into());
            }
            if best.nodes.len() > 4096
                || best.margins.len() > best.nodes.len()
                || best.winner_index as usize >= best.nodes.len()
                || best.margins.iter().any(|margin| {
                    margin.node_index as usize >= best.nodes.len()
                        || !margin.fade_margin_db.is_finite()
                })
            {
                return Err("Invalid per-node coverage margin/index.".into());
            }
        }
        if cell.snr_db.is_none() && !cell.unavailable_offline {
            return Err("Non-finite signal must be marked unavailable.".into());
        }
        cells.push(HexCell {
            polygon: cell.polygon,
            color_rgba: cell.color_rgba,
            snr_db: cell.snr_db.unwrap_or(f64::NAN),
            unavailable_offline: cell.unavailable_offline,
            best_unit: cell.best_unit.map(BestUnitCoverage::from),
        });
    }
    // The id is not persisted; the store assigns a fresh handle when the artifact is stored.
    stored.provenance.loaded = true;
    let mut artifact = CoverageArtifact {
        id: CoverageId::placeholder(),
        session_id: stored.session_id,
        cells,
        resolution_m: stored.resolution_m,
        range_m: stored.range_m,
        snr_good: stored.snr_good,
        snr_fair: stored.snr_fair,
        snr_marginal: stored.snr_marginal,
        merge_mode: stored.merge_mode,
        node_ids: stored.node_ids,
        created_unix: stored.created_unix,
        bounds: stored.bounds,
        provenance: Some(stored.provenance),
    };
    if artifact
        .provenance
        .as_ref()
        .and_then(|p| p.domain_sha256_v1)
        != Some(artifact.domain_digest(control)?)
    {
        artifact.restrict_to_history("Missing or inconsistent coverage domain evidence.");
    }
    Ok(artifact)
}

fn archive_decoder(file: &mut std::fs::File, size: u64) -> Result<impl Read + '_, String> {
    let mut decoder =
        zstd::stream::read::Decoder::new(file.take(MAX_FILE - 48)).map_err(|e| e.to_string())?;
    // Limit the decoder history independently of the expanded payload budget.
    decoder.window_log_max(27).map_err(|e| e.to_string())?;
    Ok(decoder.take(size))
}

struct HashWriter<'a, W> {
    inner: W,
    hash: Sha256,
    control: &'a ExportControl,
}

struct HashReader<R> {
    inner: R,
    hash: Sha256,
    bytes: u64,
}

impl<R: Read> Read for HashReader<R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(bytes)?;
        self.hash.update(&bytes[..read]);
        self.bytes += read as u64;
        Ok(read)
    }
}

impl<W: Write> Write for HashWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.control.check().map_err(std::io::Error::other)?;
        let written = self.inner.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.control.check().map_err(std::io::Error::other)?;
        self.inner.flush()
    }
}
/// Checks the cancellation flag before each read so deserialization stops promptly.
struct CancelReader<'a, R> {
    inner: R,
    control: &'a ExportControl,
}
/// Fails writes past `maximum` bytes so serialization aborts before the payload is fully built.
struct LimitedWriter<W> {
    inner: W,
    bytes: u64,
    maximum: u64,
}
impl<W: Write> Write for LimitedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.bytes.saturating_add(bytes.len() as u64) > self.maximum {
            return Err(std::io::Error::other(
                "Expanded coverage exceeds its serialization size limit",
            ));
        }
        let n = self.inner.write(bytes)?;
        self.bytes += n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}
impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
        self.control.check().map_err(std::io::Error::other)?;
        self.inner.read(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn fixture() -> CoverageArtifact {
        use crate::jobs::{
            CoverageNodeDirectionalMargins, CoverageNodeMargin, CoverageNodeSummary,
        };
        let receiver = super::super::link::default_receiver();
        CoverageArtifact {
            id: CoverageId::placeholder(),
            session_id: SessionId::from_client_string("old"),
            cells: vec![
                HexCell {
                    polygon: vec![(47., -122.), (47.001, -122.), (47., -122.001)],
                    color_rgba: (1, 2, 3, 255),
                    snr_db: 9.,
                    unavailable_offline: false,
                    best_unit: Some(BestUnitCoverage {
                        nodes: vec![CoverageNodeSummary {
                            id: 2,
                            name: "A".into(),
                        }]
                        .into(),
                        winner_index: 0,
                        margins: vec![CoverageNodeMargin {
                            node_index: 0,
                            fade_margin_db: 9.,
                        }],
                        directional_margins: vec![CoverageNodeDirectionalMargins {
                            node_index: 0,
                            tx_margin_db: Some(9.),
                            rx_margin_db: None,
                        }],
                    }),
                },
                HexCell {
                    polygon: vec![(47., -121.), (47.001, -121.), (47., -121.001)],
                    color_rgba: (0, 0, 0, 0),
                    snr_db: f64::NAN,
                    unavailable_offline: true,
                    best_unit: None,
                },
            ],
            resolution_m: 100.,
            range_m: 1000.,
            snr_good: 20.,
            snr_fair: 10.,
            snr_marginal: 0.,
            merge_mode: CoverageMergeMode::BestUnit,
            node_ids: vec![2],
            created_unix: 1,
            bounds: None,
            provenance: Some(CoverageProvenance {
                domain_sha256_v1: None,
                rf_network_v1: None,
                matched_request: None,
                loaded: false,
                historical: None,
                archive_extensions: Default::default(),
                extensions: Default::default(),
                outcome: None,
                network_sha256: "network".into(),
                model_data_sha256: "model".into(),
                source_extent: None,
                source_data_fingerprint: None,
                transmitters: Vec::new(),
                propagation: Default::default(),
                terrain: serde_json::json!({}),
                land_cover: serde_json::json!({}),
                direction: CoverageMode::RxCoverage,
                algorithm: None,
                project_workspace: false,
                unique_target: None,
                map_sites: None,
                minimum_margin_db: None,
                receiver,
                angular_resolution_deg: 1.,
                application_version: "fixture".into(),
            }),
        }
    }
    #[test]
    fn coverage_archive_desktop_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("exchange.rccov");
        let control = ExportControl::default();
        use crate::analysis::fixtures::{
            service_report_network, service_report_partial, service_report_run,
        };
        let mut session = Session {
            id: SessionId::from_client_string("desktop"),
            origin: None,
            dirty: false,
            migrated_on_load: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        let mut engine = super::super::engine::TestEngine::new();
        service_report_network(&mut session, &engine);
        let mut mcp = service_report_run(&session, &engine, 100., false);
        service_report_partial(&mut mcp);
        let identity = mcp.provenance.as_ref().unwrap();
        let mut request = CoverageRequest::new(identity.receiver.clone());
        request.algorithm = identity.algorithm.unwrap();
        request.range_m = mcp.range_m;
        request.mode = identity.direction;
        request.transmitters = identity.transmitters.clone();
        let cancel = CancellationToken::new();
        let source = CoverageSource {
            version: identity.outcome.unwrap().service.unwrap().version,
            contributors: mcp.node_ids.clone().into(),
            mode: request.mode,
            merge: mcp.merge_mode,
            radius_m: mcp.resolution_m,
            outcome: identity.outcome.unwrap(),
        };
        let desktop = CoverageArtifact::from_completed_run(
            &session, &engine, &request, source, &mcp.cells, &cancel,
        )
        .unwrap();
        let mut subset = request.clone();
        subset.transmitters.pop();
        for donor in [&desktop, &mcp] {
            session.mesh.config.coverage_workspace = None;
            save(&path, donor, true, &control).unwrap();
            let mut loaded = load(&path, &control).unwrap();
            assert_eq!(loaded.bounds, donor.bounds);
            assert_eq!(loaded.cells.len(), donor.cells.len());
            assert_eq!(
                loaded
                    .provenance
                    .as_ref()
                    .unwrap()
                    .outcome
                    .unwrap()
                    .unavailable_paths,
                1
            );
            for (a, b) in donor.cells.iter().zip(&loaded.cells) {
                assert_eq!(a.polygon, b.polygon);
                assert_eq!(
                    serde_json::to_value(&a.best_unit.as_ref().unwrap().directional_margins)
                        .unwrap(),
                    serde_json::to_value(&b.best_unit.as_ref().unwrap().directional_margins)
                        .unwrap()
                );
            }
            let same_inputs = loaded.inspect_attachment(&session, &engine, Some(&request), &cancel);
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical(),
                "No independent policy in this session"
            );
            session.mesh.config.smooth_coverage_colors =
                !session.mesh.config.smooth_coverage_colors;
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, Some(&request), &cancel)
                    .is_current()
            );
            session.mesh.config.smooth_coverage_colors =
                !session.mesh.config.smooth_coverage_colors;
            let changed_subset =
                loaded.inspect_attachment(&session, &engine, Some(&subset), &cancel);
            session.mesh.config.coverage_hex_resolution_m = 100.;
            session.mesh.config.coverage_range_m = 1000.;
            session.mesh.config.coverage_workspace =
                Some(crate::coverage_workspace::CoverageWorkspace {
                    selected_nodes: vec![3, 7],
                    selection_order: vec![7, 3],
                    mode: CoverageMode::TwoWayCoverage,
                    test_node: crate::coverage_workspace::default_test_node(),
                    land_cover: engine.land_cover_config(),
                    ..Default::default()
                });
            let matched = loaded.inspect_attachment(&session, &engine, None, &cancel);
            assert!(matched.is_current(), "{matched:?}");
            loaded.validate_binding(&session, &engine).unwrap();
            // A receiving engine's default may differ from its saved project.
            let saved = engine.land_cover_config();
            assert!(!saved.enabled);
            let mut enabled = saved.clone();
            enabled.enabled = true;
            engine.set_land_cover_config(enabled.clone());
            let matched = loaded.inspect_attachment(&session, &engine, None, &cancel);
            assert!(matched.is_current(), "{matched:?}");
            loaded.validate_binding(&session, &engine).unwrap();
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, Some(&request), &cancel)
                    .is_historical()
            );
            session
                .mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .land_cover = enabled;
            assert!(loaded.validate_binding(&session, &engine).is_err());
            session
                .mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .land_cover = saved.clone();
            engine.set_land_cover_config(saved);
            session
                .mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .threshold_db = 1.;
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical()
            );
            assert!(loaded.validate_binding(&session, &engine).is_err());
            let workspace = session.mesh.config.coverage_workspace.as_mut().unwrap();
            workspace.threshold_db = 0.;
            workspace.selected_nodes.pop();
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical()
            );
            session
                .mesh
                .config
                .coverage_workspace
                .as_mut()
                .unwrap()
                .selected_nodes
                .push(7);
            assert!(
                same_inputs.is_current() && changed_subset.is_historical(),
                "{same_inputs:?}"
            );
            let mut different = request.clone();
            different.set_desktop_policy(11., None, engine.land_cover_config());
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, Some(&different), &cancel)
                    .is_historical()
            );
            let id = loaded.provenance.as_mut().unwrap();
            let outcome = id.outcome.take();
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical()
            );
            loaded.provenance.as_mut().unwrap().outcome = outcome;
            loaded.resolution_m += 1.;
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical()
            );
            loaded.resolution_m -= 1.;
            loaded
                .provenance
                .as_mut()
                .unwrap()
                .outcome
                .as_mut()
                .unwrap()
                .service
                .as_mut()
                .unwrap()
                .data_digest[0] ^= 1;
            assert!(
                loaded
                    .inspect_attachment(&session, &engine, None, &cancel)
                    .is_historical()
            );
        }
        let loaded = load(&path, &control).unwrap();
        // The opposite direction also uses the recipient's policy. A
        // fresh ad hoc run can verify a donor produced by workspace replay.
        let project = CoverageRequest::from_project(&session).unwrap();
        let (_, replay) = super::super::coverage::run_artifact(
            &engine,
            &session,
            &project,
            &super::super::JobContext::standalone("replay", "saved coverage"),
        )
        .unwrap();
        assert!(replay.provenance.as_ref().unwrap().project_workspace);
        save(&path, &replay, true, &control).unwrap();
        let mut from_project = load(&path, &control).unwrap();
        let workspace = session.mesh.config.coverage_workspace.take();
        let matched = from_project.attach_to_session(&session, &engine, Some(&mcp), &cancel);
        assert!(matched.is_current(), "{matched:?}");
        from_project.validate_binding(&session, &engine).unwrap();
        session.mesh.config.coverage_workspace = workspace;
        session.mesh.frequency_mhz += 1.;
        assert!(
            loaded
                .inspect_attachment(&session, &engine, None, &cancel)
                .is_historical()
        );
        session.mesh.frequency_mhz -= 1.;
        let mut propagation = engine.propagation();
        propagation.itm.surface_refractivity_n += 1.;
        engine.set_test_propagation(propagation);
        assert!(
            loaded
                .inspect_attachment(&session, &engine, None, &cancel)
                .is_historical()
        );
        let mut header = [0; 48];
        header[..8].copy_from_slice(b"RCCOV002");
        std::fs::write(&path, header).unwrap();
        assert!(load(&path, &control).unwrap_err().contains("machine-local"));
        header[..8].copy_from_slice(b"RCCOV003");
        std::fs::write(&path, header).unwrap();
        assert!(load(&path, &control).unwrap_err().contains("Unsupported"));
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_FILE + 1)
            .unwrap();
        assert!(load(&path, &control).unwrap_err().contains("256 MiB"));
        let mut too_many = fixture();
        too_many.node_ids = vec![2; 4097];
        assert!(save(&path, &too_many, true, &control).is_err());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), MAX_FILE + 1);
    }

    #[test]
    fn legacy_donor_cannot_be_promoted_by_reexport_or_checksum_repair() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("historical.rccov");
        let control = ExportControl::default();
        save(&path, &fixture(), false, &control).unwrap();
        let mut donor = load(&path, &control).unwrap();
        donor.cells[0].polygon[0].0 += 0.001;
        save(&path, &donor, true, &control).unwrap();
        let mut donor = load(&path, &control).unwrap();
        assert!(donor.provenance.as_ref().unwrap().historical.is_some());
        donor.provenance.as_mut().unwrap().domain_sha256_v1 = None;
        for _ in 0..2 {
            save(&path, &donor, true, &control).unwrap();
            donor = load(&path, &control).unwrap();
            let id = donor.provenance.as_ref().unwrap();
            assert!(id.domain_sha256_v1.is_none() && id.historical.is_some());
            assert_eq!(donor.cells[0].snr_db, 9.);
        }
        let folder = dir.path().join("existing.rccov");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("original"), b"keep").unwrap();
        assert!(save(&folder, &donor, true, &control).is_err());
        assert_eq!(std::fs::read(folder.join("original")).unwrap(), b"keep");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn archive_schema_versions_and_extensions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("archive.rccov");
        let c = ExportControl::default();
        let mut a = fixture();
        a.provenance.as_mut().unwrap().rf_network_v1 = Some([7; 32]);
        let extra = &mut a.provenance.as_mut().unwrap().archive_extensions;
        std::sync::Arc::make_mut(extra).insert("custom".into(), serde_json::json!("sample"));
        save(&path, &a, false, &c).unwrap();
        let loaded = load(&path, &c).unwrap();
        assert_eq!(
            loaded.provenance.unwrap().archive_extensions["custom"],
            "sample"
        );
        let raw = std::fs::read(path).unwrap();
        let payload = zstd::stream::decode_all(&raw[48..]).unwrap();
        let mut json: serde_json::Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(json["schema_version"], "1.0");
        // The original RCCOV001 reader flattened unknown provenance keys
        // into Extensions. Exercise that contract without the new field.
        #[derive(Deserialize)]
        struct LegacyProvenance {
            network_sha256: String,
            #[serde(flatten)]
            extensions: crate::schema::Extensions,
        }
        let legacy =
            serde_json::from_value::<LegacyProvenance>(json["provenance"].clone()).unwrap();
        assert_eq!(legacy.network_sha256, "network");
        assert_eq!(
            legacy.extensions["rf_network_v1"],
            serde_json::json!([7u8; 32].to_vec())
        );
        assert_eq!(
            legacy.extensions["domain_sha256_v1"]
                .as_array()
                .unwrap()
                .len(),
            32
        );
        json.as_object_mut().unwrap().remove("schema_version");
        assert!(serde_json::from_value::<StoredCoverage>(json.clone()).is_ok());
        json["schema_version"] = serde_json::json!("3.0");
        assert!(serde_json::from_value::<StoredCoverage>(json).is_err());
    }

    #[test]
    fn durable_restart_keeps_numeric_direction_unknowns_and_fresh_handle() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("map.rccov");
        let c = ExportControl::default();
        let old = super::super::artifacts::CoverageStore::new();
        let id = old.store(fixture()).unwrap();
        save(&path, &old.get(&id).unwrap(), false, &c).unwrap();
        drop(old);
        let current = super::super::artifacts::CoverageStore::new();
        let loaded = load(&path, &c).unwrap();
        assert_eq!(
            loaded.cells[0].best_unit.as_ref().unwrap().margins[0].fade_margin_db,
            9.
        );
        assert_eq!(
            loaded.cells[0]
                .best_unit
                .as_ref()
                .unwrap()
                .directional_margins[0]
                .rx_margin_db,
            None
        );
        assert!(loaded.cells[1].unavailable_offline && loaded.cells[1].snr_db.is_nan());
        assert_eq!(
            loaded.provenance.as_ref().unwrap().direction,
            CoverageMode::RxCoverage
        );
        let new = current.store(loaded).unwrap();
        assert!(current.get(&new).is_ok());
        assert_ne!(id, new);
        let bytes = std::fs::read(&path).unwrap();
        let mut tampered = bytes.clone();
        tampered[16] ^= 1;
        std::fs::write(&path, tampered).unwrap();
        assert!(load(&path, &c).unwrap_err().contains("checksum"));
        std::fs::write(&path, &bytes).unwrap();
        c.cancel();
        assert!(save(&path, &fixture(), true, &c).is_err());
        assert_eq!(bytes, std::fs::read(path).unwrap());
    }
    #[test]
    fn saved_reload_preserves_gap_failure_service_and_candidate_answers() {
        use crate::analysis::{
            builder::permissive_policy,
            candidates::{CandidateInputs, CandidateOptions, rank_candidates_with_options},
            coverage::build_coverage_index,
            jobs::CancellationToken,
            service::{ServiceInputs, ServiceScenario, calculate_failure_impact},
            sweep::{ServiceDirection, backbone_service_state},
        };
        let mut original = fixture();
        original.provenance.as_mut().unwrap().direction = CoverageMode::TwoWayCoverage;
        original.cells[0]
            .best_unit
            .as_mut()
            .unwrap()
            .directional_margins[0]
            .rx_margin_db = Some(9.);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("answers.rccov");
        save(&path, &original, false, &ExportControl::default()).unwrap();
        let loaded = load(&path, &ExportControl::default()).unwrap();
        let snapshot = crate::analysis::fixtures::SnapshotBuilder::with_nodes(3)
            .backbone(0)
            .mutual(0, 1)
            .mutual(1, 2)
            .build();
        let policy = permissive_policy();
        let cancel = CancellationToken::new();
        let answers = |artifact: &CoverageArtifact| {
            let (index, _) =
                build_coverage_index(&artifact.cells, &snapshot, &policy, &cancel).unwrap();
            assert!(index.has_two_way_inputs());
            let baseline = backbone_service_state(
                &snapshot,
                &policy,
                &[false; 3],
                &[0],
                ServiceDirection::TwoWay,
            );
            let mut failures = Vec::new();
            for failed in 0..3u16 {
                let mut removed = [false; 3];
                removed[usize::from(failed)] = true;
                let surviving = backbone_service_state(
                    &snapshot,
                    &policy,
                    &removed,
                    &[0],
                    ServiceDirection::TwoWay,
                );
                let impact = calculate_failure_impact(
                    failed,
                    Vec::new(),
                    &ServiceInputs {
                        facilities: None,
                        scenario: ServiceScenario {
                            baseline_connected: &baseline.connected,
                            surviving_connected: &surviving.connected,
                        },
                        coverage_index: Some(&index),
                        population: None,
                        include_redundancy: true,
                    },
                    &cancel,
                )
                .unwrap();
                failures.push((impact.coverage_cells_lost, impact.redundancy_cells_lost));
            }
            let ranked = rank_candidates_with_options(
                &snapshot,
                &[2],
                CandidateInputs {
                    coverage: Some(&index),
                    population: None,
                    facilities: None,
                },
                &CandidateOptions {
                    policy: policy.clone(),
                    direction: ServiceDirection::TwoWay,
                    route_pair: None,
                    weights: Default::default(),
                },
                &cancel,
            )
            .unwrap();
            let gaps = super::super::gaps::gap_cells(
                artifact,
                Bounds {
                    min_lat: 46.,
                    max_lat: 48.,
                    min_lon: -123.,
                    max_lon: -120.,
                },
                10.,
            )
            .unwrap()
            .into_iter()
            .map(|gap| (gap.gap_rank, gap.cell.polygon, gap.cell.snr_db))
            .collect::<Vec<_>>();
            (failures, serde_json::to_value(ranked).unwrap(), gaps)
        };
        let before = answers(&original);
        let after = answers(&loaded);
        assert_eq!(before, after);
        assert_eq!(after.0[1].0, Some(1));
        assert_eq!(after.1[0]["raw_metrics"]["added_coverage_cells"], 1);
        assert_eq!(after.2.len(), 1);
    }
    #[test]
    fn bounded_parser_refuses_extra_elements_during_deserialization() {
        #[derive(Deserialize)]
        struct Small {
            #[serde(deserialize_with = "three")]
            items: Vec<u32>,
        }
        fn three<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<u32>, D::Error> {
            read_bounded::<D, u32, 3>(d)
        }
        assert_eq!(
            serde_json::from_str::<Small>(r#"{"items":[1,2,3]}"#)
                .unwrap()
                .items
                .len(),
            3
        );
        assert!(
            serde_json::from_str::<Small>(r#"{"items":[1,2,3,4]}"#)
                .err()
                .unwrap()
                .to_string()
                .contains("bound")
        );
    }
    #[test]
    fn service_coverage_provenance_archive_rebinds_only_matching_radios() {
        use crate::analysis::{
            builder::{SnapshotOptions, build_snapshot, permissive_policy},
            evidence::{ServiceSettings, complete_grid},
            jobs::CancellationToken,
        };
        let mut session = Session {
            id: SessionId::from_client_string("frozen"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        let engine = super::super::engine::TestEngine::new();
        session.mesh.add_node(crate::graph::models::NodeProfile {
            id: 2,
            lat: 43.25,
            lon: -78.75,
            ..Default::default()
        });
        let mut a = fixture();
        a.cells.truncate(1);
        a.cells[0].polygon =
            crate::engine::site_finder::hex_cell_polygon(0, 0, a.resolution_m).to_vec();
        a.cells[0].best_unit.as_mut().unwrap().directional_margins[0].rx_margin_db = Some(10.);
        let identity = a.provenance.as_mut().unwrap();
        let land = crate::engine::landcover::LandCoverConfig::default();
        identity.network_sha256 = network_fingerprint(&session).unwrap();
        identity.model_data_sha256 = model_fingerprint(&engine).unwrap();
        identity.direction = CoverageMode::TwoWayCoverage;
        identity.algorithm = Some(crate::jobs::CoverageAlgorithm::VertexGrid);
        identity.land_cover = serde_json::to_value(&land).unwrap();
        let settings = ServiceSettings {
            receiver: &identity.receiver,
            method: identity.algorithm.unwrap(),
            requested_radius_m: 50.,
            frequency_mhz: session.mesh.frequency_mhz,
            range_m: a.range_m,
            angular_resolution_deg: identity.angular_resolution_deg,
            propagation: &identity.propagation,
            land_cover: &land,
            noise: &session.mesh.config.ambient_noise,
        };
        let input_digest = settings
            .digest([session.mesh.resolve_node(2)].into_iter(), || true)
            .unwrap();
        identity.outcome = Some(crate::jobs::CoverageOutcome {
            service: Some(crate::jobs::ServiceReceipt {
                schema: 2,
                data_digest: crate::coverage_run::ServiceData {
                    terrain: engine.terrain(),
                    land_cover: engine.land_cover(),
                    settings: &identity.propagation,
                    noise: &session.mesh.config.ambient_noise,
                    range_m: a.range_m,
                }
                .digest(&[session.mesh.resolve_node(2).unwrap()], || true)
                .unwrap(),
                version: 7,
                input_digest,
                method: settings.method,
                requested_radius_m: 50.,
                radius_m: a.resolution_m,
                cells: 1,
                live_data: Some([1; 4]),
            }),
            ..Default::default()
        });
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("service.rccov");
        save(&path, &a, false, &ExportControl::default()).unwrap();
        let a = load(&path, &ExportControl::default()).unwrap();
        let (snapshot, _) = build_snapshot(&session.mesh, &SnapshotOptions::at_revision(0));
        let cancel = CancellationToken::new();
        let bound = |session: &Session| {
            let (source, need) = a.service_binding(session, &snapshot, &cancel).unwrap();
            complete_grid(
                source,
                &need,
                &a.cells,
                &snapshot,
                &permissive_policy(),
                None,
                &cancel,
            )
            .unwrap()
        };
        assert!(bound(&session).is_some());
        a.validate_binding(&session, &engine).unwrap();
        let tile = engine
            .terrain()
            .cache_dir()
            .join("3dep13/USGS_13_n44w079.tif");
        std::fs::create_dir_all(tile.parent().unwrap()).unwrap();
        std::fs::write(tile, [1, 2, 3]).unwrap();
        assert!(
            a.validate_binding(&session, &engine)
                .unwrap_err()
                .contains("measured surfaces")
        );
        session.mesh.frequency_mhz += 1.;
        assert!(bound(&session).is_none());
    }

    #[test]
    fn frozen_models_keep_original_inputs_and_serialization_stops_at_budget() {
        let session = Session {
            id: SessionId::from_client_string("frozen"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        let request = CoverageRequest::new(super::super::link::default_receiver());
        let mut propagation = crate::engine::propagation::PropagationSettings::default();
        let mut terrain = crate::engine::terrain::TerrainManagerConfig::default();
        let mut land = crate::engine::landcover::LandCoverConfig::default();
        let identity =
            CoverageProvenance::from_models(&session, &request, &propagation, &terrain, &land)
                .unwrap();
        propagation.itm.surface_refractivity_n = 330.;
        terrain.glo30_vertical_offset_m = 25.;
        land.enabled = false;
        let changed =
            CoverageProvenance::from_models(&session, &request, &propagation, &terrain, &land)
                .unwrap();
        assert_ne!(identity.model_data_sha256, changed.model_data_sha256);
        assert_eq!(identity.terrain["glo30_vertical_offset_m"], 0.);
        assert_eq!(identity.land_cover["enabled"], true);
        let mut bytes = Vec::new();
        let mut writer = LimitedWriter {
            inner: &mut bytes,
            bytes: 0,
            maximum: 3,
        };
        writer.write_all(b"abc").unwrap();
        assert!(writer.write_all(b"d").is_err());
        assert_eq!(bytes, b"abc");
    }
    #[test]
    fn expanded_stream_cannot_overrun_declared_coverage_length() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("short.rccov");
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&1u64.to_le_bytes());
        data.extend_from_slice(&Sha256::digest([0]));
        data.extend(zstd::encode_all(&[0u8; 65536][..], 1).unwrap());
        std::fs::write(&path, data).unwrap();
        assert!(
            load(&path, &ExportControl::default())
                .unwrap_err()
                .contains("checksum")
        );
    }

    #[test]
    fn rejects_truncation_version_size_and_cancel_without_allocating() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.rccov");
        std::fs::write(&path, MAGIC).unwrap();
        assert!(
            load(&path, &ExportControl::default())
                .unwrap_err()
                .contains("Truncated")
        );
        let mut h = [0u8; 48];
        h[..8].copy_from_slice(MAGIC);
        h[8..16].copy_from_slice(&(MAX_BYTES + 1).to_le_bytes());
        std::fs::write(&path, h).unwrap();
        assert!(
            load(&path, &ExportControl::default())
                .unwrap_err()
                .contains("1024 MiB")
        );
        let c = ExportControl::default();
        c.cancel();
        assert!(load(&path, &c).is_err());
    }
    #[test]
    fn network_identity_ignores_allocator_but_preserves_node_ids_and_edits() {
        let mut s = Session {
            id: SessionId::from_client_string("s"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        let before = network_fingerprint(&s).unwrap();
        s.mesh.frequency_mhz += 1.;
        assert_ne!(before, network_fingerprint(&s).unwrap());
        let mut state = s.mesh.to_state();
        let same = network_fingerprint(&s).unwrap();
        state.next_node_id += 50;
        s.mesh = crate::graph::routing::MeshNetwork::from_state(state);
        assert_eq!(same, network_fingerprint(&s).unwrap());
    }

    #[test]
    fn authored_fingerprint_matches_legacy_canonical_bytes_without_solved_edges() {
        use crate::graph::models::{DirectedLink, NodeProfile};
        let mut session = Session {
            id: SessionId::from_client_string("identity"),
            origin: None,
            migrated_on_load: false,
            dirty: false,
            mesh: crate::graph::routing::MeshNetwork::new(),
            solve_generation: 0,
        };
        for id in [20, 10] {
            session.mesh.add_node(NodeProfile {
                id,
                name: format!("Radio {id}"),
                ..Default::default()
            });
        }
        session.mesh.add_link(DirectedLink {
            source_id: 20,
            target_id: 10,
            path_loss_db: 120.0,
            snr_db: 12.0,
            rsl_dbm: -92.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let mut legacy = session.mesh.to_state();
        assert_eq!(legacy.links.len(), 1);
        legacy.nodes.sort_by_key(|n| n.id);
        legacy.links.clear();
        legacy.next_node_id = 0;
        let canonical = serde_json::to_value(legacy).unwrap();
        let expected = digest(&serde_json::to_vec(&canonical).unwrap());
        assert_eq!(network_fingerprint(&session).unwrap(), expected);
        session.mesh.clear_links();
        assert_eq!(network_fingerprint(&session).unwrap(), expected);
    }
}
