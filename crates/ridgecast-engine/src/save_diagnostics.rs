//! Evidence for failed saves. Collect only on an I/O worker, never while drawing UI.
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};

#[derive(Debug)]
struct WriteFailure {
    path: PathBuf,
    operation: SaveOperation,
    original: io::Error,
}

impl fmt::Display for WriteFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}): {}",
            self.path.display(),
            self.operation.label(),
            self.original
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveOperation {
    CreateParent,
    CreateTemporary,
    WriteTemporary,
    FlushTemporary,
    ReplaceFile,
    PrepareDirectory,
}

impl SaveOperation {
    fn label(self) -> &'static str {
        match self {
            Self::CreateParent => "create parent directory",
            Self::CreateTemporary => "create temporary file",
            Self::WriteTemporary => "write temporary file",
            Self::FlushTemporary => "flush temporary file",
            Self::ReplaceFile => "replace destination file",
            Self::PrepareDirectory => "prepare cache directory",
        }
    }
}

impl std::error::Error for WriteFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.original)
    }
}

/// Preserve the OS error as a source, including its raw code, while adding the
/// actual destination and the operation that failed. Does not perform probes.
pub(crate) fn contextual_error(
    path: &Path,
    operation: SaveOperation,
    error: io::Error,
) -> io::Error {
    io::Error::new(
        error.kind(),
        WriteFailure {
            path: std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()),
            operation,
            original: error,
        },
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    #[cfg(windows)]
    Locked,
    Space,
    Permission,
    ReadOnly,
    Unavailable,
    InvalidData,
    Unknown,
}

fn cause(error: &io::Error) -> Cause {
    #[cfg(windows)]
    match error.raw_os_error() {
        Some(32 | 33) => return Cause::Locked, // sharing / lock violation
        Some(39 | 112 | 1295) => return Cause::Space, // disk full / disk quota
        Some(19) => return Cause::ReadOnly,    // write-protected media
        Some(15 | 21 | 53 | 67 | 1167) => return Cause::Unavailable,
        _ => {}
    }
    match error.kind() {
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded => Cause::Space,
        io::ErrorKind::PermissionDenied => Cause::Permission,
        io::ErrorKind::ReadOnlyFilesystem => Cause::ReadOnly,
        io::ErrorKind::NotFound
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::NetworkDown
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NotConnected => Cause::Unavailable,
        io::ErrorKind::InvalidData | io::ErrorKind::InvalidInput => Cause::InvalidData,
        _ => Cause::Unknown,
    }
}

impl Cause {
    fn advice(self) -> &'static str {
        match self {
            #[cfg(windows)]
            Self::Locked => {
                "The operating system reported a file lock. Save work in other RidgeCast windows and close them, then retry. An editor, sync tool, or antivirus scanner can also hold the file open."
            }
            Self::Space => {
                "The operating system reported insufficient disk space or an exceeded quota. Free space on the destination drive or check your account quota, then retry."
            }
            Self::Permission => {
                "The operating system denied access. Check the file and folder permissions, read-only attributes, and security software's blocked-app history, then retry."
            }
            Self::ReadOnly => {
                "The destination is on a read-only or write-protected filesystem. Restore write access, then retry."
            }
            Self::Unavailable => {
                "The destination could not be reached or a path component is not a folder. Check that the drive or network share is connected and the path is valid, then retry."
            }
            Self::InvalidData => {
                "The settings or destination could not be prepared for saving. Copy these details when reporting the problem."
            }
            Self::Unknown => {
                "The cause could not be confirmed. Check the findings below and the original error. A temporary lock, security software, or a storage problem may be involved."
            }
        }
    }
}

#[derive(Debug)]
enum Destination {
    File { read_only: bool },
    Directory,
    Missing,
}

#[derive(Debug)]
struct DiskSpace {
    checked_at: PathBuf,
    available: u64,
    total: u64,
}

struct Evidence {
    destination: Result<Destination, String>,
    replacement_lock: Option<Result<bool, String>>,
    space: Result<DiskSpace, String>,
    other_processes: Result<Vec<u32>, String>,
}

fn context(error: &io::Error) -> Option<&WriteFailure> {
    error.get_ref()?.downcast_ref()
}

/// Builds the complete user/clipboard report after a background save fails.
/// Probes are read-only, best effort, and never replace the original error.
pub fn diagnose(error: &io::Error) -> String {
    let path = context(error).map(|failure| failure.path.as_path());
    let destination = path.map_or_else(
        || Err("destination not supplied by this operation".to_owned()),
        |path| match std::fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => Ok(Destination::Directory),
            Ok(metadata) => Ok(Destination::File {
                read_only: metadata.permissions().readonly(),
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Destination::Missing),
            Err(error) => Err(error.to_string()),
        },
    );
    let space = path.map_or_else(
        || Err("destination not supplied by this operation".to_owned()),
        |path| platform::disk_space(path).map_err(|error| error.to_string()),
    );
    let replacement_lock = context(error)
        .filter(|failure| failure.operation == SaveOperation::ReplaceFile)
        .filter(|_| matches!(destination, Ok(Destination::File { .. })))
        .map(|failure| {
            platform::replacement_lock(&failure.path).map_err(|error| error.to_string())
        });
    build_report(
        error,
        &Evidence {
            destination,
            replacement_lock,
            space,
            other_processes: platform::other_processes().map_err(|error| error.to_string()),
        },
    )
}

