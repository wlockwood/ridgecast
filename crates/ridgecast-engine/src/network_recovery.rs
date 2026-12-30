//! Worker-only, per-document recovery storage, separate from project files.
use crate::{
    graph::routing::MeshState,
    network_file::{DiskRevision, MAX_NETWORK_FILE_BYTES},
};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

/// One open document's autosaved snapshot, stored as `<document_id>.json`.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct RecoveryRecord {
    /// Format version; only 1 is accepted.
    pub version: u32,
    pub document_id: String,
    /// The project file this document was opened from or saved to, if any.
    pub original_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_revision: Option<crate::network_file::NetworkRevision>,
    pub captured_unix_ms: u64,
    /// The unsaved working state to restore.
    pub state: Arc<MeshState>,
    /// The last saved state, kept so a restored document can still tell what is unsaved.
    pub saved_state: Option<Arc<MeshState>>,
}
/// Result of scanning the recovery directory: usable records (newest first) plus a message per
/// file that could not be used. Unusable files are left on disk, never deleted.
#[derive(Default)]
pub struct RecoveryScan {
    pub records: Vec<ScannedRecovery>,
    pub warnings: Vec<String>,
}
/// A process-unique id (pid, timestamp, counter) that passes `record_path` validation.
pub fn new_document_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        "{}-{now:x}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}
/// Per-user local data directory for recovery records, falling back to the system temp dir.
pub fn recovery_directory() -> PathBuf {
    #[cfg(feature = "test-support")]
    if let Some(root) = crate::shared_config::TEST_STORAGE.get() {
        return root.join("recovery");
    }
    directories::ProjectDirs::from("com", "ridgecast", "ridgecast")
        .map(|dirs| dirs.data_local_dir().join("recovery"))
        .unwrap_or_else(|| std::env::temp_dir().join("ridgecast-recovery"))
}
/// Maps a document id to its file under `root`. The strict id charset (ASCII alphanumerics and
/// `-`) is what keeps ids from escaping `root` via separators or `..`.
fn record_path(root: &Path, id: &str) -> Result<PathBuf, String> {
    if id.is_empty()
        || id.len() > 128
        || !id.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err("Invalid recovery document identifier.".into());
    }
    Ok(root.join(format!("{id}.json")))
}
/// Checks the version and that both states would serialize (finite numbers, readable back), so
/// an unreadable snapshot can never replace a good one.
fn validate(record: &RecoveryRecord) -> Result<(), String> {
    if record.version != 1 {
        return Err(format!(
            "Unsupported recovery format version {}.",
            record.version
        ));
    }
    crate::network_file::serialize_network_state(&record.state, true)?;
    if let Some(saved) = &record.saved_state {
        crate::network_file::serialize_network_state(saved, true)?;
    }
    Ok(())
}
/// A scan is a preview only. Recheck its exact bytes when the user acts on it.
#[derive(Clone)]
pub struct ScannedRecovery {
    pub record: RecoveryRecord,
    pub generation: RecoveryGeneration,
}

#[derive(Clone)]
pub struct RecoveryGeneration {
    document_id: String,
    revision: DiskRevision,
}

impl RecoveryGeneration {
    pub fn document_id(&self) -> &str {
        &self.document_id
    }

    fn lock(&self, root: &Path) -> Result<RecoveryLease, String> {
        let mut lease = RecoveryLease::acquire(root, &self.document_id)?;
        lease.generation = self.clone();
        Ok(lease)
    }

    /// Claim the exact snapshot selected earlier. Never fall back to a newer one.
    pub fn claim(&self, root: &Path) -> Result<RecoveryLease, String> {
        let lease = self.lock(root)?;
        lease.verify()?;
        Ok(lease)
    }
}

/// Locks a stable sidecar, because atomic replacement changes the JSON file's
/// identity. Never unlink the sidecar: a concurrent opener could lock a different
/// file. Closing the handle (including on process death) releases ownership.
pub struct RecoveryLease {
    _lock: std::fs::File,
    path: PathBuf,
    generation: RecoveryGeneration,
}

/// A lost generation must be released and preserved. An ordinary I/O failure
/// while deleting a verified snapshot can be retried with the same lease.
#[derive(Debug)]
pub enum RecoveryFailure {
    Superseded,
    OwnershipLost(String),
    Failed(String),
}

