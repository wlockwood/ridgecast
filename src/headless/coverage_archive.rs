//! Versioned, bounded durable coverage artifacts; run only on workers.
//!
//! On-disk layout: an 8-byte magic, the uncompressed payload length (u64 little-endian), the
//! SHA-256 of the uncompressed payload (32 bytes), then the payload as a zstd stream of JSON
//! (`StoredCoverage`). Every read is bounded (file size, expanded size, cell and node counts)
//! because the file is untrusted input.
use super::artifacts::{CoverageArtifact, CoverageId};
use super::coverage::CoverageRequest;
use super::session::{Bounds, SessionId};
use super::{Engine, Session};
use crate::export_job::ExportControl;
use crate::graph::models::{NodeId, ResolvedNodeProfile};
use crate::jobs::{BestUnitCoverage, CoverageMergeMode, CoverageMode, HexCell};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::Path,
};

const MAGIC: &[u8; 8] = b"RCCOV001";
/// Cap on the uncompressed JSON payload, checked on save and again on load (zip-bomb guard).
const MAX_BYTES: u64 = 128 * 1024 * 1024;
/// Cap on the compressed file as stored on disk.
const MAX_FILE: u64 = 64 * 1024 * 1024;
const MAX_CELLS: usize = 150_000;

/// What a coverage result was computed from, so a later load can tell whether it still matches
/// the current network, model settings and cached source data before it is used for analysis.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CoverageProvenance {
    pub network_sha256: String,
    pub model_data_sha256: String,
    pub source_extent: Option<Bounds>,
    pub source_data_fingerprint: Option<[u8; 32]>,
    pub transmitters: Vec<super::coverage::CoverageTransmitter>,
    pub propagation: crate::engine::propagation::PropagationSettings,
    pub terrain: serde_json::Value,
    pub land_cover: serde_json::Value,
    pub direction: CoverageMode,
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
fn model_values(engine: &Engine) -> Result<(serde_json::Value, serde_json::Value), String> {
    model_values_from(&engine.terrain().config(), &engine.land_cover_config())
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
    let (terrain, land) = model_values(engine)?;
    serde_json::to_vec(&(engine.propagation(), terrain, land))
        .map(|bytes| digest(&bytes))
        .map_err(|e| e.to_string())
}
/// Fingerprint of the cached terrain and land-cover revisions under `bounds`, taken from a
/// circle centered on the box and reaching its corner. `None` when no data is cached there.
fn data_identity(engine: &Engine, bounds: Bounds, radio: &ResolvedNodeProfile) -> Option<[u8; 32]> {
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
        || true,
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
            network_sha256: network_fingerprint(session)?,
            model_data_sha256,
            source_extent: None,
            source_data_fingerprint: None,
            transmitters: request.transmitters.clone(),
            propagation: propagation.clone(),
            terrain,
            land_cover,
            direction: request.mode,
            receiver: request.receiver.clone(),
            angular_resolution_deg: request.angular_resolution_deg,
            application_version: env!("CARGO_PKG_VERSION").into(),
        })
    }
    /// Completes provenance after a run: fails if the model changed mid-calculation, otherwise
    /// records the solved extent and the source-data fingerprint for that extent.
    pub fn finish_run(mut self, engine: &Engine, bounds: Option<Bounds>) -> Result<Self, String> {
        if self.model_data_sha256 != model_fingerprint(engine)? {
            return Err("Coverage model/source settings changed during calculation; the obsolete result was not retained. Recalculate using current settings.".into());
        }
        self.source_extent = bounds;
        self.source_data_fingerprint =
            bounds.and_then(|b| data_identity(engine, b, &self.receiver));
        Ok(self)
    }
}
impl CoverageArtifact {
    /// Checks that this artifact still describes `session`'s network and the engine's current
    /// model and cached data. An `Err` explains why the coverage must be recalculated.
    pub fn validate_binding(&self, session: &Session, engine: &Engine) -> Result<(), String> {
        let Some(identity) = &self.provenance else {
            return Err("Coverage has no durable network/model identity; recalculate before binding it to this network. Historical standalone export is allowed.".into());
        };
        if identity.network_sha256 != network_fingerprint(session)? {
            return Err("Coverage belongs to a different or edited network (including node IDs); recalculate coverage. Historical standalone export remains available.".into());
        }
        if self.has_node_margins()
            && (self
                .node_ids
                .iter()
                .any(|id| session.mesh.get_node(*id).is_none())
                || self
                    .cells
                    .iter()
                    .filter_map(|cell| cell.best_unit.as_ref())
                    .flat_map(|details| details.nodes.iter())
                    .any(|node| session.mesh.get_node(node.id).is_none()))
        {
            return Err("Coverage per-node margins contain IDs absent from the current network; recalculate before analysis.".into());
        }
        if identity
            .source_extent
            .and_then(|bounds| data_identity(engine, bounds, &identity.receiver))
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
        if identity.model_data_sha256 != model_fingerprint(engine)? {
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
impl From<&BestUnitCoverage> for StoredBestUnit {
    fn from(best: &BestUnitCoverage) -> Self {
        Self {
            nodes: best.nodes.clone(),
            winner_index: best.winner_index,
            margins: best.margins.clone(),
            directional_margins: best.directional_margins.clone(),
        }
    }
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
#[derive(Serialize, Deserialize)]
struct StoredCoverage {
    version: u32,
    session_id: SessionId,
    #[serde(deserialize_with = "read_cells")]
    cells: Vec<StoredCell>,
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
    let provenance = artifact
        .provenance
        .clone()
        .ok_or("This legacy result lacks RF provenance; recalculate before durable save.")?;
    if artifact.cells.len() > MAX_CELLS {
        return Err("Coverage artifact exceeds 150000 cells.".into());
    }
    let mut cells = Vec::with_capacity(artifact.cells.len());
    for cell in &artifact.cells {
        control.check()?;
        cells.push(StoredCell {
            polygon: cell.polygon.clone(),
            color_rgba: cell.color_rgba,
            snr_db: cell.snr_db.is_finite().then_some(cell.snr_db),
            unavailable_offline: cell.unavailable_offline,
            best_unit: cell.best_unit.as_ref().map(StoredBestUnit::from),
        });
    }
    let stored = StoredCoverage {
        version: 1,
        session_id: artifact.session_id.clone(),
        cells,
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
    // CancelWriter checks serialization/compression output in bounded chunks.
    let mut payload = Vec::new();
    serde_json::to_writer(
        control.writer(LimitedWriter {
            inner: &mut payload,
            bytes: 0,
            maximum: MAX_BYTES,
        }),
        &stored,
    )
    .map_err(|e| e.to_string())?;
    if payload.len() as u64 > MAX_BYTES {
        return Err("Expanded coverage exceeds 128 MiB.".into());
    }
    let checksum = Sha256::digest(&payload);
    control.publish(path, |staged| {
        let file = std::fs::File::create(staged).map_err(|e| e.to_string())?;
        let mut writer = control.writer(file);
        writer
            .write_all(MAGIC)
            .and_then(|_| writer.write_all(&(payload.len() as u64).to_le_bytes()))
            .and_then(|_| writer.write_all(&checksum))
            .map_err(|e| e.to_string())?;
        let mut encoder =
            zstd::stream::write::Encoder::new(writer, 3).map_err(|e| e.to_string())?;
        encoder.write_all(&payload).map_err(|e| e.to_string())?;
        encoder.finish().map_err(|e| e.to_string())?;
        if std::fs::metadata(staged).map_err(|e| e.to_string())?.len() > MAX_FILE {
            return Err("Compressed coverage exceeds 64 MiB.".into());
        }
        Ok(())
    })
}
/// Reads and validates a coverage archive. Every size, checksum, finiteness and geometry check
/// returns `Err` rather than panicking; the result is not yet bound to any network (see
/// `validate_binding`). Worker threads only.
pub fn load(path: &Path, control: &ExportControl) -> Result<CoverageArtifact, String> {
    control.check()?;
    let mut file = std::fs::File::open(path).map_err(|e| e.to_string())?;
    if file.metadata().map_err(|e| e.to_string())?.len() > MAX_FILE {
        return Err("Coverage file exceeds 64 MiB.".into());
    }
    let mut header = [0u8; 48];
    file.read_exact(&mut header)
        .map_err(|e| format!("Truncated coverage header: {e}"))?;
    if &header[..8] != MAGIC {
        return Err("Unsupported coverage archive format/version.".into());
    }
    let length = u64::from_le_bytes(header[8..16].try_into().map_err(|_| "Invalid length")?);
    if length > MAX_BYTES {
        return Err("Expanded coverage exceeds 128 MiB.".into());
    }
    let mut decoder = zstd::stream::read::Decoder::new(file)
        .map_err(|e| e.to_string())?
        .take(length + 1);
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 65536];
    loop {
        control.check()?;
        let n = decoder
            .read(&mut chunk)
            .map_err(|e| format!("Invalid compressed coverage: {e}"))?;
        if n == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..n]);
    }
    if bytes.len() as u64 != length || Sha256::digest(&bytes).as_slice() != &header[16..] {
        return Err("Coverage length or integrity checksum mismatch.".into());
    }
    control.check()?;
    let stored: StoredCoverage = serde_json::from_reader(CancelReader {
        inner: bytes.as_slice(),
        control,
    })
    .map_err(|e| format!("Invalid coverage payload: {e}"))?;
    if stored.version != 1 {
        return Err("Unsupported coverage payload version.".into());
    }
    if stored.cells.len() > MAX_CELLS || stored.node_ids.len() > 4096 {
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
    let mut cells = Vec::with_capacity(stored.cells.len());
    for cell in stored.cells {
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
    Ok(CoverageArtifact {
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
    })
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
                network_sha256: "network".into(),
                model_data_sha256: "model".into(),
                source_extent: None,
                source_data_fingerprint: None,
                transmitters: Vec::new(),
                propagation: Default::default(),
                terrain: serde_json::json!({}),
                land_cover: serde_json::json!({}),
                direction: CoverageMode::RxCoverage,
                receiver,
                angular_resolution_deg: 1.,
                application_version: "fixture".into(),
            }),
        }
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
            let (index, centers) = build_coverage_index(&artifact.cells, &snapshot, &policy);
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
                        cell_centers: Some(&centers),
                        population: None,
                        include_redundancy: true,
                    },
                );
                failures.push((impact.coverage_cells_lost, impact.redundancy_cells_lost));
            }
            let ranked = rank_candidates_with_options(
                &snapshot,
                &[2],
                CandidateInputs {
                    coverage: Some(&index),
                    cell_centers: Some(&centers),
                    population: None,
                    hex_resolution_m: Some(100.0),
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
                .contains("128 MiB")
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