fn build_report(error: &io::Error, evidence: &Evidence) -> String {
    use std::fmt::Write;
    let failure = context(error);
    let original = failure.map_or(error, |failure| &failure.original);
    let mut report = if cause(original) == Cause::Permission
        && matches!(evidence.replacement_lock, Some(Ok(true)))
    {
        "A file-sharing lock was detected after the save failed. It currently prevents replacing the destination. Save work in other RidgeCast windows and close them, then retry. An editor, sync tool, or antivirus scanner can also hold the file open."
    } else {
        cause(original).advice()
    }.to_owned();
    if let Some(failure) = failure {
        let _ = write!(
            report,
            "\n\nDestination: {}\nFailed operation: {}",
            failure.path.display(),
            failure.operation.label()
        );
    } else {
        report.push_str("\n\nDestination: not supplied by this operation (the failure may have occurred before writing).");
    }
    report.push_str("\n\nChecks taken after the failure:");
    let expects_directory =
        failure.is_some_and(|failure| failure.operation == SaveOperation::PrepareDirectory);
    match &evidence.destination {
        Ok(Destination::File { .. }) if expects_directory => report.push_str("\n• The cache directory path points to a file. Back it up and correct the path before retrying."),
        Ok(Destination::Directory) if expects_directory => report.push_str("\n• This cache folder exists. Folder permissions or a blocked child directory can still prevent preparation."),
        Ok(Destination::File { read_only: true }) => report.push_str("\n• The destination file has its read-only attribute set. Remove that attribute if appropriate, then retry."),
        Ok(Destination::File { read_only: false }) => report.push_str("\n• The destination file is not marked read-only. Folder permissions and locks can still prevent replacement."),
        Ok(Destination::Directory) => report.push_str("\n• The destination is a folder where a file is required. Back up its contents and correct the path before retrying."),
        Ok(Destination::Missing) => report.push_str("\n• The destination does not exist. This is normal for a first save; its parent folder must be writable."),
        Err(error) => { let _ = write!(report, "\n• File attributes could not be checked: {error}"); }
    }
    match &evidence.replacement_lock {
        Some(Ok(true)) => report.push_str("\n• A file-sharing lock blocked replacement access at check time. The check does not identify which program holds the lock."),
        Some(Ok(false)) => report.push_str("\n• No file-sharing lock blocked replacement access at check time. A transient lock or folder permissions may still explain the failure."),
        Some(Err(error)) => { let _ = write!(report, "\n• Replacement access could not be checked: {error}"); }
        None => {}
    }
    match &evidence.space {
        Ok(space) => {
            let _ = write!(
                report,
                "\n• Space available to your account at {}: {:.2} GiB ({} bytes), of {:.2} GiB.",
                space.checked_at.display(),
                space.available as f64 / 1_073_741_824.0,
                space.available,
                space.total as f64 / 1_073_741_824.0
            );
            if space.available < 10 * 1024 * 1024 {
                report.push_str(" Very little space remains (under 10 MiB). This may contribute; the save needs room for a temporary copy as well as the existing file.");
            } else {
                report.push_str(" The drive is not full now; this does not rule out a quota or a change since the failure.");
            }
        }
        Err(error) => {
            let _ = write!(
                report,
                "\n• Available disk space could not be checked: {error}"
            );
        }
    }
    match &evidence.other_processes {
        Ok(pids) if pids.is_empty() => report
            .push_str("\n• No other RidgeCast process was found by executable name at check time."),
        Ok(pids) => {
            let pids: Vec<_> = pids.iter().map(u32::to_string).collect();
            let _ = write!(
                report,
                "\n• Other RidgeCast processes found by executable name (PID): {}. Another copy is a possible contributor, not proof of a lock. Save its work before closing it.",
                pids.join(", ")
            );
        }
        Err(error) => {
            let _ = write!(
                report,
                "\n• Other RidgeCast processes could not be checked: {error}"
            );
        }
    }
    let _ = write!(
        report,
        "\n\nOriginal error: {original}\nError kind: {:?}",
        original.kind()
    );
    if let Some(code) = original.raw_os_error() {
        let _ = write!(report, "\nOS error code: {code}");
    }
    report
}

#[cfg(not(windows))]
mod platform {
    use super::*;
    pub(super) fn replacement_lock(_: &Path) -> io::Result<bool> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "automatic replacement-lock checks are available on Windows",
        ))
    }
    pub(super) fn disk_space(_: &Path) -> io::Result<DiskSpace> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "automatic disk-space checks are available on Windows",
        ))
    }
    pub(super) fn other_processes() -> io::Result<Vec<u32>> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "automatic process checks are available on Windows",
        ))
    }
}

