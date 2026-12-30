//! Worker-only persistent completed network link results.

use crate::graph::models::{DirectedLink, NodeId, ResolvedNodeProfile};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

/// SHA-256 digest identifying one set of link inputs.
pub type LinkKey = [u8; 32];
// File layout: MAGIC, key (32), link count (u64 LE), raw payload length (u64 LE), SHA-256 of the
// raw payload (32), then the zstd-compressed JSON `Payload`. See `HEADER_BYTES`.
const MAGIC: &[u8; 8] = b"RCLNK001";
/// Bump for changes to pruning, sampling, propagation, or link-budget semantics.
// Min-pooled mid-path mountain-wall screening, O(1) floor index, and latitude-band pre-filtering.
const CALCULATION_VERSION: u32 = 8;
pub(crate) const MAX_LINKS: usize = 100_000;
/// Cap on the uncompressed payload; also bounds decompression of an untrusted file.
const MAX_PAYLOAD: usize = 32 * 1024 * 1024;
const HEADER_BYTES: usize = 8 + 32 + 8 + 8 + 32;
/// Makes temporary file names unique within the process.
static WRITE_SEQUENCE: AtomicU64 = AtomicU64::new(0);
/// Striped locks serializing publication of the same key within the process.
static WRITERS: LazyLock<[Mutex<()>; 32]> =
    LazyLock::new(|| std::array::from_fn(|_| Mutex::new(())));

/// Disk cache of completed network link results, one file per `LinkKey`. Worker threads only:
/// reads and writes block on disk.
pub struct LinkCache {
    directory: PathBuf,
}

/// Everything that determines a network's link results; hashed by [`LinkCache::key`].
pub struct LinkCacheInputs<'a> {
    pub nodes: &'a [ResolvedNodeProfile],
    pub target: Option<NodeId>,
    pub frequency_mhz: f64,
    pub cutoff_db: f64,
    pub ambient_noise: &'a crate::engine::ambient_noise::AmbientNoiseConfig,
    pub propagation: &'a crate::engine::propagation::PropagationSettings,
    pub land_cover: &'a crate::engine::landcover::LandCoverConfig,
    /// Fingerprint of the terrain/land-cover/LiDAR inventory, from `source_fingerprint`.
    pub data: LinkKey,
}

/// Links as stored, with the LiDAR status text shown with them.
pub struct CachedLinks {
    pub links: Vec<DirectedLink>,
    pub lidar_summary: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct StoredLink {
    source: NodeId,
    target: NodeId,
    // The f64 results are stored as raw bits so a cache hit is bit-identical to a recalculation.
    loss: u64,
    snr: u64,
    rsl: u64,
    provenance: crate::engine::propagation::PredictionProvenance,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    links: Vec<StoredLink>,
    lidar_summary: Option<String>,
}

impl LinkCache {
    pub fn new(root: &Path) -> Self {
        Self {
            directory: root.join("links"),
        }
    }

