//! Worker-only, per-document recovery storage, separate from project files.
use crate::graph::routing::MeshState;
use std::{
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
    pub captured_unix_ms: u64,
    /// The unsaved working state to restore.
    pub state: Arc<MeshState>,
    /// The last saved state, kept so a restored document can still tell what is unsaved.
    pub saved_state: Option<Arc<MeshState>>,
}
/// Result of scanning the recovery directory: usable records (newest first) plus a message per
/// file that could not be used. Unusable files are left on disk, never deleted.
pub struct RecoveryScan {
    pub records: Vec<RecoveryRecord>,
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
/// Validates, then atomically writes the record; an invalid record leaves any existing file
/// untouched. Blocking disk I/O: worker threads only.
pub fn write_record(root: &Path, record: &RecoveryRecord) -> Result<(), String> {
    let path = record_path(root, &record.document_id)?;
    validate(record)?;
    let bytes = encode_record(record, crate::network_file::MAX_NETWORK_FILE_BYTES)?;
    crate::config::write_settings_atomically(&path, &bytes)
        .map_err(|e| format!("Could not save recovery {}: {e}", path.display()))
}
/// Bound the actual envelope, including both states, rather than discarding a
/// bounded validation serialization and then writing the original oversized data.
fn encode_record(record: &RecoveryRecord, limit: u64) -> Result<Vec<u8>, String> {
    let mut bounded = record.clone();
    loop {
        let mut output = crate::network_file::BoundedOutput::new(limit);
        let result = serde_json::to_writer(&mut output, &bounded);
        if result.is_ok() {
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

/// Deletes a record; a missing file counts as success.
pub fn remove_record(root: &Path, id: &str) -> Result<(), String> {
    let path = record_path(root, id)?;
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Could not remove recovery {}: {e}", path.display())),
    }
}
/// Loads every valid record under `root`, newest first. A missing directory is an empty scan;
/// other problems become warnings. Blocking disk I/O: worker threads only.
pub fn read_records(root: &Path) -> RecoveryScan {
    let mut scan = RecoveryScan {
        records: Vec::new(),
        warnings: Vec::new(),
    };
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return scan,
        Err(e) => {
            scan.warnings.push(format!(
                "Could not read recovery directory {}: {e}",
                root.display()
            ));
            return scan;
        }
    };
    for entry in entries {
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
        let result: Result<RecoveryRecord, String> = (|| {
            // Do not follow unexpected links or allocate unbounded data from a stray file.
            let metadata = std::fs::symlink_metadata(&path).map_err(|e| e.to_string())?;
            if !metadata.is_file() || metadata.len() > 256 * 1024 * 1024 {
                return Err("Not a regular recovery file, or exceeds the 256 MiB limit.".into());
            }
            let record: RecoveryRecord =
                serde_json::from_slice(&std::fs::read(&path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            if record_path(root, &record.document_id)? != path {
                return Err("Recovery identifier does not match its filename.".into());
            }
            validate(&record)?;
            Ok(record)
        })();
        match result {
            Ok(record) => scan.records.push(record),
            Err(error) => scan.warnings.push(format!(
                "Recovery {} could not be read and was retained: {error}",
                path.display()
            )),
        }
    }
    scan.records
        .sort_by_key(|record| std::cmp::Reverse(record.captured_unix_ms));
    scan
}

#[cfg(test)]
mod tests {
    use super::*;
    fn record(id: &str, time: u64) -> RecoveryRecord {
        let state = Arc::new(crate::graph::routing::MeshNetwork::new().to_state());
        RecoveryRecord {
            version: 1,
            document_id: id.into(),
            original_path: Some(PathBuf::from("plan.yaml")),
            captured_unix_ms: time,
            state: state.clone(),
            saved_state: Some(state),
        }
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
        assert_eq!(scan.records[0].document_id, "second");
        assert_ne!(
            scan.records[1].state.frequency_mhz,
            scan.records[1].saved_state.as_ref().unwrap().frequency_mhz
        );
        assert!(!root.path().join("network.json").exists());
        assert!(!root.path().join("network.yaml").exists());
        remove_record(root.path(), "second").unwrap();
        assert_eq!(read_records(root.path()).records.len(), 1);
    }
    #[test]
    fn invalid_snapshot_cannot_replace_valid_recovery() {
        let root = tempfile::tempdir().unwrap();
        let mut value = record("safe", 1);
        write_record(root.path(), &value).unwrap();
        let before = std::fs::read(root.path().join("safe.json")).unwrap();
        Arc::make_mut(&mut value.state).frequency_mhz = f64::NAN;
        assert!(write_record(root.path(), &value).is_err());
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
        write_record(root.path(), &valid).unwrap();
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
                    write_record(root.path(), &invalid).is_err(),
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
            assert!(remove_record(root.path(), id).is_err());
        }
        assert_ne!(new_document_id(), new_document_id());
        assert!(
            read_records(&root.path().join("missing"))
                .warnings
                .is_empty()
        );
    }
}
