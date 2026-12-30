//! Persistent per-node coverage grids. Every filesystem operation belongs on a worker.
use crate::engine::{landcover::LandCoverConfig, terrain::RasterBounds};
use crate::graph::models::ResolvedNodeProfile;
use crate::jobs::{CoverageAlgorithm, CoverageMode};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub type CoverageKey = [u8; 32];
const MAGIC: &[u8; 8] = b"RCCOV002";
/// Bump whenever propagation, grid enumeration, interpolation, or stored value semantics change.
// Version 7 honors GeoTIFF NoData tags and excludes missing terrain from online solves.
// Resolve overlapping WorldCover crops per sample, rather than per degree tile.
const CALCULATION_VERSION: u32 = 9;
const MAX_CELLS: usize = crate::coverage_run::MAX_HEADLESS_COVERAGE_CELLS;
const HEADER_BYTES: usize = 8 + 32 + 8 + 32;

/// On-disk store of per-node coverage grids, one zstd file per key under `<root>/coverage`.
/// Files are self-checking (magic, key, cell count, SHA-256), so a damaged or foreign file is a
/// plain cache miss. Callers serialize writers.
#[derive(Clone)]
pub struct CoverageCache {
    cache_dir: PathBuf,
}

/// The cell size of the grid one node's coverage was computed on.
///
/// A newtype rather than a bare `f64` so the *run's* cell size — which is
/// chosen from the whole selection's footprint and moves whenever the
/// selection does — cannot reach the cache key by mistake. It once did: every
/// node was computed and cached at the run's cell size, so selecting or
/// deselecting a single node changed the key of every other node, every cached
/// grid missed, and coverage that was already drawn on the map was thrown away
/// and recalculated. The only way to obtain this value is
/// `node_grid_resolution_m`, which is a pure function of
/// one node's own inputs.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct NodeGridResolution(f64);

impl NodeGridResolution {
    /// Mints a resolution for the cache key. Call this only from
    /// `node_grid_resolution_m`; anything else that
    /// wants a cell size wants [`Self::meters`] on a value that function
    /// returned, or the run's own resolution, which is not cacheable.
    pub(crate) fn from_node_grid(res_m: f64) -> Self {
        Self(res_m)
    }

    pub fn meters(self) -> f64 {
        self.0
    }
}

/// Semantic inputs only. Runtime load counters and rendering settings are excluded.
pub struct CoverageCacheInputs<'a> {
    pub node: &'a ResolvedNodeProfile,
    pub test_node: &'a ResolvedNodeProfile,
    pub freq_mhz: f64,
    pub range_m: f64,
    pub res_m: NodeGridResolution,
    pub angular_res_deg: f64,
    pub algo: CoverageAlgorithm,
    pub mode: CoverageMode,
    pub lcc: &'a LandCoverConfig,
    pub data_fingerprint: CoverageKey,
    pub surface_revision: u64,
    pub propagation_model: crate::engine::propagation::PropagationModel,
    pub p1812_time_percent: f64,
    pub itm_dsm: &'a crate::engine::propagation::ItmDsmSettings,
    pub itm: &'a crate::engine::propagation::ItmSettings,
    pub p1812_complete: Option<&'a crate::engine::p1812_complete::P1812Settings>,
    /// Ambient noise configuration (traffic seeds, receiver desense, population blending).
    /// Used when calculating receiver noise floors and required link margin.
    pub ambient_noise: &'a crate::engine::ambient_noise::AmbientNoiseConfig,
}

/// Value's object keys are sorted, including nested HashMaps such as clutter heights.
/// Never hash Rust's native Hash encoding: its widths and algorithm are not a disk format.
pub(crate) fn stable_digest(value: &impl Serialize) -> CoverageKey {
    let mut value = serde_json::to_value(value).expect("cache inputs are JSON values");
    value.sort_all_objects();
    Sha256::digest(serde_json::to_vec(&value).expect("JSON value serializes")).into()
}

