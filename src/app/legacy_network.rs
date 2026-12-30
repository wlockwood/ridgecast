//! Startup network selection, including the legacy workspace-file fallback.
use crate::graph::routing::MeshNetwork;
use std::{path::PathBuf, sync::atomic::AtomicBool};

type StartupNetwork = (
    PathBuf,
    MeshNetwork,
    bool,
    crate::network_file::NetworkRevision,
);

/// Reopens the network the previous run left open, falling back to the legacy
/// working-directory defaults when no remembered file survives.
///
/// Only the newest surviving recent entry is considered. Falling through to an
/// older entry, or to `network.yaml`, would silently open a different network
/// than the one the title bar showed last time.
pub(super) fn load_startup(
    recent: &[PathBuf],
    legacy: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Option<StartupNetwork>, String> {
    let remembered = recent
        .iter()
        .find(|path| std::fs::metadata(path).is_ok_and(|metadata| metadata.is_file()));
    match remembered {
        // An admin file requires an explicit Open or Recent Networks action
        // and host confirmation. Do not reopen a different project silently.
        Some(path) if crate::network_file::is_online_admin_path(path) => Ok(None),
        Some(path) => {
            let (mesh, migrated, revision) = crate::network_file::read_network_versioned(
                path,
                cancel,
                &crate::path_safety::refuse_remote_reference,
            )?;
            Ok(Some((path.clone(), mesh, migrated, revision)))
        }
        None => load_default(legacy, cancel),
    }
}

/// Opens the most recently modified readable file among `paths`; the `bool` is whether the file
/// was migrated from an older format.
///
/// A corrupt newer file falls through to an older valid one. Errors are returned (joined) only
/// when every existing candidate failed; `Ok(None)` means none existed.
pub(super) fn load_default(
    paths: &[PathBuf],
    cancel: &AtomicBool,
) -> Result<Option<StartupNetwork>, String> {
    let mut candidates: Vec<_> = paths
        .iter()
        .filter_map(|path| {
            let metadata = std::fs::metadata(path).ok()?;
            metadata
                .is_file()
                .then(|| (metadata.modified().ok(), path.clone()))
        })
        .collect();
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.0));
    let mut errors = Vec::new();
    for (_, path) in candidates {
        match crate::network_file::read_network_versioned(
            &path,
            cancel,
            &crate::path_safety::refuse_remote_reference,
        ) {
            Ok((mesh, migrated, revision)) => return Ok(Some((path, mesh, migrated, revision))),
            Err(error) => errors.push(error),
        }
    }
    if errors.is_empty() {
        Ok(None)
    } else {
        Err(errors.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    fn write(path: &Path, frequency_mhz: f64) {
        let mut state = MeshNetwork::new().to_state();
        state.frequency_mhz = frequency_mhz;
        crate::network_file::write_network_file(path, &state).unwrap();
    }

    #[test]
    fn remembered_network_is_reopened_instead_of_the_working_directory_default() {
        let directory = tempfile::tempdir().unwrap();
        let remembered = directory.path().join("cascades.yaml");
        let legacy = directory.path().join("network.yaml");
        write(&remembered, 146.52);
        write(&legacy, 446.0);
        let (path, mesh, _, _) = load_startup(
            std::slice::from_ref(&remembered),
            &[legacy],
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(path, remembered);
        assert_eq!(mesh.frequency_mhz, 146.52);
    }

    #[test]
    fn recently_used_admin_files_require_an_explicit_open() {
        let directory = tempfile::tempdir().unwrap();
        let admin = directory.path().join("private.ridgecast-online");
        let older = directory.path().join("older.yaml");
        std::fs::write(&admin, "private admin file").unwrap();
        write(&older, 146.52);
        assert!(
            load_startup(&[admin, older], &[], &AtomicBool::new(false))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn missing_remembered_entries_are_skipped_in_order() {
        let directory = tempfile::tempdir().unwrap();
        let moved = directory.path().join("moved.yaml");
        let surviving = directory.path().join("surviving.yaml");
        write(&surviving, 146.52);
        let (path, _, _, _) = load_startup(
            &[moved, surviving.clone()],
            &[directory.path().join("network.yaml")],
            &AtomicBool::new(false),
        )
        .unwrap()
        .unwrap();
        assert_eq!(path, surviving);
    }

    #[test]
    fn unreadable_remembered_network_is_reported_rather_than_replaced() {
        let directory = tempfile::tempdir().unwrap();
        let remembered = directory.path().join("corrupt.yaml");
        let legacy = directory.path().join("network.yaml");
        std::fs::write(&remembered, "not valid YAML: [").unwrap();
        write(&legacy, 446.0);
        assert!(load_startup(&[remembered], &[legacy], &AtomicBool::new(false)).is_err());
    }

    #[test]
    fn working_directory_default_still_opens_on_a_first_run() {
        let directory = tempfile::tempdir().unwrap();
        let legacy = directory.path().join("network.yaml");
        write(&legacy, 446.0);
        let (path, _, _, _) =
            load_startup(&[], std::slice::from_ref(&legacy), &AtomicBool::new(false))
                .unwrap()
                .unwrap();
        assert_eq!(path, legacy);
    }

    #[test]
    fn nothing_remembered_and_no_default_starts_empty() {
        let directory = tempfile::tempdir().unwrap();
        assert!(
            load_startup(
                &[directory.path().join("gone.yaml")],
                &[directory.path().join("network.yaml")],
                &AtomicBool::new(false),
            )
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn newest_successful_default_save_wins_over_encoding_preference() {
        let directory = tempfile::tempdir().unwrap();
        let yaml = directory.path().join("network.yaml");
        let json = directory.path().join("network.json");
        let old = MeshNetwork::new().to_state();
        crate::network_file::write_network_file(&yaml, &old).unwrap();
        let earlier = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(100);
        std::fs::File::options()
            .write(true)
            .open(&yaml)
            .unwrap()
            .set_modified(earlier)
            .unwrap();
        let mut newer = old.clone();
        newer.frequency_mhz += 1.0;
        crate::network_file::write_network_file(&json, &newer).unwrap();
        let (path, mesh, _, _) = load_default(&[yaml, json.clone()], &AtomicBool::new(false))
            .unwrap()
            .unwrap();
        assert_eq!(path, json);
        assert_eq!(mesh.frequency_mhz, newer.frequency_mhz);
    }
    #[test]
    fn corrupt_latest_candidate_does_not_hide_valid_older_data() {
        let directory = tempfile::tempdir().unwrap();
        let yaml = directory.path().join("network.yaml");
        let json = directory.path().join("network.json");
        crate::network_file::write_network_file(&yaml, &MeshNetwork::new().to_state()).unwrap();
        std::fs::write(&json, "not valid JSON").unwrap();
        assert_eq!(
            load_default(&[yaml.clone(), json.clone()], &AtomicBool::new(false))
                .unwrap()
                .unwrap()
                .0,
            yaml
        );
        assert!(load_default(&[json], &AtomicBool::new(false)).is_err());
    }
}