impl From<String> for RecoveryFailure {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

impl From<RecoveryFailure> for String {
    fn from(error: RecoveryFailure) -> Self {
        match error {
            RecoveryFailure::Superseded => "Recovery superseded.".into(),
            RecoveryFailure::OwnershipLost(message) | RecoveryFailure::Failed(message) => message,
        }
    }
}

fn regular_file_size(path: &Path) -> Result<Option<u64>, String> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta.len())),
        Ok(_) => Err(format!("{} is not a regular file.", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("Could not inspect {}: {e}", path.display())),
    }
}

impl RecoveryLease {
    /// Starts with an expectation of a missing record. Only a verified scan can
    /// authorize modifying an existing one. Contention is normal during startup.
    pub fn try_acquire(root: &Path, document_id: &str) -> Result<Option<RecoveryLease>, String> {
        let path = record_path(root, document_id)?;
        let lock_path = path.with_extension("lock");
        std::fs::create_dir_all(root).map_err(|e| e.to_string())?;
        regular_file_size(&lock_path)?;
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|e| format!("Could not open {}: {e}", lock_path.display()))?;
        match lock.try_lock() {
            Ok(()) => Ok(Some(Self {
                _lock: lock,
                path,
                generation: RecoveryGeneration {
                    document_id: document_id.to_owned(),
                    revision: DiskRevision::Missing,
                },
            })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(e) => Err(format!("Could not lock {}: {e}", lock_path.display())),
        }
    }

    pub fn acquire(root: &Path, id: &str) -> Result<Self, String> {
        Self::try_acquire(root, id)?
            .ok_or_else(|| "Another window is using this recovery snapshot.".into())
    }

    pub fn generation(&self) -> &RecoveryGeneration {
        &self.generation
    }

    fn current_revision(&self) -> Result<DiskRevision, RecoveryFailure> {
        regular_file_size(&self.path)
            .and_then(|size| match size {
                Some(_) => crate::network_file::disk_revision(&self.path),
                None => Ok(DiskRevision::Missing),
            })
            .map_err(|error| {
                RecoveryFailure::OwnershipLost(format!(
                    "Could not verify the recovery snapshot. It was left intact. {error}"
                ))
            })
    }

    fn verify(&self) -> Result<(), RecoveryFailure> {
        if self.current_revision()? != self.generation.revision {
            return Err(RecoveryFailure::OwnershipLost("The recovery snapshot changed or disappeared. Restart RidgeCast to check available snapshots.".into()));
        }
        Ok(())
    }

    /// Validate and stage before the final generation check, so a failed write
    /// leaves the previous complete snapshot intact.
    pub fn write_record(&mut self, record: &RecoveryRecord) -> Result<(), String> {
        self.write_record_if(record, || true).map_err(Into::into)
    }

    pub fn write_record_if(
        &mut self,
        record: &RecoveryRecord,
        current: impl FnOnce() -> bool,
    ) -> Result<(), RecoveryFailure> {
        if record.document_id != self.generation.document_id {
            return Err(RecoveryFailure::Failed(
                "Recovery identifier does not match its lease.".into(),
            ));
        }
        validate(record)?;
        let bytes = encode_record(record, MAX_NETWORK_FILE_BYTES)?;
        let revision = DiskRevision::Present(Sha256::digest(&bytes).into());
        let error = |e| format!("Could not save recovery {}: {e}", self.path.display());
        let staged = crate::shared_config::stage_atomic_write(&self.path, |f| f.write_all(&bytes))
            .map_err(error)?;
        self.verify()?;
        if !current() {
            return Err(RecoveryFailure::Superseded);
        }
        crate::shared_config::publish_atomic_write(&self.path, staged).map_err(error)?;
        self.generation.revision = revision;
        Ok(())
    }

    pub fn remove_record(&mut self) -> Result<(), String> {
        self.remove_record_if(|| true).map_err(Into::into)
    }

    pub fn remove_record_if(
        &mut self,
        still_current: impl FnOnce() -> bool,
    ) -> Result<(), RecoveryFailure> {
        let current = self.current_revision()?;
        if current != DiskRevision::Missing {
            if current != self.generation.revision {
                return Err(RecoveryFailure::OwnershipLost("The recovery snapshot changed and was left intact. Restart RidgeCast to check available snapshots.".into()));
            }
            if !still_current() {
                return Err(RecoveryFailure::Superseded);
            }
            std::fs::remove_file(&self.path)
                .map_err(|e| format!("Could not remove recovery {}: {e}", self.path.display()))?;
        }
        self.generation.revision = DiskRevision::Missing;
        Ok(())
    }
}