fn radio(node: &ResolvedNodeProfile) -> serde_json::Value {
    let mut key = serde_json::json!({
        "tx": node.tx_power_dbm.to_bits(), "rx": node.rx_sensitivity_dbm.to_bits(),
        "gain": node.antenna_gain_dbi.to_bits(), "height": node.antenna_height_agl.to_bits(),
        "reference": node.antenna_height_reference, "loss": node.system_loss_db.to_bits(),
        "directional": node.antenna_directional, "azimuth": node.antenna_azimuth_deg.to_bits(),
        "front_back": node.antenna_front_to_back_db.to_bits(),
        "elevation": node.antenna_elevation_deg.to_bits(),
        "vertical_response": node.antenna_vertical_response,
        "measured_pattern": node.antenna_pattern,
    });
    // Keep all pre-calibration cache keys valid for unmodified networks.
    if let Some(offset) = node.calibration {
        key["tx_calibration"] = offset.value().to_bits().into();
    }
    key
}

impl CoverageCache {
    /// No scanning or directory creation at startup on the UI thread.
    pub fn new(cache_root: &Path) -> Self {
        Self {
            cache_dir: cache_root.join("coverage"),
        }
    }

    /// Stable key for a node's grid. Anything that can change a cell value must be hashed here;
    /// anything that cannot (rendering, run-level cell size) must not be, or valid grids miss.
    pub fn compute_hash(i: &CoverageCacheInputs<'_>) -> CoverageKey {
        let mut inputs = serde_json::json!({
            "version": CALCULATION_VERSION,
            // GPU is used only for uncached previews; completed grids always use CPU.
            "backend": "cpu",
            "node": radio(i.node), "test_node": radio(i.test_node),
            "lat": i.node.lat.to_bits(), "lon": i.node.lon.to_bits(),
            "frequency": i.freq_mhz.to_bits(), "range": i.range_m.to_bits(),
            "grid": i.res_m.meters().to_bits(), "angular": i.angular_res_deg.to_bits(),
            "algorithm": i.algo, "mode": i.mode, "landcover": i.lcc,
            "data": i.data_fingerprint, "surface": i.surface_revision,
            "model": i.propagation_model, "time_percent": i.p1812_time_percent.to_bits(),
            "dsm": i.itm_dsm,
            "itm": i.itm,
            "dsm_algorithm": crate::engine::itm_dsm::ALGORITHM_VERSION,
            "composition": crate::engine::itm_dsm::COMPOSITION_VERSION,
            "ambient_noise": i.ambient_noise,
        });
        if let Some(settings) = i.p1812_complete {
            inputs["p1812_complete"] =
                serde_json::to_value(settings).expect("validated propagation settings serialize");
        }
        if i.ambient_noise.atmospheric.is_some() {
            // Legacy absent-component keys stay byte-for-byte unchanged. These
            // receiver fields become semantic inputs only for the opt-in floor.
            let receiver_noise = |node: &ResolvedNodeProfile| {
                serde_json::json!({
                    "figure_db": node.receiver_noise_figure_db.to_bits(),
                    "bandwidth_hz": node.noise_equivalent_bandwidth_hz.to_bits(),
                    "equipment": node.equipment_configuration_id,
                    "selection": node.noise_floor_mode,
                    "measurements": node.measured_noise_floors,
                })
            };
            inputs["receiver_noise_semantics"] = serde_json::json!({
                "revision": "actual-receiver-atmospheric-v1",
                "node": receiver_noise(i.node),
                "test_node": receiver_noise(i.test_node),
            });
        }
        stable_digest(&inputs)
    }

    fn path(&self, key: CoverageKey) -> PathBuf {
        let name: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        self.cache_dir.join(format!("{name}.rcov"))
    }

    #[cfg(test)]
    pub fn has_cache(&self, key: CoverageKey) -> bool {
        self.path(key).is_file()
    }

    #[cfg(test)]
    pub fn remove_cache(&self, key: CoverageKey) -> bool {
        fs::remove_file(self.path(key)).is_ok()
    }

    /// Checks only the fixed header of a cached grid without decompressing or hashing
    /// the payload, and without updating access time. Used during preflight to identify
    /// candidate cache hits before parallel reading and full validation.
    pub fn probe_cache_header(&self, key: CoverageKey) -> Option<usize> {
        let path = self.path(key);
        let mut file = fs::File::open(path).ok()?;
        let mut header = [0u8; HEADER_BYTES];
        file.read_exact(&mut header).ok()?;
        if &header[..8] != MAGIC || header[8..40] != key {
            return None;
        }
        let count = usize::try_from(u64::from_le_bytes(header[40..48].try_into().ok()?)).ok()?;
        (count <= MAX_CELLS).then_some(count)
    }