    /// Metadata and immutable imported-raster identities; no provider requests.
    /// Whole-network results conservatively depend on the entire local inventory.
    ///
    /// Returns `None` when a stable fingerprint cannot be taken: `current()` went false
    /// (canceled), terrain configuration changed mid-scan (odd revision means an update is in
    /// flight), an import is unreadable, or the LiDAR cache root is not this cache's sibling.
    /// Callers then skip the cache. Blocks on disk; worker threads only.
    pub fn source_fingerprint(
        &self,
        terrain: &crate::engine::terrain::TerrainManager,
        cover: &crate::engine::landcover::LandCoverManager,
        propagation: &crate::engine::propagation::PropagationSettings,
        nodes: &[ResolvedNodeProfile],
        current: impl Fn() -> bool,
    ) -> Option<LinkKey> {
        // The optional modeled pair can be temporarily missing even when
        // terrain and land-cover inventories are unchanged. Retry it on every
        // solve until its completeness is represented in cache identity.
        if propagation.model == crate::engine::propagation::PropagationModel::ItmLongleyRice
            && propagation.itm_dsm.coarse_global_obstruction
        {
            return None;
        }
        let revision = terrain.configuration_revision();
        if !revision.is_multiple_of(2) || !current() {
            return None;
        }
        // Global earth circumference (40,000 km) ensures data_fingerprint bounds
        // encompass all possible link path endpoints without regional cutoff.
        let data = crate::engine::coverage_cache::data_fingerprint(
            terrain,
            cover,
            nodes.first()?,
            40_000_000.0,
            &current,
        )?;
        let config = terrain.config();
        let mut imports = Vec::new();
        for source in config
            .local_dem_sources
            .iter()
            .filter(|source| source.enabled)
        {
            imports.push(terrain.local_source_store().snapshot(source)?.digest);
        }
        for pair in propagation
            .itm_dsm
            .local_surfaces
            .iter()
            .filter(|pair| pair.enabled)
        {
            let store = &crate::engine::local_raster::SURFACE_RASTERS;
            imports.push(store.snapshot(pair.derived.as_ref()?)?.digest);
            imports.push(store.snapshot(&pair.dtm)?.digest);
        }
        let local_cover = cover.registered_source_fingerprint()?;
        let lidar_root = self.directory.parent()?.join("lidar");
        if propagation.itm_dsm.enabled()
            && crate::engine::lidar::cache::root().as_deref() != Some(lidar_root.as_path())
        {
            return None;
        }
        let lidar = if propagation.itm_dsm.enabled() {
            metadata_inventory(&lidar_root, &current)?
        } else {
            [0; 32]
        };
        if revision != terrain.configuration_revision() || !current() {
            return None;
        }
        Some(crate::engine::coverage_cache::stable_digest(
            &serde_json::json!({
                "data": data, "imports": imports, "local_cover": local_cover, "lidar": lidar,
            }),
        ))
    }

    /// Digest of `inputs`. Order of nodes is irrelevant, as are display-only and coverage-only
    /// node fields (name, coverage range/resolution, antenna target id), which cannot change
    /// link results. Floats are hashed by bit pattern. Bump `CALCULATION_VERSION` when the
    /// calculation changes without any input changing.
    pub fn key(inputs: &LinkCacheInputs<'_>) -> LinkKey {
        let mut nodes: Vec<_> = inputs.nodes.iter().collect();
        nodes.sort_by_key(|node| node.id);
        let nodes: Vec<_> = nodes
            .into_iter()
            .map(|node| {
                let mut value = serde_json::to_value(node).expect("resolved nodes serialize");
                let object = value.as_object_mut().expect("node is an object");
                for field in [
                    "name",
                    "coverage_range_m",
                    "coverage_resolution_m",
                    "coverage_angular_resolution_deg",
                    "antenna_azimuth_target_id",
                ] {
                    object.remove(field);
                }
                value
            })
            .collect();
        crate::engine::coverage_cache::stable_digest(&serde_json::json!({
            "version": CALCULATION_VERSION,
            "nodes": nodes, "target": inputs.target,
            "frequency": inputs.frequency_mhz.to_bits(), "cutoff": inputs.cutoff_db.to_bits(),
            "noise": inputs.ambient_noise, "propagation": inputs.propagation,
            "land_cover": inputs.land_cover, "data": inputs.data,
            "surface_algorithm": crate::engine::itm_dsm::ALGORITHM_VERSION,
            "surface_composition": crate::engine::itm_dsm::COMPOSITION_VERSION,
        }))
    }

    /// Identity of a whole network's link inputs, without the local data
    /// inventory. Saved beside a network's links so reopening it can reuse
    /// them even after unrelated downloads; Analysis → Recalculate refreshes
    /// links against newly downloaded data.
    pub fn network_inputs(inputs: &LinkCacheInputs<'_>) -> String {
        Self::key(&LinkCacheInputs {
            target: None,
            data: [0; 32],
            ..*inputs
        })
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
    }

    fn path(&self, key: LinkKey) -> PathBuf {
        let name: String = key.iter().map(|byte| format!("{byte:02x}")).collect();
        self.directory.join(format!("{name}.rlinks"))
    }

