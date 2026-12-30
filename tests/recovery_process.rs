//! Independent ordinary launches, confined to a synthetic recovery directory.
use ridgecast_engine::{
    graph::routing::MeshNetwork,
    network_recovery::{
        RecoveryFailure, RecoveryRecord, read_records, remove_record, write_record,
    },
    shared_config::stage_atomic_write,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::Arc,
    time::{Duration, Instant},
};

#[cfg(windows)]
#[path = "../src/desktop_activation.rs"]
mod desktop_activation;

fn record() -> RecoveryRecord {
    RecoveryRecord {
        version: 1,
        document_id: "unsaved".into(),
        original_path: None,
        disk_revision: None,
        captured_unix_ms: 1,
        state: Arc::new(MeshNetwork::new().to_state()),
        saved_state: None,
    }
}

struct Helper(Child);

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Helper {
    fn start(root: &Path, role: &str) -> Self {
        let mut child = Self(
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "child", "--nocapture"])
                .env("RIDGECAST_TEST_ROOT", root)
                .env("RIDGECAST_TEST_ROLE", role)
                .current_dir(root)
                .stdin(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        child.wait_for(root, role);
        child
    }

    fn wait_for(&mut self, root: &Path, marker: &str) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !root.join(marker).exists() {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "child exited before barrier"
            );
            assert!(Instant::now() < deadline, "child did not reach barrier");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

fn barrier(root: &Path, marker: &str) {
    fs::write(root.join(marker), []).unwrap();
    std::io::stdin().read_line(&mut String::new()).unwrap();
}

#[test]
fn child() {
    let Some(root) = std::env::var_os("RIDGECAST_TEST_ROOT").map(PathBuf::from) else {
        return;
    };
    assert_eq!(
        root.canonicalize().unwrap(),
        std::env::current_dir().unwrap().canonicalize().unwrap()
    );
    assert!(root.starts_with(std::env::temp_dir()));
    let role = std::env::var("RIDGECAST_TEST_ROLE").unwrap();
    #[cfg(windows)]
    let _activation = (role == "owner").then(|| desktop_activation::claim(false).unwrap());
    match role.as_str() {
        "owner" | "staged" => {
            let _lease = write_record(&root, &record()).unwrap();
            let _temp = (role == "staged").then(|| {
                let mut next = record();
                next.captured_unix_ms = 2;
                stage_atomic_write(&root.join("unsaved.json"), |file| {
                    file.write_all(&serde_json::to_vec(&next).unwrap())
                })
                .unwrap()
            });
            barrier(&root, &role);
        }
        "restore" => {
            let snapshot = read_records(&root).records.pop().unwrap();
            barrier(&root, &role);
            let _lease = snapshot.generation.claim(&root).unwrap();
            barrier(&root, "claimed");
        }
        "superseded" => {
            let mut lease = write_record(&root, &record()).unwrap();
            let mut next = record();
            next.captured_unix_ms = 2;
            let result = lease.write_record_if(&next, || {
                barrier(&root, &role);
                false
            });
            assert!(matches!(result, Err(RecoveryFailure::Superseded)));
            assert!(matches!(
                lease.remove_record_if(|| false),
                Err(RecoveryFailure::Superseded)
            ));
            barrier(&root, "skipped");
        }
        _ => panic!("unknown helper mode"),
    }
}

#[test]
fn recovery_process_superseded_at_staging_barrier() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut owner = Helper::start(root, "superseded");
    let path = root.join("unsaved.json");
    let before = fs::read(&path).unwrap();
    // At the publication check, both the checkpoint and staged successor exist.
    assert!(fs::read_dir(root).unwrap().flatten().any(|entry| {
        fs::read(entry.path())
            .ok()
            .and_then(|bytes| serde_json::from_slice::<RecoveryRecord>(&bytes).ok())
            .is_some_and(|snapshot| snapshot.captured_unix_ms == 2)
    }));
    owner
        .0
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"cancel\n")
        .unwrap();
    owner.wait_for(root, "skipped");
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn recovery_process_live_then_abandoned() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let owner = Helper::start(root, "owner");
    #[cfg(windows)]
    assert!(matches!(
        desktop_activation::claim(false).unwrap(),
        desktop_activation::Activation::Start(None)
    ));
    let scan = read_records(root);
    assert!(scan.warnings.is_empty());
    let adopted_while_live = !scan.records.is_empty();
    let mut changed = record();
    changed.captured_unix_ms = 2;
    assert!(write_record(root, &changed).is_err());
    drop(owner);
    let mut restored = Vec::new();
    for _ in 0..2 {
        for found in read_records(root).records {
            assert_eq!(found.record.captured_unix_ms, 1);
            restored.push(found.generation.claim(root).unwrap());
        }
    }
    let restores_after_exit = restored.len();
    assert!(!adopted_while_live && restores_after_exit == 1);
    assert!(root.join("unsaved.json").exists());
}

#[test]
fn recovery_process_simultaneous_restore_and_stale_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    drop(write_record(root, &record()).unwrap());
    let first = read_records(root).records.pop().unwrap();
    let mut other = Helper::start(root, "restore");
    other.0.stdin.as_mut().unwrap().write_all(b"go\n").unwrap();
    other.wait_for(root, "claimed");
    assert!(first.generation.claim(root).is_err());
    assert!(remove_record(root, &first.generation).is_err());
    drop(other);

    let mut owner = first.generation.claim(root).unwrap();
    let mut next = record();
    // Same id and capture time, different content.
    Arc::make_mut(&mut next.state).frequency_mhz += 1.0;
    owner.write_record(&next).unwrap();
    drop(owner);
    assert!(first.generation.claim(root).is_err());
    assert!(remove_record(root, &first.generation).is_err());
    let current = read_records(root).records.pop().unwrap();
    assert_eq!(current.record.state.frequency_mhz, next.state.frequency_mhz);
    remove_record(root, &current.generation).unwrap();
    assert!(current.generation.claim(root).is_err());
}

#[test]
fn recovery_process_crash_before_replace_and_invalid_record() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let owner = Helper::start(root, "staged");
    drop(owner);
    let first = read_records(root).records.pop().unwrap();
    assert_eq!(first.record.captured_unix_ms, 1);
    let mut lease = first.generation.claim(root).unwrap();
    let path = root.join("unsaved.json");
    fs::write(&path, "{").unwrap();
    assert!(lease.write_record(&record()).is_err());
    assert!(lease.remove_record().is_err());
    drop(lease);
    let scan = read_records(root);
    assert!(scan.records.is_empty());
    assert_eq!(scan.warnings.len(), 1);
    assert!(remove_record(root, &first.generation).is_err());
    assert!(write_record(root, &record()).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"{");
}

#[test]
fn recovery_process_unavailable_lock_preserves_legacy_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let path = root.join("unsaved.json");
    let bytes = serde_json::to_vec(&record()).unwrap();
    fs::write(&path, &bytes).unwrap();
    fs::create_dir(root.join("unsaved.lock")).unwrap();
    let scan = read_records(root);
    assert!(scan.records.is_empty());
    assert_eq!(scan.warnings.len(), 1);
    assert!(write_record(root, &record()).is_err());
    assert_eq!(fs::read(path).unwrap(), bytes);
}

#[test]
fn recovery_process_missing_record_allows_cleanup_but_cannot_be_restored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut lease = write_record(root, &record()).unwrap();
    let generation = lease.generation().clone();
    fs::remove_file(root.join("unsaved.json")).unwrap();
    lease.remove_record().unwrap();
    drop(lease);
    remove_record(root, &generation).unwrap();
    assert!(generation.claim(root).is_err());
}
