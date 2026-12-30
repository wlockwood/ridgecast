//! Native file choices queued away from the UI thread.

use eframe::egui;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

/// A menu action that needs a native file dialog (or, for the guides, only a document lookup).
#[derive(Clone, Copy, Debug)]
pub(crate) enum FileCommand {
    MergeNetwork,
    RadioMobileUnits,
    RadioMobileCoverage,
    LegacyTerrain,
    ExportLinks,
    ExportChirp,
    OpenCoverage,
    SaveCoverage,
    UserGuide,
    GettingStarted,
    Glossary,
}

impl FileCommand {
    pub(crate) fn imports_into_network(self) -> bool {
        matches!(
            self,
            Self::MergeNetwork | Self::RadioMobileUnits | Self::RadioMobileCoverage
        )
    }
}

pub(crate) struct SelectedFile {
    pub(crate) command: FileCommand,
    pub(crate) path: PathBuf,
}
type FileResult = Result<Option<SelectedFile>, String>;
/// Allows one file command at a time, from dialog through the follow-up import/export job.
#[derive(Default)]
pub(crate) struct FileCommandState {
    pub(super) archive: super::coverage_archive::ArchiveState,
    pub(crate) chirp: Option<crate::export_job::ExportControl>,
    /// The dialog worker and the document epoch it was requested under.
    pending: Option<(u64, mpsc::Receiver<FileResult>)>,
    /// Set from the dialog result until the follow-up job drops its `FileCommandCompletion`.
    processing: Arc<AtomicBool>,
}

/// Releases the command gate and wakes the UI even when a worker exits early.
pub(crate) struct FileCommandCompletion {
    processing: Arc<AtomicBool>,
    ctx: egui::Context,
}
impl Drop for FileCommandCompletion {
    fn drop(&mut self) {
        self.processing.store(false, Ordering::Release);
        self.ctx.request_repaint();
    }
}

impl FileCommandState {
    pub(crate) fn is_busy(&self) -> bool {
        self.pending.is_some() || self.processing.load(Ordering::Acquire)
    }
    /// Holds the busy gate for the follow-up job; the returned guard releases it on drop.
    pub(super) fn begin_operation(&mut self, ctx: &egui::Context) -> FileCommandCompletion {
        self.processing.store(true, Ordering::Release);
        FileCommandCompletion {
            processing: self.processing.clone(),
            ctx: ctx.clone(),
        }
    }
    /// Spawns the dialog worker (a no-op while busy). Opening documentation is done on the worker
    /// as well; `LegacyTerrain` also imports the chosen BIL there.
    pub(crate) fn start(
        &mut self,
        command: FileCommand,
        epoch: u64,
        terrain: Arc<crate::engine::terrain::TerrainManager>,
        ctx: &egui::Context,
    ) {
        if self.is_busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some((epoch, rx));
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                let documentation = match command {
                    FileCommand::UserGuide => Some("docs/README.md"),
                    FileCommand::GettingStarted => {
                        Some("docs/tutorials/plan-your-first-network.md")
                    }
                    FileCommand::Glossary => Some("docs/glossary.md"),
                    _ => None,
                };
                if let Some(relative) = documentation {
                    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
                    let executable_directory = executable
                        .parent()
                        .ok_or("Cannot locate the application directory.")?;
                    let workspace = std::env::current_dir().map_err(|error| error.to_string())?;
                    let path = find_documentation(executable_directory, &workspace, relative)?;
                    super::ui::open_path::open_file(&path)?;
                    return Ok(None);
                }
                let picker = rfd::AsyncFileDialog::new();
                let picked = match command {
                    FileCommand::MergeNetwork => pollster::block_on(
                        picker
                            .add_filter("Network files", &["json", "yaml", "yml", "ridgecast"])
                            .pick_file(),
                    ),
                    FileCommand::RadioMobileUnits => pollster::block_on(
                        picker.add_filter("Radio Mobile CSV", &["csv"]).pick_file(),
                    ),
                    FileCommand::RadioMobileCoverage => pollster::block_on(
                        picker
                            .add_filter("Comma-separated site lists", &["txt", "csv"])
                            .pick_file(),
                    ),
                    FileCommand::LegacyTerrain => pollster::block_on(
                        picker
                            .add_filter("Legacy BIL terrain", &["bil", "BIL"])
                            .pick_file(),
                    ),
                    FileCommand::ExportChirp => pollster::block_on(
                        picker
                            .add_filter("CHIRP CSV", &["csv"])
                            .set_file_name("repeaters-experimental.csv")
                            .save_file(),
                    ),
                    FileCommand::ExportLinks => pollster::block_on(
                        picker
                            .add_filter("CSV", &["csv"])
                            .set_file_name("links.csv")
                            .save_file(),
                    ),
                    FileCommand::OpenCoverage => pollster::block_on(
                        picker
                            .add_filter("Portable coverage", &["rccov"])
                            .pick_file(),
                    ),
                    FileCommand::SaveCoverage => pollster::block_on(
                        picker
                            .add_filter("Portable coverage", &["rccov"])
                            .set_file_name("coverage.rccov")
                            .save_file(),
                    ),
                    FileCommand::UserGuide
                    | FileCommand::GettingStarted
                    | FileCommand::Glossary => return Ok(None),
                };
                let Some(picked) = picked else {
                    return Ok(None);
                };
                let path = picked.path().to_path_buf();
                if matches!(command, FileCommand::LegacyTerrain)
                    && !terrain.import_legacy_bil(&path)
                {
                    return Err(format!(
                        "Could not import legacy terrain from {}.",
                        path.display()
                    ));
                }
                Ok(Some(SelectedFile { command, path }))
            })();
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }
    /// Takes a finished dialog result. A choice made under an older document `epoch` is
    /// discarded as `Ok(None)` so it can't be applied to a different network.
    pub(crate) fn poll(&mut self, epoch: u64) -> Option<FileResult> {
        let (requested_epoch, receiver) = self.pending.as_ref()?;
        let result = match receiver.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("File command worker stopped unexpectedly.".into())
            }
        };
        let current = *requested_epoch == epoch;
        self.pending = None;
        Some(if current { result } else { Ok(None) })
    }
}

