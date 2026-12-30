//! Cooperative export cancellation and atomic publication, shared by desktop exporters.
use std::io::{self, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Cancellation handle shared between the UI and an export worker.
///
/// `flag` follows the download-tracker task convention: 1 means keep going and any
/// other value means canceled, so it can be handed to the same cancellation plumbing.
#[derive(Clone)]
pub struct ExportControl {
    pub flag: Arc<AtomicU64>,
}
impl Default for ExportControl {
    fn default() -> Self {
        Self {
            flag: Arc::new(AtomicU64::new(1)),
        }
    }
}
impl ExportControl {
    pub fn cancel(&self) {
        self.flag.store(0, Ordering::Relaxed);
    }
    pub fn canceled(&self) -> bool {
        self.flag.load(Ordering::Relaxed) != 1
    }
    pub fn check(&self) -> Result<(), String> {
        if self.canceled() {
            Err("Export canceled.".into())
        } else {
            Ok(())
        }
    }
    /// Encode into the destination directory, then atomically replace only a complete file.
    ///
    /// The staging file lives beside `destination` (same filesystem, so the rename is
    /// atomic) and is removed on any error or cancel, leaving a previous file intact.
    /// `encode` runs on the calling thread, which must therefore be a worker.
    pub fn publish(
        &self,
        destination: &Path,
        encode: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        self.publish_file(destination, true, encode)
    }

    /// With overwrite disabled, another writer may claim the destination during
    /// encoding. Enforce the choice again at publication, after the final cancel check.
    pub(crate) fn publish_file(
        &self,
        destination: &Path,
        overwrite: bool,
        encode: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<(), String> {
        self.check()?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let suffix = destination
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| format!(".{ext}"))
            .unwrap_or_default();
        let staged = tempfile::Builder::new()
            .prefix(".ridgecast-export-")
            .suffix(&suffix)
            .tempfile_in(parent)
            .map_err(|error| error.to_string())?;
        encode(staged.path())?;
        self.check()?;
        if overwrite {
            staged.persist(destination)
        } else {
            staged.persist_noclobber(destination)
        }
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    /// Encode a complete output group in a private directory, then replace each
    /// directory entry atomically. Existing symlinks are refused; hardlinked files
    /// are replaced without modifying their other names. With `overwrite == false`,
    /// publication itself refuses existing entries, including dangling symlinks and
    /// files created after the initial check. An ordinary error/cancel restores all
    /// earlier outputs; this is not a crash-atomic multi-file filesystem transaction.
    /// Blocking I/O: call on a worker.
    pub fn publish_group(
        &self,
        output_dir: &Path,
        planned: &[PathBuf],
        overwrite: bool,
        encode: impl FnOnce(&Path) -> Result<(), String>,
    ) -> Result<Vec<PathBuf>, String> {
        self.check()?;
        let mut names = std::collections::HashSet::new();
        for destination in planned {
            if destination.parent() != Some(output_dir)
                || !names.insert(destination.file_name().ok_or("Invalid export filename")?)
            {
                return Err("Export destinations must be unique files in output_dir.".into());
            }
            match destination.symlink_metadata() {
                Ok(_) if !overwrite => {
                    return Err(format!(
                        "{} already exists. Pass overwrite: true to replace it.",
                        destination.display()
                    ));
                }
                Ok(metadata) if !metadata.is_file() => {
                    return Err(format!(
                        "{} is not an ordinary file; linked or directory destinations are refused.",
                        destination.display()
                    ));
                }
                Ok(_) => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(format!("Cannot inspect {}: {error}", destination.display()));
                }
            }
        }
        std::fs::create_dir_all(output_dir).map_err(|error| error.to_string())?;
        let stage = tempfile::Builder::new()
            .prefix(".ridgecast-export-group-")
            .tempdir_in(output_dir)
            .map_err(|error| error.to_string())?;
        encode(stage.path())?;
        self.check()?;

        // Back up all previous bytes before publishing anything. Copies never
        // truncate a final filename, and recovery also replaces directory entries.
        let backup_dir = tempfile::Builder::new()
            .prefix(".ridgecast-export-backup-")
            .tempdir_in(output_dir)
            .map_err(|error| error.to_string())?;
        let mut backups = Vec::with_capacity(planned.len());
        for destination in planned {
            self.check()?;
            let backup = if overwrite {
                match destination.symlink_metadata() {
                    Ok(metadata) if metadata.is_file() => {
                        let backup = backup_dir
                            .path()
                            .join(destination.file_name().ok_or("Invalid export filename")?);
                        let mut input =
                            std::fs::File::open(destination).map_err(|error| error.to_string())?;
                        let mut output = self.writer(
                            std::fs::File::create(&backup).map_err(|error| error.to_string())?,
                        );
                        io::copy(&mut input, &mut output).map_err(|error| error.to_string())?;
                        Some(backup)
                    }
                    Ok(_) => {
                        return Err(format!(
                            "{} is not an ordinary file.",
                            destination.display()
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                    Err(error) => return Err(error.to_string()),
                }
            } else {
                None
            };
            backups.push(backup);
        }

        let mut published = 0;
        let publication = (|| {
            for destination in planned {
                self.check()?;
                let source = stage
                    .path()
                    .join(destination.file_name().ok_or("Invalid export filename")?);
                let staged =
                    tempfile::TempPath::try_from_path(source).map_err(|error| error.to_string())?;
                if overwrite {
                    staged.persist(destination)
                } else {
                    staged.persist_noclobber(destination)
                }
                .map_err(|error| format!("Cannot publish {}: {error}", destination.display()))?;
                published += 1;
            }
            self.check()
        })();
        if let Err(error) = publication {
            let mut recovery_errors = Vec::new();
            for index in (0..published).rev() {
                let destination = &planned[index];
                let recovery = if let Some(backup) = &backups[index] {
                    // Leave a failed recovery's backup intact for manual recovery.
                    std::fs::rename(backup, destination)
                } else {
                    std::fs::remove_file(destination)
                };
                if let Err(recovery) = recovery {
                    recovery_errors.push(format!("{}: {recovery}", destination.display()));
                }
            }
            return Err(if recovery_errors.is_empty() {
                error
            } else {
                let retained = backup_dir.keep();
                format!(
                    "{error} Previous-output recovery failed: {}. Backups retained in {}",
                    recovery_errors.join("; "),
                    retained.display()
                )
            });
        }
        Ok(planned.to_vec())
    }
    /// Wraps `inner` so an encoder that writes in bulk notices cancellation.
    pub fn writer<W>(&self, inner: W) -> CancelWriter<W> {
        CancelWriter {
            inner,
            control: self.clone(),
        }
    }
}

/// A writer that fails with an I/O error once its export is canceled. Each `write`
/// takes at most 64 KiB, so even a single huge buffer is cancel-checked between chunks
/// by `write_all`.
pub struct CancelWriter<W> {
    inner: W,
    control: ExportControl,
}
impl<W: Write> Write for CancelWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.control.check().map_err(io::Error::other)?;
        self.inner.write(&bytes[..bytes.len().min(64 * 1024)])
    }
    fn flush(&mut self) -> io::Result<()> {
        self.control.check().map_err(io::Error::other)?;
        self.inner.flush()
    }
}
impl<W: Seek> Seek for CancelWriter<W> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.control.check().map_err(io::Error::other)?;
        self.inner.seek(position)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn late_destination_creation_does_not_lose_the_other_writers_file() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("links.csv");
        let result = super::ExportControl::default().publish_file(&dest, false, |temporary| {
            std::fs::write(temporary, b"staged").unwrap();
            std::fs::write(&dest, b"other writer").unwrap();
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(dest).unwrap(), b"other writer");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    use super::*;
    #[test]
    fn group_no_overwrite_is_atomic_and_rolls_back_earlier_publications() {
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.geojson");
        let competitor = directory.path().join("second.tfw");
        let planned = vec![first.clone(), competitor.clone()];
        let error = ExportControl::default()
            .publish_group(directory.path(), &planned, false, |stage| {
                std::fs::write(stage.join("first.geojson"), b"new first").unwrap();
                std::fs::write(stage.join("second.tfw"), b"new second").unwrap();
                // The preflight saw no output, but another writer wins before publication.
                std::fs::write(&competitor, b"competing writer").unwrap();
                Ok(())
            })
            .unwrap_err();
        assert!(error.contains("Cannot publish"), "{error}");
        assert!(!first.exists());
        assert_eq!(std::fs::read(&competitor).unwrap(), b"competing writer");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn failed_later_group_publication_restores_previous_outputs() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let first = directory.path().join("first.geojson");
        let second = directory.path().join("second.tfw");
        std::fs::write(&first, b"previous first").unwrap();
        std::fs::write(&second, b"previous second").unwrap();
        // Permit backup reads, but deny replacement of the second entry.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&second)
            .unwrap();
        let error = ExportControl::default()
            .publish_group(
                directory.path(),
                &[first.clone(), second.clone()],
                true,
                |stage| {
                    std::fs::write(stage.join("first.geojson"), b"new first").unwrap();
                    std::fs::write(stage.join("second.tfw"), b"new second").unwrap();
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(error.contains("Cannot publish"), "{error}");
        assert_eq!(std::fs::read(&first).unwrap(), b"previous first");
        assert_eq!(std::fs::read(&second).unwrap(), b"previous second");
        drop(lock);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 2);
    }

    #[test]
    fn cancel_during_encoding_keeps_previous_destination_and_cleans_staging() {
        let directory = tempfile::tempdir().unwrap();
        let destination = directory.path().join("image.png");
        std::fs::write(&destination, b"previous").unwrap();
        let job = ExportControl::default();
        assert!(
            job.publish(&destination, |temporary| {
                std::fs::write(temporary, b"partial").unwrap();
                job.cancel();
                Ok(())
            })
            .is_err()
        );
        assert_eq!(std::fs::read(&destination).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }
    #[test]
    fn canceled_writer_stops_future_encoding_batches() {
        let job = ExportControl::default();
        let mut out = job.writer(Vec::new());
        out.write_all(b"first").unwrap();
        job.cancel();
        assert!(out.write_all(b"second").is_err());
    }
}