    /// Reads and fully validates a grid; `None` for a missing, truncated, mismatched, or
    /// corrupt file. Blocking disk I/O: worker threads only. Refreshes the file's access time.
    pub fn read_cache(&self, key: CoverageKey) -> Option<Vec<f32>> {
        let path = self.path(key);
        let file = fs::File::open(&path).ok()?;
        // Bound both the compressed read and expansion, including a forged cell count.
        let mut bytes = Vec::new();
        file.take((HEADER_BYTES + MAX_CELLS * 5 + 1) as u64)
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() < HEADER_BYTES
            || bytes.len() > HEADER_BYTES + MAX_CELLS * 5
            || &bytes[..8] != MAGIC
            || bytes[8..40] != key
        {
            return None;
        }
        let count = usize::try_from(u64::from_le_bytes(bytes[40..48].try_into().ok()?)).ok()?;
        if count > MAX_CELLS {
            return None;
        }
        let decoder = zstd::stream::read::Decoder::new(&bytes[HEADER_BYTES..]).ok()?;
        let mut raw = Vec::new();
        decoder
            .take((count * 4 + 1) as u64)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() != count * 4 || Sha256::digest(&raw)[..] != bytes[48..80] {
            return None;
        }
        let values: Vec<_> = raw
            .as_chunks::<4>()
            .0
            .iter()
            .map(|v| f32::from_le_bytes([v[0], v[1], v[2], v[3]]))
            .collect();
        // Negative infinity is the deliberate no-coverage sentinel. NaN, +inf, and f32::MAX (the
        // "terrain unavailable" marker) are never valid stored values.
        if values
            .iter()
            .any(|v| v.is_nan() || *v == f32::INFINITY || *v == f32::MAX)
        {
            return None;
        }
        crate::engine::disk_cache::touch(&path);
        Some(values)
    }

    /// Worker-only read followed by fresh caller-owned input/source validation.
    pub fn read_cache_if_current(
        &self,
        key: CoverageKey,
        is_current: impl Fn() -> bool,
    ) -> Option<Vec<f32>> {
        let values = self.read_cache(key);
        if is_current() { values } else { None }
    }

    #[cfg(test)]
    pub fn write_cache(&self, key: CoverageKey, values: &[f32]) {
        self.write_cache_if_current(key, values, || true);
    }

    /// Writes a grid unless `is_current` goes false, and silently skips grids holding the
    /// unavailable-terrain marker so they are retried later. Writes a temp file then renames, so
    /// readers never see a partial file. Failures are logged, not returned. Worker threads only.
    pub fn write_cache_if_current(
        &self,
        key: CoverageKey,
        values: &[f32],
        is_current: impl Fn() -> bool,
    ) {
        if !is_current()
            || values.len() > MAX_CELLS
            || values
                .iter()
                .any(|v| v.is_nan() || *v == f32::INFINITY || *v == f32::MAX)
        {
            return;
        }
        let path = self.path(key);
        // The manager serializes writers; temporary files are never eviction candidates.
        let temporary = path.with_extension("rcov.tmp");
        let write = || -> std::io::Result<()> {
            fs::create_dir_all(&self.cache_dir)?;
            let raw: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
            let compressed = zstd::stream::encode_all(raw.as_slice(), 3)?;
            let mut file = fs::File::create(&temporary)?;
            file.write_all(MAGIC)?;
            file.write_all(&key)?;
            file.write_all(&(values.len() as u64).to_le_bytes())?;
            file.write_all(&Sha256::digest(&raw))?;
            file.write_all(&compressed)?;
            file.sync_all()?;
            drop(file);
            if !is_current() {
                return Ok(());
            }
            // Windows cannot rename over a destination. A gap is a harmless cache miss.
            let _mutation = crate::engine::disk_cache::mutation_guard(&path);
            if path.exists() {
                fs::remove_file(&path)?;
                crate::engine::disk_cache::note_file_removed(&path);
            }
            fs::rename(&temporary, &path)?;
            crate::engine::disk_cache::touch(&path);
            crate::engine::disk_cache::note_file_written(
                &path,
                (HEADER_BYTES + compressed.len()) as u64,
            );
            Ok(())
        };
        if let Err(error) = write() {
            eprintln!("[Coverage cache] Could not save grid: {error}");
        }
        let _ = fs::remove_file(temporary);
    }
}