impl super::RidgeCastApp {
    pub(crate) fn request_menu_file(&mut self, ctx: &egui::Context, command: FileCommand) {
        if self.is_online_network() && command.imports_into_network() {
            return;
        }
        self.menu_files.start(
            command,
            self.network_document.epoch,
            self.terrain_manager.clone(),
            ctx,
        );
    }
    /// Per-frame: dispatches a finished choice to its async import/export, which keeps the
    /// busy gate closed until it completes.
    pub(crate) fn poll_menu_files(&mut self, ctx: &egui::Context) {
        self.poll_coverage_archive();
        if !self.menu_files.processing.load(Ordering::Acquire) {
            self.menu_files.chirp = None;
        }
        if let Some(result) = self.menu_files.poll(self.network_document.epoch) {
            match result {
                Ok(Some(file))
                    if self.is_online_network() && file.command.imports_into_network() => {}
                Ok(Some(file)) => match file.command {
                    FileCommand::OpenCoverage | FileCommand::SaveCoverage => {
                        self.start_coverage_archive(
                            ctx,
                            file.path,
                            matches!(file.command, FileCommand::SaveCoverage),
                        );
                    }
                    FileCommand::MergeNetwork => {
                        let completion = self.menu_files.begin_operation(ctx);
                        self.import_network_file_async(file.path, completion);
                    }
                    FileCommand::RadioMobileUnits => {
                        let completion = self.menu_files.begin_operation(ctx);
                        let raw_stem = file
                            .path
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .unwrap_or_default();
                        let prefix = raw_stem
                            .strip_suffix("_Unit")
                            .or_else(|| raw_stem.strip_suffix("_System"))
                            .or_else(|| raw_stem.strip_suffix("_NetData"))
                            .or_else(|| raw_stem.strip_suffix("_Network"))
                            .unwrap_or(raw_stem);
                        let groups = super::FileImportGroups {
                            target: self.imports.file_import_group_target.clone(),
                            suggested_name: prefix.to_owned(),
                        };
                        self.import_rm_units_async(file.path, groups, completion);
                    }
                    FileCommand::RadioMobileCoverage => {
                        let completion = self.menu_files.begin_operation(ctx);
                        let groups = super::FileImportGroups {
                            target: self.imports.file_import_group_target.clone(),
                            suggested_name: file
                                .path
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or_default()
                                .to_owned(),
                        };
                        self.import_radio_mobile(&file.path, groups, completion);
                    }
                    FileCommand::ExportChirp => {
                        let Some(tx) = self.io_tx.clone() else {
                            return;
                        };
                        let completion = self.menu_files.begin_operation(ctx);
                        let control = crate::export_job::ExportControl::default();
                        self.menu_files.chirp = Some(control.clone());
                        let mesh = self.mesh.analysis_source_snapshot();
                        let spawn = std::thread::Builder::new()
                            .name("chirp-export".into())
                            .spawn(move || {
                                let _completion = completion;
                                let message = match crate::graph::repeater::chirp::write(
                                    &file.path, &mesh, &control,
                                ) {
                                    Ok(n) => super::IoMessage::ChirpExported(file.path, n),
                                    Err(e) => super::IoMessage::ImportError(e),
                                };
                                let _ = tx.send(message);
                            });
                        if let Err(error) = spawn {
                            self.error_dialog = Some(error.to_string());
                        }
                    }
                    FileCommand::ExportLinks => {
                        let completion = self.menu_files.begin_operation(ctx);
                        self.export_links_csv_async(file.path, completion);
                    }
                    FileCommand::LegacyTerrain
                    | FileCommand::UserGuide
                    | FileCommand::GettingStarted
                    | FileCommand::Glossary => {}
                },
                Ok(None) => {}
                Err(error) => self.error_dialog = Some(error),
            }
        }
        if self.menu_files.is_busy() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }
}