/// Create an independent document. Retain the returned lease while it is open.
pub fn write_record(root: &Path, record: &RecoveryRecord) -> Result<RecoveryLease, String> {
    let mut lease = RecoveryLease::acquire(root, &record.document_id)?;
    lease.write_record(record)?;
    Ok(lease)
}

/// Discard only the exact generation offered by a scan or a failed cleanup.
pub fn remove_record(root: &Path, generation: &RecoveryGeneration) -> Result<(), String> {
    generation.lock(root)?.remove_record()
}
/// Bound the actual envelope, including both states, rather than discarding a
/// bounded validation serialization and then writing the original oversized data.
fn encode_record(record: &RecoveryRecord, limit: u64) -> Result<Vec<u8>, String> {
    let mut bounded = record.clone();
    loop {
        let mut output = crate::network_file::BoundedOutput::new(limit);
        let result = serde_json::to_writer(&mut output, &bounded);
        if result.is_ok() {
            // The standalone states were already validated. Their final
            // compact wrapper adds one more level of JSON nesting.
            preflight_recovery(&output.bytes, &|| false)?;
            return Ok(output.bytes);
        }
        if !output.exceeded {
            return Err(format!(
                "Could not serialize recovery: {}",
                result.unwrap_err()
            ));
        }
        let mut trimmed = false;
        for state in std::iter::once(&mut bounded.state).chain(bounded.saved_state.iter_mut()) {
            if let Some(cache) = &state.network_link_cache {
                let keep = cache.records().count() / 2;
                let smaller = (keep > 0).then(|| cache.truncated(keep));
                Arc::make_mut(state).network_link_cache = smaller;
                trimmed = true;
            }
        }
        if !trimmed {
            return Err("Recovery exceeds its size limit without optional link evidence; the previous recovery was preserved.".into());
        }
    }
}

fn preflight_recovery(bytes: &[u8], canceled: &dyn Fn() -> bool) -> Result<(), String> {
    let content = std::str::from_utf8(bytes).map_err(|e| e.to_string())?;
    crate::network_file::alternative_input::check(content, true, true, canceled)
        .map(|_| ())
        .map_err(|error| format!("Could not verify recovery envelope: {error}"))
}

/// Loads every valid record under `root`, newest first. A missing directory is an empty scan;
/// other problems become warnings. Blocking disk I/O: worker threads only.
pub fn read_records(root: &Path) -> RecoveryScan {
    read_records_if(root, || true).unwrap_or_default()
}