#[cfg(windows)]
#[path = "save_diagnostics_windows.rs"]
mod platform;

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> Evidence {
        Evidence {
            destination: Ok(Destination::File { read_only: false }),
            replacement_lock: None,
            space: Ok(DiskSpace {
                checked_at: PathBuf::from("test-volume"),
                available: 20 * 1024 * 1024,
                total: 1024 * 1024 * 1024,
            }),
            other_processes: Ok(vec![]),
        }
    }

    #[test]
    fn clues_do_not_replace_the_original_cause() {
        let error = contextual_error(
            Path::new("settings.json"),
            SaveOperation::ReplaceFile,
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "original permission failure",
            ),
        );
        let mut checks = evidence();
        checks.space.as_mut().unwrap().available = 1024;
        checks.other_processes = Ok(vec![42]);
        let report = build_report(&error, &checks);
        assert!(report.starts_with("The operating system denied access"));
        assert!(report.contains("under 10 MiB"));
        assert!(report.contains("42"));
        assert!(report.contains("not proof of a lock"));
        assert!(report.contains("original permission failure"));
    }

    #[test]
    fn failed_probes_preserve_original_failure() {
        let error = io::Error::new(io::ErrorKind::InvalidData, "cannot serialize settings");
        let checks = Evidence {
            destination: Err("unavailable".into()),
            replacement_lock: Some(Err("lock check unavailable".into())),
            space: Err("offline drive".into()),
            other_processes: Err("access denied".into()),
        };
        let report = build_report(&error, &checks);
        assert!(report.contains("cannot serialize settings"));
        assert!(report.contains("offline drive"));
        assert!(report.contains("access denied"));
        assert!(report.contains("lock check unavailable"));
        assert!(!report.contains("No other RidgeCast"));
    }

    #[test]
    fn reports_read_only_files_and_directory_destinations() {
        let error = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let mut checks = evidence();
        checks.destination = Ok(Destination::File { read_only: true });
        assert!(build_report(&error, &checks).contains("Remove that attribute"));
        checks.destination = Ok(Destination::Directory);
        assert!(build_report(&error, &checks).contains("folder where a file is required"));
    }

    #[test]
    fn categorizes_portable_io_errors() {
        for (kind, expected) in [
            (io::ErrorKind::StorageFull, Cause::Space),
            (io::ErrorKind::QuotaExceeded, Cause::Space),
            (io::ErrorKind::ReadOnlyFilesystem, Cause::ReadOnly),
            (io::ErrorKind::NotFound, Cause::Unavailable),
            (io::ErrorKind::Other, Cause::Unknown),
        ] {
            assert_eq!(cause(&io::Error::new(kind, "test")), expected);
        }
    }

    #[cfg(windows)]
    #[test]
    fn distinguishes_windows_locks_from_permissions_and_disk_exhaustion() {
        for (code, expected) in [
            (32, Cause::Locked),
            (33, Cause::Locked),
            (5, Cause::Permission),
            (112, Cause::Space),
            (1295, Cause::Space),
            (19, Cause::ReadOnly),
            (21, Cause::Unavailable),
        ] {
            let error = contextual_error(
                Path::new("settings.json"),
                SaveOperation::ReplaceFile,
                io::Error::from_raw_os_error(code),
            );
            assert_eq!(cause(&context(&error).unwrap().original), expected);
            assert!(build_report(&error, &evidence()).contains(&format!("OS error code: {code}")));
        }
    }

    #[test]
    fn actual_directory_failure_report_names_destination_and_operation() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        std::fs::create_dir(&path).unwrap();
        let error =
            crate::shared_config::write_settings_atomically(&path, b"new settings").unwrap_err();
        let report = diagnose(&error);
        assert!(report.contains(&path.display().to_string()));
        assert!(report.contains("replace destination file"));
        assert!(report.contains("folder where a file is required"));
        assert!(path.is_dir());
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn cache_preparation_reports_the_blocked_subdirectory() {
        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("landcover");
        std::fs::write(&blocked, "keep this file").unwrap();
        let layout = crate::shared_config::CacheLayout::resolve(Some(root.path()));
        let error = layout.prepare_directories().unwrap_err();
        let report = diagnose(&error);
        assert!(report.contains(&blocked.display().to_string()));
        assert!(report.contains("prepare cache directory"));
        assert!(report.contains("cache directory path points to a file"));
        assert!(!report.contains("folder where a file is required"));
        assert_eq!(std::fs::read_to_string(blocked).unwrap(), "keep this file");
    }

    #[cfg(windows)]
    #[test]
    fn actual_file_lock_is_reported_without_losing_previous_settings() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        std::fs::write(&path, "previous settings").unwrap();
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&path)
            .unwrap(); // FILE_SHARE_READ, without FILE_SHARE_DELETE
        let error =
            crate::shared_config::write_settings_atomically(&path, b"new settings").unwrap_err();
        let report = diagnose(&error);
        assert!(
            report.starts_with("A file-sharing lock was detected"),
            "{report}"
        );
        assert!(report.contains("replace destination file"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "previous settings");
        drop(locked);
        assert!(!platform::replacement_lock(&path).unwrap());
        crate::shared_config::write_settings_atomically(&path, b"new settings").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "new settings");
    }
}