/// Locates a bundled doc by searching the executable's directory, then the working directory,
/// then the executable's ancestors (so a `target/debug` build finds the checkout's `docs/`).
pub(crate) fn find_documentation(
    executable_directory: &Path,
    workspace: &Path,
    relative: &str,
) -> Result<PathBuf, String> {
    std::iter::once(executable_directory)
        .chain(std::iter::once(workspace))
        .chain(executable_directory.ancestors().skip(1))
        .map(|directory| directory.join(relative))
        .find(|path| path.is_file())
        .ok_or_else(|| format!("Could not find {relative}. Install the bundled documentation or run RidgeCast from its checkout."))
}

/// Opens a doc in the system viewer from a detached thread; failures go to stderr only.
pub(crate) fn spawn_open_documentation(route: &'static str) {
    std::thread::spawn(move || {
        let executable = std::env::current_exe().ok();
        let workspace = std::env::current_dir().ok();
        if let Some((directory, workspace)) = executable
            .as_ref()
            .and_then(|path| path.parent())
            .zip(workspace.as_deref())
        {
            match find_documentation(directory, workspace, route) {
                Ok(path) => {
                    let _ = super::ui::open_path::open_file(&path);
                }
                Err(error) => eprintln!("{error}"),
            }
        }
    });
}

#[cfg(test)]
mod menu_file_regression_tests {
    use super::*;

    #[test]
    fn menu_file_regression_job_remains_busy_until_worker_finishes() {
        let mut state = FileCommandState::default();
        let completion = state.begin_operation(&egui::Context::default());
        assert!(state.is_busy());
        drop(completion);
        assert!(!state.is_busy());
    }

    #[test]
    fn menu_file_regression_documentation_uses_bundled_files_before_workspace() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("install");
        let workspace = root.path().join("workspace");
        for directory in [&installed, &workspace] {
            std::fs::create_dir_all(directory.join("docs")).unwrap();
            std::fs::write(directory.join("docs/README.md"), "Guide").unwrap();
        }
        assert_eq!(
            find_documentation(&installed, &workspace, "docs/README.md").unwrap(),
            installed.join("docs/README.md")
        );
        assert!(find_documentation(&installed, &workspace, "docs/absent.md").is_err());
    }

    #[test]
    fn menu_file_regression_development_binary_finds_checkout_docs() {
        let root = tempfile::tempdir().unwrap();
        let binary_directory = root.path().join("target/debug");
        std::fs::create_dir_all(&binary_directory).unwrap();
        std::fs::create_dir_all(root.path().join("docs")).unwrap();
        std::fs::write(root.path().join("docs/glossary.md"), "Terms").unwrap();
        assert_eq!(
            find_documentation(
                &binary_directory,
                &root.path().join("empty"),
                "docs/glossary.md"
            )
            .unwrap(),
            root.path().join("docs/glossary.md")
        );
    }

    #[test]
    fn menu_file_regression_cancellation_keeps_the_document() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = FileCommandState {
            pending: Some((7, rx)),
            ..Default::default()
        };
        tx.send(Ok(None)).unwrap();
        assert!(matches!(state.poll(7), Some(Ok(None))));
        assert!(!state.is_busy());
    }

    #[test]
    fn menu_file_regression_old_document_choice_is_discarded() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = FileCommandState {
            pending: Some((7, rx)),
            ..Default::default()
        };
        tx.send(Ok(Some(SelectedFile {
            command: FileCommand::MergeNetwork,
            path: "old.json".into(),
        })))
        .unwrap();
        assert!(matches!(state.poll(8), Some(Ok(None))));
    }

    #[test]
    fn menu_file_regression_failure_is_visible_and_releases_the_job() {
        let (tx, rx) = std::sync::mpsc::channel();
        let mut state = FileCommandState {
            pending: Some((7, rx)),
            ..Default::default()
        };
        tx.send(Err("Cannot import terrain".into())).unwrap();
        assert!(matches!(state.poll(7), Some(Err(message)) if message == "Cannot import terrain"));
        assert!(!state.is_busy());
    }
}
