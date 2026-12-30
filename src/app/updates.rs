//! Update discovery and staging run outside the event loop.
use crate::app::ui::window_layout;
use crate::update::{StagedUpdate, UpdateProgress, UpdateRequest, VerifiedRelease};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// Result of one background updater job; polled on the UI thread by `poll_reply`.
enum Reply {
    Discarded,
    Status(Option<String>),
    Discovered(Option<VerifiedRelease>),
    Staged(Box<StagedUpdate>),
    Queued,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JobKind {
    ReadStatus,
    Discover,
    Download,
    Discard,
    Install,
}

impl JobKind {
    fn cancelable(self) -> bool {
        matches!(self, Self::Discover | Self::Download)
    }

    fn phase(self) -> &'static str {
        match self {
            Self::ReadStatus => "Reading installer status…",
            Self::Discover => "Checking signed releases…",
            Self::Download => "Connecting to the release server…",
            Self::Discard => "Discarding staged update…",
            Self::Install => "Preparing the installer…",
        }
    }
}

type Progress = Arc<Mutex<Option<UpdateProgress>>>;

struct UpdateJob {
    kind: JobKind,
    control: crate::export_job::ExportControl,
    progress: Progress,
    receiver: mpsc::Receiver<Result<Reply, String>>,
}
#[derive(Default)]
pub(crate) struct UpdaterUi {
    pub open: bool,
    pub(crate) installing: bool,
    status_loaded: bool,
    include_prereleases: bool,
    message: String,
    release: Option<VerifiedRelease>,
    staged: Option<StagedUpdate>,
    job: Option<UpdateJob>,
}
impl Drop for UpdaterUi {
    fn drop(&mut self) {
        let staged = self.staged.take();
        let job = self.job.take();
        if let Some(job) = &job {
            job.control.cancel();
        }
        if staged.is_some() || job.is_some() {
            std::thread::spawn(move || {
                drop(job); // A queued reply may itself own a large temporary payload.
                if let Some(staged) = staged {
                    let _ = staged.root.close();
                }
            });
        }
    }
}
impl UpdaterUi {
    /// Non-blocking check of the worker's result. A successful discovery or staging that was
    /// canceled meanwhile is dropped on a thread (staging can own gigabytes) and reported as an
    /// error; other replies, such as `Queued`, are kept so cancel cannot undo an installation.
    fn poll_reply(&mut self) -> Option<Result<Reply, String>> {
        let job = self.job.as_ref()?;
        let reply = match job.receiver.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err("Update worker ended unexpectedly.".into())
            }
            Err(mpsc::TryRecvError::Empty) => return None,
        };
        let canceled = job.kind.cancelable() && job.control.canceled();
        self.job = None;
        if canceled && matches!(&reply, Ok(Reply::Discovered(_) | Reply::Staged(_))) {
            // A successful staged reply can own gigabytes of temporary files.
            std::thread::spawn(move || drop(reply));
            Some(Err(
                "Update work canceled; its queued result was discarded.".into(),
            ))
        } else {
            Some(reply)
        }
    }
    /// Runs `work` on a new thread and replaces `self.job`; callers spawn only when no job is
    /// active. Requests a repaint when the result is ready.
    fn spawn(
        &mut self,
        ctx: &egui::Context,
        offline: bool,
        kind: JobKind,
        work: impl FnOnce(UpdateRequest, &mut dyn FnMut(UpdateProgress)) -> Result<Reply, String>
        + Send
        + 'static,
    ) {
        let control = crate::export_job::ExportControl::default();
        let request = UpdateRequest::new(offline, self.include_prereleases, control.clone());
        let (tx, rx) = mpsc::channel();
        let progress: Progress = Arc::new(Mutex::new(None));
        let worker_progress = progress.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut last = None::<Instant>;
            let mut report = |value| {
                if matches!(value, UpdateProgress::VerifyingAndStaging)
                    || last.is_none_or(|at| at.elapsed() >= Duration::from_millis(100))
                {
                    *worker_progress
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()) = Some(value);
                    last = Some(Instant::now());
                    ctx.request_repaint();
                }
            };
            let _ = tx.send(work(request, &mut report));
            ctx.request_repaint();
        });
        self.job = Some(UpdateJob {
            kind,
            control,
            progress,
            receiver: rx,
        });
    }
}
impl super::RidgeCastApp {
    /// Hands the staged update to the installer worker after sealing the document and
    /// canceling imports, so nothing authored can be lost once shutdown is queued.
    pub(crate) fn begin_update_installation(&mut self, ctx: &egui::Context) {
        if let Some(staged) = self.updates.staged.take() {
            // Approval applies to the document that was just checked. Reject
            // pending authored imports before launching the installer worker.
            self.network_document.seal_for_shutdown();
            self.vectors.import.cancel();
            self.node_import
                .cancel
                .store(true, std::sync::atomic::Ordering::Relaxed);
            self.updates.installing = true;
            self.updates
                .spawn(ctx, false, JobKind::Install, move |request, _| {
                    request.control.check()?;
                    crate::update::launch_installer(staged).map(|_| Reply::Queued)
                });
        }
    }
    /// Per-frame: starts the one-time helper-status lookup, applies any finished worker reply,
    /// and draws the updates window. Network work happens only on workers; going offline
    /// cancels a running job unless it is already installing.
    pub(crate) fn show_updates(&mut self, ctx: &egui::Context) {
        use crate::engine::download_tracker::DownloadControlState;
        let download_state = self.terrain_manager.download_control_state();
        let offline = download_state == DownloadControlState::Offline;
        let online = download_state == DownloadControlState::Running;
        if !self.updates.status_loaded && self.updates.job.is_none() {
            self.updates.status_loaded = true;
            self.updates.spawn(ctx, false, JobKind::ReadStatus, |_, _| {
                crate::update::last_helper_status().map(Reply::Status)
            });
        }
        if offline
            && let Some(job) = &self.updates.job
            && job.kind.cancelable()
        {
            job.control.cancel();
        }
        let received = self.updates.poll_reply();
        if let Some(reply) = received {
            self.updates.installing = false;
            match reply {
                Ok(Reply::Discarded) => self.updates.message = "Staged update discarded.".into(),
                Ok(Reply::Status(message)) => {
                    if let Some(message) = message {
                        self.updates.message = message;
                    }
                }
                Ok(Reply::Discovered(Some(release))) => {
                    self.updates.message =
                        format!("Version {} is available.", release.manifest().version);
                    self.updates.release = Some(release);
                }
                Ok(Reply::Discovered(None)) => {
                    self.updates.message = "No newer matching release is available.".into();
                    self.updates.release = None;
                }
                Ok(Reply::Staged(staged)) => {
                    self.updates.staged = Some(*staged);
                    self.updates.message="Signature, digest and payload verified. Installation requires closing desktop and MCP.".into();
                }
                Ok(Reply::Queued) => {
                    self.updates.message =
                        "Installation will run after desktop and MCP shut down.".into();
                    self.begin_document_shutdown(ctx);
                }
                Err(error) => self.updates.message = error,
            }
        }
        if self.updates.job.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(250));
        }
        if !self.updates.open || self.document_ui_sealed() {
            return;
        }
        let mut open = true;
        window_layout::fit_to_contents(egui::Window::new("RidgeCast updates").open(&mut open).default_width(520.0), ctx).show(ctx,|ui| window_layout::scrolling_body(ui, |ui| {
            ui.label(format!("Installed version: {}",crate::version::PKG_VERSION));
            ui.label("Update checks happen only when requested. Project files, preferences, caches and working directories are preserved.");
            ui.hyperlink_to("Manual releases",format!("https://github.com/{}/releases",crate::update::REPOSITORY)).on_hover_text("Open the documented RidgeCast release repository for manual portable or installer downloads.");
            let trust=crate::update::bundled_key();
            if let Err(error)=&trust {ui.label(error);}
            if offline {ui.label("Work Offline is enabled.");}
            ui.add_enabled(self.updates.job.is_none(),egui::Checkbox::new(&mut self.updates.include_prereleases,"Include prereleases")).on_hover_text("Include explicitly labeled prereleases when checking versions. Stable releases remain the default.").on_disabled_hover_text("Wait for the update operation to finish before changing the release channel.");
            let disabled_reason = match download_state {
                DownloadControlState::Offline => "Turn off Work Offline to check for or download updates.",
                DownloadControlState::Paused => "Resume downloads to check for or download updates.",
                DownloadControlState::Running => "Wait for the current update work to finish.",
            };
            if ui.add_enabled(trust.is_ok()&&online&&self.updates.job.is_none(),egui::Button::new("Check now")).on_hover_text("Check for a newer, signed version of RidgeCast for this computer.").on_disabled_hover_text(if trust.is_err() { "The update verification key is unavailable; see the message above or use Manual releases." } else { disabled_reason }).clicked() {
                let old_staged=self.updates.staged.take();
                self.updates.message.clear();
                self.updates.spawn(ctx,offline,JobKind::Discover,move |request, _| {
                    if let Some(staged)=old_staged {staged.root.close().map_err(|error|error.to_string())?;}
                    crate::update::discover(&request).map(Reply::Discovered)
                });
            }
            if let Some(release)=self.updates.release.clone() {
                ui.separator();ui.label(&release.manifest().notes);
                if ui.add_enabled(online&&self.updates.job.is_none()&&self.updates.staged.is_none(),egui::Button::new("Download verified update…")).on_hover_text("Download and verify the update. Install it separately when you're ready.").on_disabled_hover_text(if self.updates.staged.is_some() { "Install or discard the staged update first." } else { disabled_reason }).clicked() {
                    self.updates.message.clear();
                    self.updates.spawn(ctx,offline,JobKind::Download,move |request, report|crate::update::download_and_stage_with_progress(&release,&request,report).map(|staged|Reply::Staged(Box::new(staged))));
                }
            }
            if self.updates.staged.is_some() && self.updates.job.is_none() {
                if ui.button("Install after closing RidgeCast").on_hover_text("Start closing RidgeCast and handle unsaved work. Installation waits for RidgeCast and its MCP server to exit.").clicked() {
                    self.request_document_transition(ctx, super::network_document::DocumentTransition::InstallUpdate);
                }
                if ui.button("Discard staged update").on_hover_text("Remove the temporary verified payload on a worker and keep the installed version.").clicked()
                    && let Some(staged)=self.updates.staged.take() {
                        self.updates.spawn(ctx,false,JobKind::Discard,move |_, _| {
                            staged.root.close().map_err(|error|error.to_string())?;
                            Ok(Reply::Discarded)
                        });
                    }
            }
            if let Some(job) = &self.updates.job {
                let canceled = job.control.canceled();
                ui.horizontal(|ui| {
                    ui.spinner();
                    let phase = if canceled { "Canceling update work…" } else { job.kind.phase() };
                    let progress = job.progress.try_lock().ok().and_then(|current| *current);
                    match progress.filter(|_| !canceled) {
                        Some(UpdateProgress::Downloading { received, signed_total }) => {
                            ui.label(format!("Downloading {received} of {signed_total} bytes"));
                        }
                        Some(UpdateProgress::VerifyingAndStaging) => {
                            ui.label("Verifying and staging the signed update…");
                        }
                        None => { ui.label(phase); }
                    }
                    if job.kind.cancelable() && ui.add_enabled(!canceled, egui::Button::new("Cancel update work")).on_disabled_hover_text("The update task is already stopping.")
                        .on_hover_text("Cancel discovery, downloading, or staging. Current app files are preserved.").clicked()
                    {
                        job.control.cancel();
                    }
                });
            }
            if !self.updates.message.is_empty() {ui.separator();ui.label(&self.updates.message);}
        }));
        self.updates.open = open;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancel_after_success_is_queued_rejects_discovery_without_canceling_installation() {
        let control = crate::export_job::ExportControl::default();
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(Reply::Discovered(None))).ok().unwrap();
        control.cancel();
        let mut ui = UpdaterUi::default();
        ui.job.replace(UpdateJob {
            kind: JobKind::Discover,
            control,
            progress: Default::default(),
            receiver,
        });
        assert!(ui.poll_reply().unwrap().err().unwrap().contains("canceled"));
        assert!(ui.job.is_none());
        assert!(ui.release.is_none());

        let control = crate::export_job::ExportControl::default();
        let (sender, receiver) = mpsc::channel();
        sender.send(Ok(Reply::Queued)).ok().unwrap();
        control.cancel();
        ui.job = Some(UpdateJob {
            kind: JobKind::Install,
            control,
            progress: Default::default(),
            receiver,
        });
        assert!(matches!(ui.poll_reply(), Some(Ok(Reply::Queued))));
    }
}