/// Persistent file identity, independent of access time and decoded-tile residency.
/// Providers publish replacement files by rename. Length + nanosecond modification
/// time identify that publication; cache compaction conservatively invalidates it.
#[derive(Clone, Serialize)]
struct FileRevision {
    name: String,
    bytes: u64,
    modified_ns: u128,
}

fn revision(path: &Path, root: &Path) -> Option<FileRevision> {
    #[cfg(test)]
    inventory_tests::record_stat();
    let metadata = fs::metadata(path).ok()?;
    Some(FileRevision {
        name: path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/"),
        bytes: metadata.len(),
        modified_ns: metadata
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    })
}

/// Closed-interval overlap, so tiles that merely touch the bounds still count.
fn intersects(a: RasterBounds, b: RasterBounds) -> bool {
    a.west <= b.east && a.east >= b.west && a.south <= b.north && a.north >= b.south
}

/// Metadata-only validation of the node's surrounding data. Presence is part of
/// identity, so a new higher-priority tile invalidates an earlier fallback result.
/// All sources are included conservatively, even if currently disabled.
pub fn data_fingerprint(
    terrain: &crate::engine::terrain::TerrainManager,
    landcover: &crate::engine::landcover::LandCoverManager,
    node: &ResolvedNodeProfile,
    range_m: f64,
    is_current: impl Fn() -> bool,
) -> Option<CoverageKey> {
    let config = terrain.config();
    let bounds = fingerprint_bounds(node, range_m);
    fingerprint_files(
        terrain.cache_dir(),
        landcover.cache_dir(),
        &config,
        bounds,
        is_current,
    )
}

/// Box around the node's range plus a 0.02 degree margin (about 110 km per degree of latitude).
/// A box crossing the antimeridian widens to all longitudes, which over-includes files but
/// never misses one.
fn fingerprint_bounds(node: &ResolvedNodeProfile, range_m: f64) -> RasterBounds {
    let dlat = range_m / 110_000.0 + 0.02;
    let dlon = dlat / node.lat.to_radians().cos().abs().max(0.001);
    RasterBounds {
        south: (node.lat - dlat).max(-90.0),
        north: (node.lat + dlat).min(90.0),
        west: if node.lon - dlon < -180.0 || node.lon + dlon > 180.0 {
            -180.0
        } else {
            node.lon - dlon
        },
        east: if node.lon - dlon < -180.0 || node.lon + dlon > 180.0 {
            180.0
        } else {
            node.lon + dlon
        },
    }
}

/// Batch form of `data_fingerprint`, one entry per node in order. `None` entries mean the
/// inventory was unreadable or `is_current` went false.
pub fn data_fingerprints(
    terrain: &crate::engine::terrain::TerrainManager,
    landcover: &crate::engine::landcover::LandCoverManager,
    nodes: &[ResolvedNodeProfile],
    range_for: impl Fn(&ResolvedNodeProfile) -> f64,
    is_current: impl Fn() -> bool,
) -> Vec<Option<CoverageKey>> {
    let bounds: Vec<_> = nodes
        .iter()
        .map(|node| fingerprint_bounds(node, range_for(node)))
        .collect();
    fingerprint_batch_files(
        terrain.cache_dir(),
        landcover.cache_dir(),
        &terrain.config(),
        &bounds,
        is_current,
    )
}

fn fingerprint_files(
    terrain_root: &Path,
    landcover_root: &Path,
    config: &crate::engine::terrain::TerrainManagerConfig,
    bounds: RasterBounds,
    is_current: impl Fn() -> bool,
) -> Option<CoverageKey> {
    let mut terrain_files = Vec::new();
    for (directory, source) in crate::engine::terrain::inventory::coverage_sources() {
        let root = terrain_root.join(directory);
        for entry in inventory_read_dir(&root).ok()? {
            if !is_current() {
                return None;
            }
            let entry = entry.ok()?;
            let name = entry.file_name();
            if let Some(tile_bounds) =
                crate::engine::terrain::inventory::bounds_from_cache_file_name(
                    source,
                    name.to_str()?,
                )
                && intersects(bounds, tile_bounds)
            {
                terrain_files.push(revision(&entry.path(), terrain_root)?);
            }
        }
    }
    let mut cover_files = Vec::new();
    for entry in inventory_read_dir(landcover_root).ok()? {
        if !is_current() {
            return None;
        }
        let entry = entry.ok()?;
        let name = entry.file_name();
        if let Some(id) = name.to_str()?.strip_suffix(".tif")
            && let Some((lat, lon)) = crate::engine::landcover::LandCoverManager::parse_tile_id(id)
            && intersects(
                bounds,
                RasterBounds {
                    south: lat as f64,
                    north: lat as f64 + 1.0,
                    west: lon as f64,
                    east: lon as f64 + 1.0,
                },
            )
        {
            cover_files.push(revision(&entry.path(), landcover_root)?);
        }
    }
    terrain_files.sort_by(|a, b| a.name.cmp(&b.name));
    cover_files.sort_by(|a, b| a.name.cmp(&b.name));
    Some(fingerprint_digest(config, terrain_files, cover_files))
}