    /// Loads the entry for `key`, or `None` on a miss. Any damaged, oversized, mismatched, or
    /// non-finite entry is also a miss, never an error: the file is untrusted input.
    pub fn read(&self, key: LinkKey) -> Option<CachedLinks> {
        let path = self.path(key);
        let file = fs::File::open(&path).ok()?;
        let mut header = [0; HEADER_BYTES];
        let mut file = file;
        file.read_exact(&mut header).ok()?;
        if &header[..8] != MAGIC || header[8..40] != key {
            return None;
        }
        let count = usize::try_from(u64::from_le_bytes(header[40..48].try_into().ok()?)).ok()?;
        let length = usize::try_from(u64::from_le_bytes(header[48..56].try_into().ok()?)).ok()?;
        if count > MAX_LINKS || length > MAX_PAYLOAD {
            return None;
        }
        // Read one byte past the cap so an oversized file is detected rather than truncated.
        let mut compressed = Vec::new();
        file.take((MAX_PAYLOAD + 65_537) as u64)
            .read_to_end(&mut compressed)
            .ok()?;
        if compressed.len() > MAX_PAYLOAD + 65_536 {
            return None;
        }
        let mut decoder = zstd::stream::read::Decoder::new(compressed.as_slice()).ok()?;
        decoder.window_log_max(25).ok()?;
        let mut raw = Vec::new();
        decoder
            .take((length + 1) as u64)
            .read_to_end(&mut raw)
            .ok()?;
        if raw.len() != length || Sha256::digest(&raw)[..] != header[56..88] {
            return None;
        }
        let payload: Payload = serde_json::from_slice(&raw).ok()?;
        if payload.links.len() != count {
            return None;
        }
        let links = payload
            .links
            .into_iter()
            .map(|link| {
                let link = DirectedLink {
                    source_id: link.source,
                    target_id: link.target,
                    path_loss_db: f64::from_bits(link.loss),
                    snr_db: f64::from_bits(link.snr),
                    rsl_dbm: f64::from_bits(link.rsl),
                    provenance: link.provenance,
                    receiver_noise: None, // The worker supplies its fresh receiver explanation.
                };
                valid_link(&link).then_some(link)
            })
            .collect::<Option<Vec<_>>>()?;
        crate::engine::disk_cache::touch(&path);
        Some(CachedLinks {
            links,
            lidar_summary: payload.lidar_summary,
        })
    }

    /// Best effort: failures leave calculation results usable and old entries intact.
    ///
    /// `current` is rechecked between each expensive step so a canceled or superseded
    /// calculation never publishes. Writes to a unique temporary file and renames it into place.
    pub fn write_if_current(
        &self,
        key: LinkKey,
        results: &CachedLinks,
        current: impl Fn() -> bool,
    ) {
        if !current() || results.links.len() > MAX_LINKS || !results.links.iter().all(valid_link) {
            return;
        }
        let _writer = WRITERS[key[0] as usize % WRITERS.len()]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let path = self.path(key);
        let sequence = WRITE_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let temporary =
            path.with_extension(format!("rlinks.{}.{sequence}.tmp", std::process::id()));
        let publish = || -> std::io::Result<()> {
            let payload = Payload {
                links: results
                    .links
                    .iter()
                    .map(|link| StoredLink {
                        source: link.source_id,
                        target: link.target_id,
                        loss: link.path_loss_db.to_bits(),
                        snr: link.snr_db.to_bits(),
                        rsl: link.rsl_dbm.to_bits(),
                        provenance: link.provenance.clone(),
                    })
                    .collect(),
                lidar_summary: results.lidar_summary.clone(),
            };
            let raw = serde_json::to_vec(&payload)?;
            if raw.len() > MAX_PAYLOAD || !current() {
                return Ok(());
            }
            let compressed = zstd::stream::encode_all(raw.as_slice(), 3)?;
            if compressed.len() > MAX_PAYLOAD + 65_536 {
                return Ok(());
            }
            fs::create_dir_all(&self.directory)?;
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)?;
            file.write_all(MAGIC)?;
            file.write_all(&key)?;
            file.write_all(&(results.links.len() as u64).to_le_bytes())?;
            file.write_all(&(raw.len() as u64).to_le_bytes())?;
            file.write_all(&Sha256::digest(&raw))?;
            file.write_all(&compressed)?;
            file.sync_all()?;
            drop(file);
            if !current() {
                return Ok(());
            }
            // Another complete writer for this key is interchangeable. Preserve it.
            if self.read(key).is_some() {
                return Ok(());
            }
            let _mutation = crate::engine::disk_cache::mutation_guard(&path);
            if path.exists() {
                fs::remove_file(&path)?;
                crate::engine::disk_cache::note_file_removed(&path);
            }
            if !current() {
                return Ok(());
            }
            fs::rename(&temporary, &path)?;
            crate::engine::disk_cache::touch(&path);
            crate::engine::disk_cache::note_file_written(
                &path,
                (HEADER_BYTES + compressed.len()) as u64,
            );
            Ok(())
        };
        if let Err(error) = publish() {
            eprintln!("[Link cache] Could not save results: {error}");
        }
        let _ = fs::remove_file(temporary);
    }
}