/// Discard the entire scan when the requesting desktop has shut down.
pub fn read_records_if(root: &Path, current: impl Fn() -> bool) -> Option<RecoveryScan> {
    if !current() {
        return None;
    }
    let mut scan = RecoveryScan::default();
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(scan),
        Err(e) => {
            scan.warnings.push(format!(
                "Could not read recovery directory {}: {e}",
                root.display()
            ));
            return Some(scan);
        }
    };
    for entry in entries {
        if !current() {
            return None;
        }
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                scan.warnings
                    .push(format!("Could not inspect recovery: {e}"));
                continue;
            }
        };
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let result: Result<Option<ScannedRecovery>, String> = (|| {
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let Some(mut lease) = RecoveryLease::try_acquire(root, id)? else {
                return Ok(None);
            };
            let Some(size) = regular_file_size(&path)? else {
                return Ok(None);
            };
            if size > MAX_NETWORK_FILE_BYTES {
                return Err("Recovery exceeds the 256 MiB limit.".into());
            }
            let mut file = std::fs::File::open(&path).map_err(|e| e.to_string())?;
            let mut bytes = Vec::new();
            let mut hash = Sha256::new();
            let mut chunk = [0; 64 * 1024];
            loop {
                if !current() {
                    return Ok(None);
                }
                let count = file.read(&mut chunk).map_err(|e| e.to_string())?;
                if count == 0 {
                    break;
                }
                if (bytes.len() + count) as u64 > MAX_NETWORK_FILE_BYTES {
                    return Err("Recovery exceeds the 256 MiB limit.".into());
                }
                hash.update(&chunk[..count]);
                bytes.extend_from_slice(&chunk[..count]);
            }
            preflight_recovery(&bytes, &|| !current())?;
            let record: RecoveryRecord =
                serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
            if !current() {
                return Ok(None);
            }
            if record.document_id != id {
                return Err("Recovery identifier does not match its filename.".into());
            }
            validate(&record)?;
            lease.generation.revision = DiskRevision::Present(hash.finalize().into());
            Ok(Some(ScannedRecovery {
                record,
                generation: lease.generation,
            }))
        })();
        match result {
            Ok(Some(record)) => scan.records.push(record),
            Ok(None) => continue,
            Err(error) => scan.warnings.push(format!(
                "Recovery {} could not be read and was retained: {error}",
                path.display()
            )),
        }
    }
    scan.records
        .sort_by_key(|snapshot| std::cmp::Reverse(snapshot.record.captured_unix_ms));
    current().then_some(scan)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(id: &str, time: u64) -> RecoveryRecord {
        let state = Arc::new(crate::graph::routing::MeshNetwork::new().to_state());
        RecoveryRecord {
            version: 1,
            document_id: id.into(),
            disk_revision: None,
            original_path: Some(PathBuf::from("plan.yaml")),
            captured_unix_ms: time,
            state: state.clone(),
            saved_state: Some(state),
        }
    }
    #[test]
    fn alternative_preflight_includes_recovery_envelope_for_both_states() {
        let dir = tempfile::tempdir().unwrap();
        let record = record("before", 1);
        let mut lease = write_record(dir.path(), &record).unwrap();
        let path = dir.path().join("before.json");
        let before = std::fs::read(&path).unwrap();
        for saved in [false, true] {
            let mut proposed = record.clone();
            let state = if saved {
                proposed.saved_state.as_mut().unwrap()
            } else {
                &mut proposed.state
            };
            // A standalone document fits exactly. Wrapping that same state
            // in the recovery envelope adds a level to the reader's stack.
            let mut value = serde_json::Value::Null;
            for _ in 0..126 {
                value = serde_json::Value::Array(vec![value]);
            }
            Arc::make_mut(&mut Arc::make_mut(state).extensions).insert("vendor".into(), value);
            assert!(crate::network_file::serialize_network_state(state, true).is_ok());
            let error = lease.write_record(&proposed).unwrap_err();
            assert!(error.contains("nesting"), "{error}");
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
        drop(lease);
        assert_eq!(read_records(dir.path()).records.len(), 1);
    }

    #[test]
    fn recovery_process_canceled_scan_releases_the_in_progress_lease() {
        let dir = tempfile::tempdir().unwrap();
        drop(write_record(dir.path(), &record("canceled", 1)).unwrap());
        let canceled = std::cell::Cell::new(false);
        let result = read_records_if(dir.path(), || {
            if RecoveryLease::try_acquire(dir.path(), "canceled")
                .unwrap()
                .is_none()
            {
                canceled.set(true);
            }
            !canceled.get()
        });
        assert!(canceled.get() && result.is_none());
        assert_eq!(read_records(dir.path()).records.len(), 1);
    }

    #[test]
    fn recovery_size_fallback_trims_the_actual_written_payload() {
        use crate::graph::{
            link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason},
            models::NodeProfile,
            routing::MeshNetwork,
        };
        let mut mesh = MeshNetwork::new();
        for id in 1..=2 {
            mesh.add_node(NodeProfile {
                id,
                name: format!("Site {id}"),
                ..Default::default()
            });
        }
        let mut record = RecoveryRecord {
            version: 1,
            document_id: "size-bounded".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(mesh.to_state()),
            saved_state: None,
        };
        let limit = serde_json::to_vec(&record).unwrap().len() as u64 + 3000;
        let mut cache = NetworkLinkCache::new("a".repeat(64), 10.0);
        cache.append(
            (0..128)
                .map(|_| PairRecord {
                    source: 1,
                    target: 2,
                    outcome: PairOutcome::Pruned {
                        reason: PruneReason::RadioHorizon,
                    },
                })
                .collect(),
        );
        Arc::make_mut(&mut record.state).network_link_cache = Some(cache);
        let bytes = encode_record(&record, limit).unwrap();
        assert!(bytes.len() as u64 <= limit);
        let decoded: RecoveryRecord = serde_json::from_slice(&bytes).unwrap();
        let restored = MeshNetwork::from_state((*decoded.state).clone());
        assert_eq!(restored.get_node(1).unwrap().name, "Site 1");
        let kept = restored.network_link_cache.unwrap().len();
        assert!(kept > 0 && kept < 128);
        assert_eq!(record.state.network_link_cache.as_ref().unwrap().len(), 128);
    }

    #[test]
    fn records_are_independent_and_preserve_the_explicit_baseline() {
        let root = tempfile::tempdir().unwrap();
        let mut first = record("first", 1);
        Arc::make_mut(&mut first.state).frequency_mhz += 1.0;
        write_record(root.path(), &first).unwrap();
        write_record(root.path(), &record("second", 2)).unwrap();
        let scan = read_records(root.path());
        assert!(scan.warnings.is_empty());
        assert_eq!(scan.records.len(), 2);
        assert_eq!(scan.records[0].record.document_id, "second");
        assert_ne!(
            scan.records[1].record.state.frequency_mhz,
            scan.records[1]
                .record
                .saved_state
                .as_ref()
                .unwrap()
                .frequency_mhz
        );
        assert!(!root.path().join("network.json").exists());
        assert!(!root.path().join("network.yaml").exists());
        remove_record(root.path(), &scan.records[0].generation).unwrap();
        assert_eq!(read_records(root.path()).records.len(), 1);
    }
    #[test]
    fn invalid_snapshot_cannot_replace_valid_recovery() {
        let root = tempfile::tempdir().unwrap();
        let mut value = record("safe", 1);
        let mut lease = write_record(root.path(), &value).unwrap();
        let before = std::fs::read(root.path().join("safe.json")).unwrap();
        Arc::make_mut(&mut value.state).frequency_mhz = f64::NAN;
        assert!(lease.write_record(&value).is_err());
        assert_eq!(
            before,
            std::fs::read(root.path().join("safe.json")).unwrap()
        );
    }
    #[test]
    fn nonfinite_optional_overrides_cannot_replace_recovery_or_its_baseline() {
        let root = tempfile::tempdir().unwrap();
        let mut valid = record("safe-optional", 1);
        let mut mesh = crate::graph::routing::MeshNetwork::new();
        mesh.add_node(crate::graph::models::NodeProfile {
            id: 1,
            ..Default::default()
        });
        valid.state = Arc::new(mesh.to_state());
        valid.saved_state = Some(valid.state.clone());
        let mut lease = write_record(root.path(), &valid).unwrap();
        let before = std::fs::read(root.path().join("safe-optional.json")).unwrap();
        for baseline in [false, true] {
            for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
                let mut invalid = valid.clone();
                let state = if baseline {
                    invalid.saved_state.as_mut().unwrap()
                } else {
                    &mut invalid.state
                };
                Arc::make_mut(state).nodes[0].tx_power_dbm = Some(value);
                assert!(
                    lease.write_record(&invalid).is_err(),
                    "baseline={baseline}, value={value}"
                );
                assert_eq!(
                    before,
                    std::fs::read(root.path().join("safe-optional.json")).unwrap()
                );
            }
        }
    }
    #[test]
    fn corrupt_and_unsupported_records_are_preserved_with_warnings() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("broken.json"), "{").unwrap();
        let mut future = record("future", 2);
        future.version = 999;
        std::fs::write(
            root.path().join("future.json"),
            serde_json::to_vec(&future).unwrap(),
        )
        .unwrap();
        write_record(root.path(), &record("valid", 1)).unwrap();
        let scan = read_records(root.path());
        assert_eq!(scan.records.len(), 1);
        assert_eq!(scan.warnings.len(), 2);
        assert!(root.path().join("broken.json").exists());
        assert!(root.path().join("future.json").exists());
    }
    #[test]
    fn recovery_identifiers_cannot_escape_the_directory() {
        let root = tempfile::tempdir().unwrap();
        for id in [
            "",
            "..",
            "../outside",
            "nested/file",
            "C:\\outside",
            "a.json",
            "☃",
        ] {
            assert!(write_record(root.path(), &record(id, 1)).is_err());
            assert!(RecoveryLease::try_acquire(root.path(), id).is_err());
        }
        assert_ne!(new_document_id(), new_document_id());
        assert!(
            read_records(&root.path().join("missing"))
                .warnings
                .is_empty()
        );
    }
}