/// Hashes the matching files together with the terrain settings that change which source wins
/// or how heights are shifted.
fn fingerprint_digest(
    config: &crate::engine::terrain::TerrainManagerConfig,
    terrain_files: Vec<FileRevision>,
    cover_files: Vec<FileRevision>,
) -> CoverageKey {
    stable_digest(&serde_json::json!({
        "terrain": terrain_files, "landcover": cover_files,
        "local_dem_sources": config.local_dem_sources, "local_dem_first": config.local_dem_first,
        "sources": [config.enable_3dep, config.enable_3dep_s3_mirror, config.enable_gedtm30, config.enable_glo30, config.enable_legacy_skadi_fallback],
        "resolution": config.three_dep_target_resolution_m.to_bits(),
        "offsets": [config.three_dep_vertical_offset_m.to_bits(), config.gedtm30_vertical_offset_m.to_bits(), config.glo30_vertical_offset_m.to_bits()],
        "ocean": config.assume_missing_glo30_tiles_are_ocean,
        "fallback": config.fallback_elevation_m.to_bits(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn scratch(label: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("ridgecast-coverage-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        root
    }
    #[test]
    fn restart_preserves_exact_values_and_rejects_corruption() {
        let root = scratch("restart");
        let cache = CoverageCache::new(&root);
        let values = [0.00001234, -17.12345, f32::NEG_INFINITY, -0.0];
        cache.write_cache([1; 32], &values);
        let restarted = CoverageCache::new(&root);
        let loaded = restarted.read_cache([1; 32]).unwrap();
        assert_eq!(
            loaded.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            values.iter().map(|v| v.to_bits()).collect::<Vec<_>>()
        );
        let path = cache.path([1; 32]);
        let mut bytes = fs::read(&path).unwrap();
        bytes[48] ^= 1;
        fs::write(&path, &bytes).unwrap();
        assert!(restarted.read_cache([1; 32]).is_none());
        bytes[40..48].copy_from_slice(&u64::MAX.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert!(restarted.read_cache([1; 32]).is_none());
        fs::write(&path, b"old or truncated").unwrap();
        assert!(restarted.read_cache([1; 32]).is_none());
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn removal_does_not_affect_other_grids() {
        let root = scratch("remove");
        let cache = CoverageCache::new(&root);
        cache.write_cache([1; 32], &[1.0]);
        cache.write_cache([2; 32], &[2.0]);
        assert!(cache.remove_cache([1; 32]));
        assert!(!cache.has_cache([1; 32]));
        assert_eq!(cache.read_cache([2; 32]), Some(vec![2.0]));
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn incomplete_offline_grid_is_not_persisted() {
        let root = scratch("offline-missing");
        let cache = CoverageCache::new(&root);
        cache.write_cache([3; 32], &[12.0, f32::MAX]);
        assert!(!cache.has_cache([3; 32]));
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn cancellation_before_publication_preserves_the_previous_entry() {
        let root = scratch("cancel");
        let cache = CoverageCache::new(&root);
        cache.write_cache([1; 32], &[1.0]);
        let calls = std::cell::Cell::new(0);
        cache.write_cache_if_current([1; 32], &[2.0], || {
            calls.set(calls.get() + 1);
            calls.get() == 1
        });
        assert_eq!(cache.read_cache([1; 32]), Some(vec![1.0]));
        assert!(!cache.path([1; 32]).with_extension("rcov.tmp").exists());
        let _ = fs::remove_dir_all(root);
    }
    #[test]
    fn unordered_clutter_maps_have_stable_identity() {
        let a = LandCoverConfig::default();
        let mut b = a.clone();
        b.clutter_heights.clear();
        let mut entries: Vec<_> = a.clutter_heights.iter().collect();
        entries.sort_by_key(|&(key, _)| key);
        for (&key, &value) in entries.into_iter().rev() {
            b.clutter_heights.insert(key, value);
        }
        assert_eq!(stable_digest(&a), stable_digest(&b));
        b.clutter_heights.insert(11, 123.0);
        assert_ne!(stable_digest(&a), stable_digest(&b));
    }

    #[test]
    fn calibrated_profile_changes_cache_identity_but_preserves_physical_power() {
        use crate::graph::models::{NodeProfile, SystemProfile};
        let node = NodeProfile::default();
        let mut system = SystemProfile::default();
        let base = node.resolve(Some(&system));
        system.calibration = Some(4.5.try_into().unwrap());
        let adjusted = node.resolve(Some(&system));
        assert_eq!(adjusted.eirp(), base.eirp());
        assert_eq!(adjusted.prediction_dbm(), base.prediction_dbm() + 4.5);
        assert_ne!(super::radio(&adjusted), super::radio(&base));
        let mut json = serde_json::to_value(&system).unwrap();
        assert_eq!(
            serde_json::from_value::<SystemProfile>(json.clone()).unwrap(),
            system
        );
        json["calibration"] = 61.into();
        assert!(serde_json::from_value::<SystemProfile>(json).is_err());
    }

    #[test]
    fn keys_follow_radio_and_model_inputs_but_not_node_identity() {
        let mut node = crate::graph::models::NodeProfile::default().resolve(None);
        let test = node.clone();
        let lcc = LandCoverConfig::default();
        let propagation = crate::engine::propagation::PropagationSettings::default();
        let ambient_noise = crate::engine::ambient_noise::AmbientNoiseConfig::default();
        let key = |node: &ResolvedNodeProfile,
                   mode,
                   fingerprint,
                   model,
                   noise: &crate::engine::ambient_noise::AmbientNoiseConfig| {
            CoverageCache::compute_hash(&CoverageCacheInputs {
                node,
                test_node: &test,
                freq_mhz: 910.525,
                range_m: 5000.0,
                res_m: NodeGridResolution::from_node_grid(50.0),
                angular_res_deg: 1.0,
                algo: CoverageAlgorithm::VertexGrid,
                mode,
                lcc: &lcc,
                data_fingerprint: fingerprint,
                surface_revision: 0,
                propagation_model: model,
                p1812_time_percent: 50.0,
                itm_dsm: &propagation.itm_dsm,
                itm: &propagation.itm,
                p1812_complete: propagation.p1812_complete.as_ref(),
                ambient_noise: noise,
            })
        };
        let tx = CoverageMode::TxCoverage;
        let cpu_model = crate::engine::propagation::PropagationModel::ItmLongleyRice;
        let original = key(&node, tx, [0; 32], cpu_model, &ambient_noise);
        let mut measured = node.clone();
        let pattern = crate::graph::antenna_pattern::parse_pattern_csv(
            b"cut,angle_deg,relative_gain_db\nazimuth,0,0\nazimuth,90,-4\nazimuth,180,-20",
            "sector",
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
        measured.antenna_pattern = Some(pattern.into());
        let first_cut = key(&measured, tx, [0; 32], cpu_model, &ambient_noise);
        assert_ne!(original, first_cut);
        std::sync::Arc::make_mut(measured.antenna_pattern.as_mut().unwrap()).azimuth[1]
            .relative_gain_db = -7.;
        assert_ne!(
            first_cut,
            key(&measured, tx, [0; 32], cpu_model, &ambient_noise)
        );
        node.id = 999;
        node.name = "A renamed node in another project".into();
        assert_eq!(original, key(&node, tx, [0; 32], cpu_model, &ambient_noise));
        node.antenna_height_agl += 1.0;
        assert_ne!(original, key(&node, tx, [0; 32], cpu_model, &ambient_noise));
        node.antenna_height_agl -= 1.0;
        assert_ne!(
            original,
            key(
                &node,
                CoverageMode::RxCoverage,
                [0; 32],
                cpu_model,
                &ambient_noise
            )
        );
        assert_ne!(original, key(&node, tx, [1; 32], cpu_model, &ambient_noise));
        assert_ne!(
            original,
            key(
                &node,
                tx,
                [0; 32],
                crate::engine::propagation::PropagationModel::ItuRP1812,
                &ambient_noise
            )
        );
        let mut modified_noise = ambient_noise.clone();
        modified_noise.adjacent_band_desense_db = 0.0;
        assert_ne!(
            original,
            key(&node, tx, [0; 32], cpu_model, &modified_noise)
        );
    }

    #[test]
    fn data_identity_survives_restart_and_tracks_local_changes() {
        let root = scratch("data");
        let terrain_root = root.join("terrain");
        let landcover_root = root.join("landcover");
        for (directory, _) in crate::engine::terrain::inventory::coverage_sources() {
            fs::create_dir_all(terrain_root.join(directory)).unwrap();
        }
        fs::create_dir_all(&landcover_root).unwrap();
        // Exercise the filesystem identity directly. Constructing TerrainManager
        // also configures the process-wide download gate, which contaminates
        // unrelated tests even though this test never downloads anything.
        let fingerprint = || {
            fingerprint_files(
                &terrain_root,
                &landcover_root,
                &crate::engine::terrain::TerrainManagerConfig::default(),
                RasterBounds {
                    west: -122.6,
                    east: -122.4,
                    south: 47.4,
                    north: 47.6,
                },
                || true,
            )
            .unwrap()
        };
        let empty = fingerprint();
        // Opaque test bytes deliberately cannot decode as terrain: validation must only stat files.
        let tile = root.join("terrain/3dep13/USGS_13_n48w123.tif");
        fs::write(&tile, b"published tile").unwrap();
        fs::File::options()
            .write(true)
            .open(&tile)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
            .unwrap();
        let populated = fingerprint();
        assert_ne!(empty, populated);
        assert_eq!(populated, fingerprint());
        for _ in 0..2 {
            assert_eq!(crate::engine::terrain::blob::compact(&tile).unwrap(), 0);
            assert_eq!(populated, fingerprint(), "unchanged tile was republished");
        }
        crate::engine::disk_cache::touch(&tile);
        assert_eq!(populated, fingerprint());
        fs::write(
            root.join("terrain/3dep13/USGS_13_n20w100.tif"),
            b"unrelated",
        )
        .unwrap();
        assert_eq!(populated, fingerprint());
        fs::write(&tile, b"replacement tile with changed data").unwrap();
        assert_ne!(populated, fingerprint());
        fs::remove_file(&tile).unwrap();
        assert_eq!(empty, fingerprint());
        fs::write(root.join("landcover/nlcd_n47_w123.tif"), b"new land cover").unwrap();
        assert_ne!(empty, fingerprint());
        fs::remove_file(root.join("landcover/nlcd_n47_w123.tif")).unwrap();
        assert_eq!(empty, fingerprint());
        fs::write(
            root.join("landcover/worldcover_n47_w123.tif"),
            b"automatic worldcover",
        )
        .unwrap();
        assert_ne!(empty, fingerprint());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn probe_cache_header_validates_magic_key_and_bounds_without_touching_payload() {
        let root = scratch("probe-header");
        let cache = CoverageCache::new(&root);
        let key = [7u8; 32];
        assert!(cache.probe_cache_header(key).is_none());

        cache.write_cache(key, &[1.0, 2.0, -3.5]);
        assert_eq!(cache.probe_cache_header(key), Some(3));
        assert!(cache.probe_cache_header([8u8; 32]).is_none());

        let path = cache.path(key);
        let mut bytes = fs::read(&path).unwrap();
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        fs::write(&path, &bad_magic).unwrap();
        assert!(cache.probe_cache_header(key).is_none());

        let mut bad_count = bytes.clone();
        bad_count[40..48].copy_from_slice(&((MAX_CELLS as u64) + 1).to_le_bytes());
        fs::write(&path, &bad_count).unwrap();
        assert!(cache.probe_cache_header(key).is_none());

        bytes.truncate(HEADER_BYTES - 1);
        fs::write(&path, &bytes).unwrap();
        assert!(cache.probe_cache_header(key).is_none());

        let _ = fs::remove_dir_all(root);
    }
}

#[cfg(test)]
mod inventory_oracle;
#[cfg(test)]
mod inventory_tests;
/// Single entry point for directory walks during fingerprinting, so tests can count them.
fn inventory_read_dir(path: &Path) -> std::io::Result<fs::ReadDir> {
    #[cfg(test)]
    inventory_tests::record_walk();
    fs::read_dir(path)
}
use inventory::fingerprint_batch_files;
mod inventory;