/// Rejects self-links and non-finite numbers, in both directions of the cache.
fn valid_link(link: &DirectedLink) -> bool {
    link.source_id != link.target_id
        && link.path_loss_db.is_finite()
        && link.snr_db.is_finite()
        && link.rsl_dbm.is_finite()
}

/// Digest of every file's name, size, and modification time under `root` (not contents; last-use
/// stamps are not part of it, and in-flight `.tmp` files are skipped). A missing `root` is an
/// empty inventory. `None` means it could not be taken (canceled, symlink, unreadable, too deep
/// or large). Walks the disk; worker threads only.
pub(crate) fn metadata_inventory(root: &Path, current: &impl Fn() -> bool) -> Option<LinkKey> {
    // Fail closed when an unreadable, linked, or too deeply nested cache cannot
    // be inventoried. A normal calculation remains available.
    //
    // The entry limit only stops a runaway walk. A LiDAR cache that has served
    // a few regions already holds well over 100,000 files; an earlier limit of
    // that size failed closed on every run and silently disabled the link cache.
    // Each directory is hashed on its own, so memory follows the largest
    // directory rather than the whole cache.
    const MAX_ENTRIES: usize = 4_000_000;
    let mut directory_digests: Vec<(String, LinkKey)> = Vec::new();
    let mut directories = vec![(root.to_path_buf(), 0)];
    let mut visited = 0usize;
    while let Some((directory, depth)) = directories.pop() {
        if !current() || depth > 8 {
            return None;
        }
        let children = match fs::read_dir(&directory) {
            Ok(children) => children,
            Err(error) if depth == 0 && error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return None,
        };
        let mut files = Vec::new();
        for child in children {
            if !current() {
                return None;
            }
            visited += 1;
            if visited > MAX_ENTRIES {
                return None;
            }
            let child = child.ok()?;
            let name = child.file_name().into_string().ok()?;
            if name.ends_with(".tmp") {
                continue;
            }
            // Both come from the directory listing on Windows, so a large cache
            // is inventoried without a system call per file.
            let file_type = child.file_type().ok()?;
            if file_type.is_symlink() {
                return None;
            }
            if file_type.is_dir() {
                directories.push((child.path(), depth + 1));
            } else if file_type.is_file() {
                let metadata = child.metadata().ok()?;
                let modified = metadata
                    .modified()
                    .ok()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .ok()?
                    .as_nanos();
                files.push((name, metadata.len(), modified));
            } else {
                return None;
            }
        }
        if files.is_empty() {
            continue;
        }
        files.sort_unstable();
        let mut hasher = Sha256::new();
        for (name, length, modified) in &files {
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update(length.to_le_bytes());
            hasher.update(modified.to_le_bytes());
        }
        let relative = directory
            .strip_prefix(root)
            .ok()?
            .to_str()?
            .replace('\\', "/");
        directory_digests.push((relative, hasher.finalize().into()));
    }
    directory_digests.sort_unstable();
    Some(crate::engine::coverage_cache::stable_digest(
        &directory_digests,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results() -> CachedLinks {
        CachedLinks {
            links: vec![DirectedLink {
                source_id: 1,
                target_id: 2,
                path_loss_db: f64::from_bits(0x405f6c992609c718),
                snr_db: 17.123456789,
                rsl_dbm: -87.123456789,
                receiver_noise: None,
                provenance: crate::engine::propagation::PredictionProvenance::with_settings(
                    crate::engine::propagation::PredictionMethod::ItmLongleyRice,
                    &Default::default(),
                ),
            }],
            lidar_summary: Some("All required LiDAR tiles cached".into()),
        }
    }

    #[test]
    fn restart_reuses_exact_numeric_results_and_empty_networks() {
        let root = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(root.path());
        let expected = results();
        cache.write_if_current([1; 32], &expected, || true);
        drop(cache);
        let restarted = LinkCache::new(root.path());
        let actual = restarted
            .read([1; 32])
            .expect("completed solve survives restart");
        assert_eq!(
            actual.links[0].path_loss_db.to_bits(),
            expected.links[0].path_loss_db.to_bits()
        );
        assert_eq!(
            actual.links[0].rsl_dbm.to_bits(),
            expected.links[0].rsl_dbm.to_bits()
        );
        assert_eq!(actual.lidar_summary, expected.lidar_summary);
        assert!(restarted.read([2; 32]).is_none());
        restarted.write_if_current(
            [2; 32],
            &CachedLinks {
                links: vec![],
                lidar_summary: None,
            },
            || true,
        );
        assert!(restarted.read([2; 32]).unwrap().links.is_empty());
    }

    #[test]
    fn canceled_publication_does_not_replace_an_existing_entry() {
        let root = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(root.path());
        cache.write_if_current([1; 32], &results(), || true);
        cache.write_if_current(
            [1; 32],
            &CachedLinks {
                links: vec![],
                lidar_summary: None,
            },
            || false,
        );
        assert_eq!(cache.read([1; 32]).unwrap().links.len(), 1);
        assert_eq!(
            std::fs::read_dir(root.path().join("links"))
                .unwrap()
                .count(),
            1
        );
    }

    #[test]
    fn semantic_keys_follow_inputs_and_ignore_display_and_order() {
        let mut a = crate::graph::models::NodeProfile::default().resolve(None);
        a.id = 1;
        let mut b = a.clone();
        b.id = 2;
        b.lon += 0.1;
        let mut nodes = vec![a, b];
        let propagation = Default::default();
        let ambient = Default::default();
        let cover = Default::default();
        let key = |nodes: &[ResolvedNodeProfile], frequency_mhz, data| {
            LinkCache::key(&LinkCacheInputs {
                nodes,
                target: None,
                frequency_mhz,
                cutoff_db: 3.0,
                propagation: &propagation,
                ambient_noise: &ambient,
                land_cover: &cover,
                data,
            })
        };
        let original = key(&nodes, 915.0, [1; 32]);
        nodes.reverse();
        nodes[0].name = "Renamed site".into();
        nodes[0].coverage_resolution_m = 500.0;
        assert_eq!(original, key(&nodes, 915.0, [1; 32]));
        assert_ne!(original, key(&nodes, 916.0, [1; 32]));
        assert_ne!(original, key(&nodes, 915.0, [2; 32]));
        nodes[0].antenna_height_agl += 1.0;
        assert_ne!(original, key(&nodes, 915.0, [1; 32]));
    }

    #[test]
    fn corrupted_truncated_wrong_key_and_oversized_entries_are_misses() {
        let root = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(root.path());
        cache.write_if_current([1; 32], &results(), || true);
        let path = cache.path([1; 32]);
        let original = fs::read(&path).unwrap();
        for variant in 0..4 {
            let mut bytes = original.clone();
            match variant {
                0 => {
                    bytes[56] ^= 1;
                }
                1 => bytes.truncate(HEADER_BYTES - 1),
                2 => bytes[8] ^= 1,
                _ => bytes[48..56].copy_from_slice(&u64::MAX.to_le_bytes()),
            }
            fs::write(&path, bytes).unwrap();
            assert!(cache.read([1; 32]).is_none(), "variant {variant}");
        }
    }

    #[test]
    fn canceled_after_compression_does_not_publish_a_temporary_file() {
        let root = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(root.path());
        let checks = std::cell::Cell::new(0);
        cache.write_if_current([1; 32], &results(), || {
            checks.set(checks.get() + 1);
            checks.get() < 3
        });
        assert!(checks.get() >= 3);
        assert!(cache.read([1; 32]).is_none());
        assert_eq!(fs::read_dir(cache.directory).unwrap().count(), 0);
    }

    #[test]
    fn lidar_inventory_changes_for_added_replaced_and_removed_files_but_not_use_stamps() {
        let root = tempfile::tempdir().unwrap();
        let fingerprint = || metadata_inventory(root.path(), &|| true);
        let empty = fingerprint().unwrap();
        let path = root.path().join("surface.json");
        fs::write(&path, b"first").unwrap();
        let first = fingerprint().unwrap();
        assert_ne!(first, empty);
        crate::engine::disk_cache::touch(&path);
        assert_eq!(first, fingerprint().unwrap());
        fs::write(&path, b"replacement").unwrap();
        assert_ne!(first, fingerprint().unwrap());
        fs::remove_file(path).unwrap();
        assert_eq!(empty, fingerprint().unwrap());
        fs::write(root.path().join("unfinished.tmp"), b"in flight").unwrap();
        assert_eq!(empty, fingerprint().unwrap());
        assert!(metadata_inventory(root.path(), &|| false).is_none());
    }

    #[test]
    fn lidar_inventory_covers_nested_directories() {
        let root = tempfile::tempdir().unwrap();
        let fingerprint = || metadata_inventory(root.path(), &|| true).unwrap();
        let empty = fingerprint();
        let tiles = root.path().join("tiles").join("dataset");
        fs::create_dir_all(&tiles).unwrap();
        assert_eq!(empty, fingerprint(), "an empty directory holds no data");
        fs::write(tiles.join("0-0-0-0.laz"), b"points").unwrap();
        let nested = fingerprint();
        assert_ne!(empty, nested);
        fs::rename(tiles.join("0-0-0-0.laz"), root.path().join("0-0-0-0.laz")).unwrap();
        assert_ne!(
            nested,
            fingerprint(),
            "moving a file changes what it describes"
        );
    }

    /// Creates more files than the limit that once disabled the link cache for
    /// every LiDAR cache past 100,000 files. Slow, so run on demand.
    #[test]
    #[ignore]
    fn lidar_inventory_accepts_caches_past_one_hundred_thousand_files() {
        let root = tempfile::tempdir().unwrap();
        for directory in 0..11 {
            let directory = root.path().join(format!("dataset-{directory}"));
            fs::create_dir(&directory).unwrap();
            for file in 0..10_000 {
                fs::File::create(directory.join(format!("{file}.laz"))).unwrap();
            }
        }
        assert!(metadata_inventory(root.path(), &|| true).is_some());
    }

    #[test]
    fn concurrent_writers_publish_one_complete_entry_and_invalid_numbers_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let cache = LinkCache::new(root.path());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| cache.write_if_current([1; 32], &results(), || true));
            }
        });
        assert_eq!(cache.read([1; 32]).unwrap().links.len(), 1);
        assert_eq!(fs::read_dir(&cache.directory).unwrap().count(), 1);
        let mut invalid = results();
        invalid.links[0].path_loss_db = f64::NAN;
        cache.write_if_current([2; 32], &invalid, || true);
        assert!(cache.read([2; 32]).is_none());
    }
}
