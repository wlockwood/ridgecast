//! Explicit-save state and independent recovery snapshots.

use super::{
    RidgeCastApp,
    network_document::{NetworkCloseReply, same_document},
};
use crate::network_file::{DiskRevision, NetworkRevision};
use crate::{
    graph::routing::{MeshNetwork, MeshState},
    network_recovery::{
        RecoveryFailure, RecoveryGeneration, RecoveryLease, RecoveryRecord, ScannedRecovery,
    },
};
use eframe::egui;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

/// Worker-side: resolves referenced layers and rasters (relative to the original project path) in
/// both the live and saved states, then builds the mesh. Missing files stay relinkable errors.
fn prepare_recovery(
    mut record: RecoveryRecord,
    cancel: &AtomicBool,
) -> Result<(RecoveryRecord, MeshNetwork), String> {
    let project = record
        .original_path
        .clone()
        .unwrap_or_else(|| "network.yaml".into());
    for state in std::iter::once(&mut record.state).chain(record.saved_state.iter_mut()) {
        let config = &mut Arc::make_mut(state).config;
        for layer in &mut config.vector_overlays {
            layer.resolve_reference(&project, cancel)?;
        }
        crate::network_file::resolve_workspace_worldcover(
            config,
            &project,
            &crate::path_safety::refuse_remote_reference,
        )?;
    }
    let mesh = MeshNetwork::from_state((*record.state).clone());
    Ok((record, mesh))
}

/// The graph and node profiles are shared; conversion and serialization happen
/// on a worker, avoiding dense computed-link clones in the event loop.
pub(crate) struct DocumentCapture(MeshNetwork);
impl DocumentCapture {
    /// Alternative preparation and save must see identical authored settings.
    pub(crate) fn into_alternative_source(self) -> MeshNetwork {
        self.0
    }
    pub(crate) fn authored_state(self) -> Arc<MeshState> {
        let mesh = self.0;
        Arc::new(MeshState {
            schema_version: Default::default(),
            extensions: mesh.config.file_extensions.clone(),
            nodes: mesh.nodes().cloned().collect(),
            links: Vec::new(),
            systems: mesh.systems.as_ref().clone(),
            groups: mesh.groups.as_ref().clone(),
            frequency_mhz: mesh.frequency_mhz,
            config: mesh.config.clone(),
            next_node_id: mesh.next_node_id,
            coverage_hex_resolution_m: None,
            coverage_range_m: None,
            links_inputs: None,
            network_link_cache: None,
        })
    }
}

/// Shared with recovery workers. `active` is cleared on retire/shutdown; `revision` is the
/// newest document revision, so writes from older captures are dropped.
struct RecoveryLifetime {
    active: AtomicBool,
    revision: AtomicU64,
    leases: Mutex<Vec<RecoveryLease>>,
}
impl Default for RecoveryLifetime {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(true),
            revision: AtomicU64::new(0),
            leases: Mutex::default(),
        }
    }
}

impl RecoveryLifetime {
    /// Keep the previous checkpoint across Save As until its replacement has
    /// succeeded or assessment confirms that no edits need saving.
    fn persist(
        &self,
        root: &std::path::Path,
        record: &RecoveryRecord,
        revision: u64,
        dirty: bool,
    ) -> Option<Result<(), RecoveryFailure>> {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        let current = || {
            self.active.load(Ordering::SeqCst) && self.revision.load(Ordering::SeqCst) == revision
        };
        if !current() {
            return None;
        }
        let result = (|| {
            if dirty {
                if let Some(index) = leases
                    .iter()
                    .position(|lease| lease.generation().document_id() == record.document_id)
                {
                    let result = leases[index].write_record_if(record, current);
                    if matches!(result, Err(RecoveryFailure::OwnershipLost(_))) {
                        leases.swap_remove(index);
                    }
                    result?;
                } else {
                    let mut lease = RecoveryLease::acquire(root, &record.document_id)?;
                    lease.write_record_if(record, current)?;
                    leases.push(lease);
                }
            }
            for index in (0..leases.len()).rev() {
                if !dirty || leases[index].generation().document_id() != record.document_id {
                    Self::remove(&mut leases[index], current)?;
                    leases.swap_remove(index);
                }
            }
            Ok(())
        })();
        match result {
            Err(RecoveryFailure::Superseded) => None,
            result => Some(result),
        }
    }

    /// An external replacement does not belong to this document. Leave it
    /// intact and release the obsolete lease, including during shutdown.
    fn remove(
        lease: &mut RecoveryLease,
        current: impl FnOnce() -> bool,
    ) -> Result<(), RecoveryFailure> {
        match lease.remove_record_if(current) {
            Err(RecoveryFailure::OwnershipLost(message)) => {
                eprintln!("Recovery warning: {message}");
                Ok(())
            }
            result => result,
        }
    }

    /// A canceled shutdown keeps its leases. Retiring a document hands any
    /// failed deletions back to the user with the exact retry generation.
    fn cleanup(&self, mut failed: impl FnMut(RecoveryGeneration, String)) {
        let mut leases = self.leases.lock().unwrap_or_else(|e| e.into_inner());
        leases.retain_mut(|lease| match Self::remove(lease, || true) {
            Ok(()) => false,
            Err(error) => {
                failed(lease.generation().clone(), error.into());
                true
            }
        });
    }
}

/// Worker results delivered to `poll_document_save` over `recovery_rx`.
enum RecoveryReply {
    Finished {
        epoch: u64,
        revision: u64,
        at: Option<u64>,
        result: Result<(), RecoveryFailure>,
    },
    Scanned(std::sync::Weak<()>, crate::network_recovery::RecoveryScan),
    Discarded {
        generation: RecoveryGeneration,
        result: Result<(), String>,
    },
}
/// Result of comparing a captured document with the saved baseline, tagged with the
/// `(epoch, revision)` it was taken at so stale results can be ignored.
struct Assessment {
    cache_revision: u64,
    epoch: u64,
    revision: u64,
    state: Arc<MeshState>,
    dirty: bool,
}

#[derive(Debug)]
pub(super) enum SaveError {
    Changed {
        path: PathBuf,
        observed: DiskRevision,
    },
    Failed(String),
}
impl From<String> for SaveError {
    fn from(message: String) -> Self {
        Self::Failed(message)
    }
}

struct SavedProject {
    path: PathBuf,
    authored: Arc<MeshState>,
    revision: NetworkRevision,
}
struct SaveReply {
    epoch: u64,
    write_id: u64,
    result: Result<Option<SavedProject>, SaveError>,
}
enum SaveTarget {
    Current,
    Choose,
    Copy(PathBuf),
    Overwrite(PathBuf, DiskRevision),
}

impl SaveTarget {
    /// Worker-only. A selected alias of the open file needs the same protection
    /// as Ctrl+S. A previous recovery format has no digest and must ask first.
    fn expected_revision(
        &self,
        path: &std::path::Path,
        current: Option<&std::path::Path>,
        revision: Option<NetworkRevision>,
    ) -> Result<DiskRevision, SaveError> {
        use super::network_document::absolute_network_path;
        if let Self::Overwrite(_, observed) = self {
            return Ok(*observed);
        }
        let same_path = |other: &std::path::Path| {
            other == path
                || absolute_network_path(other.into()) == absolute_network_path(path.into())
        };
        if let Self::Copy(original) = self
            && same_path(original)
        {
            return Err(SaveError::Failed(
                "Choose a different file for Save Copy.".into(),
            ));
        }
        if current.is_some_and(|current| matches!(self, Self::Current) || same_path(current)) {
            return match revision {
                Some(revision) => Ok(DiskRevision::Present(revision)),
                None => Err(SaveError::Changed {
                    observed: crate::network_file::disk_revision(path)?,
                    path: path.to_path_buf(),
                }),
            };
        }
        Ok(crate::network_file::disk_revision(path)?)
    }
}

/// Save, dirty-tracking and crash-recovery state for the open document.
pub(crate) struct DocumentSaveState {
    pub(crate) dirty: bool,
    pub(crate) error: Option<String>,
    pub(crate) recovery_error: Option<String>,
    pub(crate) recovery_saved_at: Option<u64>,
    pub(crate) recovery_records: Vec<ScannedRecovery>,
    pub(crate) show_recovery: bool,
    saving: Option<mpsc::Receiver<SaveReply>>,
    conflict: Option<(PathBuf, DiskRevision)>,
    pub(crate) shutdown: Option<mpsc::Receiver<Result<(), String>>>,
    pub(crate) staged_nodes: Option<Vec<crate::graph::models::NodeProfile>>,
    pub(crate) source_import_epoch: Option<u64>,
    /// The `(epoch, revision)` last handed to an assessment worker.
    observed: Option<(u64, u64)>,
    cache_revision: u64,
    observed_cache_revision: u64,
    saved_cache_revision: u64,
    saving_cache_revision: u64,
    last_cache_checkpoint: Option<std::time::Instant>,
    assessment: Option<mpsc::Receiver<Assessment>>,
    recovery_id: String,
    lifetime: Arc<RecoveryLifetime>,
    recovery_tx: mpsc::Sender<RecoveryReply>,
    recovery_rx: mpsc::Receiver<RecoveryReply>,
    scan_token: Option<Arc<()>>,
    discarding: Option<String>,
    discard_errors: std::collections::BTreeMap<String, (RecoveryGeneration, String)>,
}
impl Default for DocumentSaveState {
    fn default() -> Self {
        let (recovery_tx, recovery_rx) = mpsc::channel();
        Self {
            dirty: false,
            error: None,
            recovery_error: None,
            recovery_saved_at: None,
            recovery_records: Vec::new(),
            show_recovery: false,
            saving: None,
            conflict: None,
            shutdown: None,
            staged_nodes: None,
            source_import_epoch: None,
            observed: None,
            cache_revision: 0,
            observed_cache_revision: 0,
            saved_cache_revision: 0,
            saving_cache_revision: 0,
            last_cache_checkpoint: None,
            assessment: None,
            recovery_id: crate::network_recovery::new_document_id(),
            lifetime: Arc::new(RecoveryLifetime::default()),
            recovery_tx,
            recovery_rx,
            scan_token: None,
            discarding: None,
            discard_errors: Default::default(),
        }
    }
}
impl DocumentSaveState {
    pub(crate) fn note_link_cache_change(&mut self) {
        self.cache_revision = self.cache_revision.wrapping_add(1);
    }
    fn checkpoint_due(&self, stamp: (u64, u64), now: std::time::Instant) -> bool {
        self.observed != Some(stamp)
            || (self.observed_cache_revision != self.cache_revision
                && self.last_cache_checkpoint.is_none_or(|last| {
                    now.duration_since(last) >= std::time::Duration::from_secs(2)
                }))
    }

    pub(crate) fn is_saving(&self) -> bool {
        self.saving.is_some()
    }
    pub(crate) fn has_save_conflict(&self) -> bool {
        self.conflict.is_some()
    }

    pub(crate) fn has_recovery_entries(&self) -> bool {
        !self.recovery_records.is_empty() || !self.discard_errors.is_empty()
    }

    fn finish_recovery_discard(
        &mut self,
        generation: RecoveryGeneration,
        result: Result<(), String>,
    ) {
        let id = generation.document_id().to_owned();
        if self.discarding.as_ref() == Some(&id) {
            self.discarding = None;
        }
        match result {
            Ok(()) => {
                self.recovery_records
                    .retain(|snapshot| snapshot.record.document_id != id);
                self.discard_errors.remove(&id);
            }
            Err(error) => {
                self.discard_errors.insert(id, (generation, error));
            }
        }
    }

    fn recovery_checkpoint_detail(&self, at: u64) -> String {
        let state = if self.dirty {
            "The project has unsaved changes."
        } else {
            "The project has no unsaved edits. Recovery also keeps calculated data."
        };
        format!(
            "Recovery snapshot from {}. {state}",
            crate::timestamp::format_utc(at / 1000)
        )
    }

    pub(crate) fn status_text(&self) -> &'static str {
        if self.is_saving() {
            "Saving…"
        } else if self.error.is_some() {
            "Save failed"
        } else if self.dirty {
            "Unsaved changes"
        } else {
            "Saved"
        }
    }
    /// Optimistic flag until the next assessment compares against the saved baseline.
    pub(crate) fn mark_changed(&mut self) {
        self.dirty = true;
    }

    /// Invalidate writes before queuing deletion under the same worker lock.
    /// An older pending capture can never recreate a discarded document.
    pub(crate) fn retire_recovery(&mut self) {
        self.lifetime.active.store(false, Ordering::SeqCst);
        let lifetime = self.lifetime.clone();
        let tx = self.recovery_tx.clone();
        std::thread::spawn(move || {
            lifetime.cleanup(|generation, error| {
                let _ = tx.send(RecoveryReply::Discarded {
                    generation,
                    result: Err(error),
                });
            });
        });
    }

    fn activate_saved_copy(&mut self, revision: u64) {
        self.lifetime.revision.store(revision, Ordering::SeqCst);
        self.recovery_id = crate::network_recovery::new_document_id();
    }

    /// Retires the old document's recovery record and starts a fresh identity and lifetime.
    pub(crate) fn new_document(&mut self) {
        self.retire_recovery();
        self.recovery_id = crate::network_recovery::new_document_id();
        self.lifetime = Arc::new(RecoveryLifetime::default());
        self.observed = None;
        self.cache_revision = 0;
        self.observed_cache_revision = 0;
        self.saved_cache_revision = 0;
        self.saving_cache_revision = 0;
        self.last_cache_checkpoint = None;
        self.assessment = None;
        self.dirty = false;
        self.conflict = None;
        self.error = None;
        self.recovery_error = None;
        self.recovery_saved_at = None;
    }
}

impl RidgeCastApp {
    /// True once shutdown or an update install has begun, when document edits must stop.
    pub(crate) fn document_ui_sealed(&self) -> bool {
        self.document_save.shutdown.is_some()
            || self.network_document.allow_close
            || self.updates.installing
    }

    pub(crate) fn show_document_shutdown(&self, ctx: &egui::Context) {
        ctx.request_repaint_after(std::time::Duration::from_millis(100));
        let status = if self.updates.installing {
            "Installing update…"
        } else if self.document_save.shutdown.is_some() {
            "Closing RidgeCast…"
        } else {
            return;
        };
        egui::Modal::new(egui::Id::new("document_shutdown")).show(ctx, |ui| {
            ui.spinner();
            ui.label(status);
        });
    }

    /// Cheap UI-thread snapshot of the document with live UI-owned settings folded into the config.
    /// The expensive conversion and serialization happen later on a worker.
    pub(crate) fn capture_document(&self) -> DocumentCapture {
        let mut mesh = self.mesh.analysis_source_snapshot();
        mesh.config = self.mesh.config.clone();
        mesh.config.coverage_workspace = Some(self.coverage_workspace());
        mesh.config.vector_overlays = self.vectors.overlays.clone();
        mesh.config.coverage_range_m = self.coverage_settings.range_m;
        mesh.config.coverage_hex_resolution_m = self.coverage_settings.hex_resolution_m;
        DocumentCapture(mesh)
    }

    /// Starts an explicit save on a worker (which also hosts the native Save dialog when there is
    /// no path or `save_as`). Ignored while a save or shutdown is in flight.
    pub(crate) fn request_document_save(&mut self, ctx: &egui::Context, save_as: bool) {
        if self.document_save.is_saving() || self.document_save.shutdown.is_some() {
            return;
        }
        if self.is_online_network() {
            if save_as {
                self.request_online_copy(ctx);
            } else {
                self.request_online_save(ctx);
            }
            return;
        }
        if self.document_save.conflict.is_some() {
            return;
        }
        self.save_local_project(
            ctx,
            if save_as {
                SaveTarget::Choose
            } else {
                SaveTarget::Current
            },
        );
    }

    fn save_local_project(&mut self, ctx: &egui::Context, target: SaveTarget) {
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        let capture = self.capture_document();
        let current_path = self.current_network_path.clone();
        let current_revision = self.network_document.disk_revision;
        let path = match &target {
            SaveTarget::Current => current_path.clone(),
            SaveTarget::Overwrite(path, _) => Some(path.clone()),
            SaveTarget::Choose | SaveTarget::Copy(_) => None,
        };
        let name = self
            .current_network_path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "network.yaml".into());
        let epoch = self.network_document.epoch;
        let write_id = super::actions::next_network_write_id();
        self.network_document.begin_explicit_save(write_id);
        self.document_save.error = None;
        let (tx, rx) = mpsc::channel();
        self.document_save.saving = Some(rx);
        self.document_save.saving_cache_revision = self.document_save.cache_revision;
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut state = capture.0.to_state();
            let path = path.or_else(|| {
                pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .set_file_name(&name)
                        .add_filter("Network YAML", &["yaml", "yml"])
                        .add_filter("Network JSON", &["json"])
                        .add_filter("RidgeCast network", &["ridgecast"])
                        .save_file(),
                )
                .map(|f| f.path().to_path_buf())
            });
            let result = path
                .map(|path| {
                    let expected = target.expected_revision(
                        &path,
                        current_path.as_deref(),
                        current_revision,
                    )?;
                    let revision = super::actions::write_network_snapshot_ordered(
                        &path,
                        &state,
                        write_id,
                        Some(expected),
                    )?;
                    state.links.clear();
                    state.network_link_cache = None;
                    Ok(SavedProject {
                        path: super::network_document::absolute_network_path(path),
                        authored: Arc::new(state),
                        revision,
                    })
                })
                .transpose();
            let _ = tx.send(SaveReply {
                epoch,
                write_id,
                result,
            });
            ctx.request_repaint();
        });
    }

    pub(crate) fn show_save_conflict(&mut self, ctx: &egui::Context) {
        let Some((path, observed)) = self.document_save.conflict.clone() else {
            return;
        };
        let dialog = egui::Modal::new(egui::Id::new("local_project_changed")).show(ctx, |ui| {
            ui.heading("Project File Changed");
            ui.label(match observed {
                DiskRevision::Missing => format!("{} is missing from disk.", path.display()),
                DiskRevision::Present(_) => format!("RidgeCast could not confirm that {} still contains the version you opened or saved.", path.display()),
            });
            ui.label("Your edits are still open. Choose which version to keep.");
            ui.horizontal_wrapped(|ui| {
                if ui.add_enabled(observed != DiskRevision::Missing, egui::Button::new("Reload"))
                    .on_hover_text("Open the file from disk. You can save or discard unsaved edits before it opens.")
                    .on_disabled_hover_text("The project file has been removed.").clicked() {
                    self.document_save.conflict = None;
                    self.cancel_document_transition();
                    self.request_open_network(ctx, Some(path.clone()));
                }
                if ui.button("Save Copy").on_hover_text("Save the open network to a different file and use that copy as the current project.").clicked() {
                    self.document_save.conflict = None;
                    self.save_local_project(ctx, SaveTarget::Copy(path.clone()));
                }
                if ui.button("Overwrite").on_hover_text("Replace the disk version just checked, or recreate the missing file, with your open network.").clicked() {
                    self.document_save.conflict = None;
                    self.save_local_project(ctx, SaveTarget::Overwrite(path.clone(), observed));
                }
                ui.button("Cancel").on_hover_text("Keep working without writing either version.").clicked()
            }).inner
        });
        if dialog.inner || dialog.should_close() {
            self.document_save.conflict = None;
            self.cancel_document_transition();
        }
    }

    /// Per-frame pump for save, recovery and shutdown worker replies; also kicks off the one-time
    /// recovery scan after the first load. Replies for a replaced document (epoch) are ignored.
    pub(crate) fn poll_document_save(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.document_save.saving {
            match rx.try_recv() {
                Ok(reply) => {
                    self.document_save.saving = None;
                    let SaveReply {
                        epoch,
                        write_id,
                        result,
                    } = reply;
                    if epoch == self.network_document.epoch
                        && write_id == self.network_document.latest_explicit_write_id
                    {
                        match result {
                            Ok(Some(SavedProject {
                                path,
                                authored: state,
                                revision,
                            })) => {
                                let changed_path =
                                    self.current_network_path.as_ref() != Some(&path);
                                let accepted = if changed_path {
                                    self.network_document.activate_save(epoch, write_id, state)
                                } else {
                                    self.network_document.saved(epoch, write_id, state)
                                };
                                if accepted {
                                    if changed_path {
                                        self.document_save
                                            .activate_saved_copy(self.network_document.revision);
                                    }
                                    self.network_document.disk_revision = Some(revision);
                                    self.current_network_path = Some(path.clone());
                                    self.add_recent_network(path);
                                    self.document_save.observed = None;
                                    self.document_save.saved_cache_revision =
                                        self.document_save.saving_cache_revision;
                                    if self.network_document.transition.is_some() {
                                        self.resume_document_transition(ctx);
                                    }
                                }
                            }
                            Ok(None) => self.cancel_document_transition(),
                            Err(SaveError::Changed { path, observed }) => {
                                self.show_new_network_confirm = false;
                                self.document_save.conflict = Some((path, observed));
                            }
                            Err(SaveError::Failed(error)) => {
                                self.document_save.error = Some(error.clone());
                                if self.network_document.transition.is_some() {
                                    self.network_document.close_error = Some(error);
                                    self.show_new_network_confirm = true;
                                }
                            }
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.document_save.saving = None;
                    let error = "Saving stopped unexpectedly. Your current document is still open; try Save again.".to_string();
                    self.document_save.error = Some(error.clone());
                    if self.network_document.transition.is_some() {
                        self.network_document.close_error = Some(error);
                        self.show_new_network_confirm = true;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
            }
        }
        while let Ok(reply) = self.document_save.recovery_rx.try_recv() {
            match reply {
                RecoveryReply::Finished {
                    epoch,
                    revision,
                    at,
                    result,
                } => {
                    if (epoch, revision)
                        == (self.network_document.epoch, self.network_document.revision)
                    {
                        if let Err(RecoveryFailure::OwnershipLost(message)) = &result {
                            self.error_dialog = Some(message.clone());
                            self.document_save.activate_saved_copy(revision);
                            self.document_save.observed = None;
                        }
                        self.document_save.recovery_error = result.err().map(Into::into);
                        self.document_save.recovery_saved_at = at;
                    }
                }
                RecoveryReply::Scanned(token, scan) => {
                    if token.upgrade().is_none() {
                        continue;
                    }
                    self.document_save.recovery_records = scan
                        .records
                        .into_iter()
                        .filter(|r| r.record.document_id != self.document_save.recovery_id)
                        .collect();
                    self.document_save.show_recovery = self.document_save.has_recovery_entries();
                    if !scan.warnings.is_empty() {
                        self.error_dialog = Some(scan.warnings.join("\n"));
                    }
                }
                RecoveryReply::Discarded { generation, result } => {
                    self.document_save
                        .finish_recovery_discard(generation, result);
                }
            }
        }
        if !self.network_document.loading
            && !self.document_ui_sealed()
            && self.document_save.scan_token.is_none()
        {
            let token = Arc::downgrade(self.document_save.scan_token.insert(Arc::new(())));
            let tx = self.document_save.recovery_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let Some(scan) = crate::network_recovery::read_records_if(
                    &crate::network_recovery::recovery_directory(),
                    || token.upgrade().is_some(),
                ) else {
                    return;
                };
                let _ = tx.send(RecoveryReply::Scanned(token, scan));
                ctx.request_repaint();
            });
        }
        if let Some(rx) = &self.document_save.shutdown {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err("The shutdown worker stopped unexpectedly.".into())
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100));
                    return;
                }
            };
            self.document_save.shutdown = None;
            match result {
                Ok(()) => {
                    self.network_document.allow_close = true;
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                Err(error) => {
                    self.error_dialog = Some(format!(
                        "Could not close RidgeCast. Your current network is still open.\n\n{error}"
                    ));
                    self.document_save
                        .lifetime
                        .active
                        .store(true, Ordering::SeqCst);
                    self.document_save.observed = None;
                    ctx.request_repaint();
                }
            }
        }
    }

    /// Per-frame: when the document `(epoch, revision)` changed, assesses dirtiness and queues a
    /// recovery snapshot on workers. Only one assessment runs at a time; the latest revision wins.
    pub(crate) fn observe_document(&mut self, ctx: &egui::Context) {
        if self.network_document.loading || self.document_save.shutdown.is_some() {
            return;
        }
        let stamp = (self.network_document.epoch, self.network_document.revision);
        self.document_save
            .lifetime
            .revision
            .store(stamp.1, Ordering::SeqCst);
        if let Some(rx) = &self.document_save.assessment {
            match rx.try_recv() {
                Ok(assessment) => {
                    self.document_save.assessment = None;
                    if (assessment.epoch, assessment.revision) == stamp {
                        self.document_save.dirty = assessment.dirty;
                        self.queue_recovery(assessment, ctx);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.document_save.assessment = None;
                    self.document_save.observed = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(std::time::Duration::from_millis(100))
                }
            }
        }
        if self.document_save.observed_cache_revision != self.document_save.cache_revision {
            ctx.request_repaint_after(std::time::Duration::from_secs(2));
        }
        let now = std::time::Instant::now();
        if self.document_save.assessment.is_none() && self.document_save.checkpoint_due(stamp, now)
        {
            self.document_save.observed = Some(stamp);
            self.document_save.observed_cache_revision = self.document_save.cache_revision;
            self.document_save.last_cache_checkpoint = Some(now);
            let cache_revision = self.document_save.cache_revision;
            let capture = self.capture_document();
            let saved = self.network_document.saved.clone();
            let authored_selections = self.network_document.authored_selections();
            let (tx, rx) = mpsc::channel();
            self.document_save.assessment = Some(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let cache = capture.0.network_link_cache.clone();
                let mut state = capture.authored_state();
                Arc::make_mut(&mut state).network_link_cache = cache;
                let dirty = saved
                    .as_ref()
                    .is_none_or(|saved| !same_document(&state, saved, &authored_selections));
                let _ = tx.send(Assessment {
                    cache_revision,
                    epoch: stamp.0,
                    revision: stamp.1,
                    state,
                    dirty,
                });
                ctx.request_repaint();
            });
        }
    }

    /// Hands the snapshot to the serialized recovery writer queue; the write is skipped if the
    /// document moved on or was retired before it runs.
    fn queue_recovery(&mut self, assessment: Assessment, ctx: &egui::Context) {
        let record = RecoveryRecord {
            version: 1,
            document_id: self.document_save.recovery_id.clone(),
            original_path: if self.is_online_network() {
                None
            } else {
                self.current_network_path.clone()
            },
            captured_unix_ms: crate::timestamp::now_unix_seconds().saturating_mul(1000),
            disk_revision: self.network_document.disk_revision,
            state: assessment.state,
            saved_state: if self.is_online_network() {
                None
            } else {
                self.network_document.saved.clone()
            },
        };
        let retain_recovery = assessment.dirty
            || (!self.is_online_network()
                && assessment.cache_revision != self.document_save.saved_cache_revision);
        let lifetime = self.document_save.lifetime.clone();
        let tx = self.document_save.recovery_tx.clone();
        let ctx = ctx.clone();
        super::actions::schedule_network_recovery(move || {
            let root = crate::network_recovery::recovery_directory();
            let Some(result) =
                lifetime.persist(&root, &record, assessment.revision, retain_recovery)
            else {
                return;
            };
            let at = if result.is_ok() && retain_recovery {
                Some(record.captured_unix_ms)
            } else {
                None
            };
            let _ = tx.send(RecoveryReply::Finished {
                epoch: assessment.epoch,
                revision: assessment.revision,
                at,
                result,
            });
            ctx.request_repaint();
        });
    }

    /// Seals the document and, on a worker, flushes persistence queues and deletes this
    /// document's recovery record (a clean exit leaves none). On failure `poll_document_save`
    /// re-activates recovery and keeps the app open.
    pub(crate) fn begin_document_shutdown(&mut self, ctx: &egui::Context) {
        if self.document_save.shutdown.is_some() {
            return;
        }
        self.network_document.seal_for_shutdown();
        self.document_save.scan_token = None;
        self.node_import.cancel.store(true, Ordering::Relaxed);
        self.document_save
            .lifetime
            .active
            .store(false, Ordering::SeqCst);
        let lifetime = self.document_save.lifetime.clone();
        if self.performance.poll() {
            self.performance
                .calibrate_coverage(&mut self.coverage_run.eta);
        }
        self.performance.cancel();
        let benchmark_save = self.performance.flush_pending_save();
        let (tx, rx) = mpsc::channel();
        self.document_save.shutdown = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            super::actions::flush_persistence_queues();
            if let Some(saved) = benchmark_save {
                let _ = saved.recv();
            }
            let mut result = Ok(());
            lifetime.cleanup(|_, error| result = Err(error));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
    }

    pub(crate) fn show_document_save_status(&mut self, ui: &mut egui::Ui) {
        let status = if !self.document_save.dirty
            && !self.document_save.is_saving()
            && self.document_save.error.is_none()
            && self.current_network_path.is_none()
        {
            "Untitled"
        } else {
            self.document_save.status_text()
        };
        let detail = self
            .document_save
            .error
            .clone()
            .or_else(|| {
                self.current_network_path
                    .as_ref()
                    .map(|p| p.display().to_string())
            })
            .unwrap_or_else(|| "Choose Save to select a file for this network.".into());
        if self.is_online_network() {
            self.show_online_status(ui);
        } else {
            ui.label(status).on_hover_text(detail);
        }
        if let Some(error) = &self.document_save.recovery_error {
            ui.colored_label(ui.visuals().error_fg_color, "Recovery failed")
                .on_hover_text(error);
            if ui
                .small_button("Retry checkpoint")
                .on_hover_text("Try updating the local recovery snapshot again.")
                .clicked()
            {
                self.document_save.observed = None;
                ui.ctx().request_repaint();
            }
        } else if let Some(at) = self.document_save.recovery_saved_at {
            ui.small("Recovery saved")
                .on_hover_text(self.document_save.recovery_checkpoint_detail(at));
        }
        if self.document_save.error.is_some()
            && ui
                .small_button("Retry Save")
                .on_hover_text("Save the current document to its project file; choose a location if it is untitled.")
                .clicked()
        {
            self.request_document_save(ui.ctx(), false);
        }
    }

    pub(crate) fn show_document_recovery(&mut self, ctx: &egui::Context) {
        if !self.document_save.show_recovery
            || self.show_new_network_confirm
            || self.network_close_rx.is_some()
        {
            return;
        }
        let mut recover = None;
        let mut discard = None;
        let busy = self.document_save.discarding.is_some();
        let response = egui::Modal::new(egui::Id::new("document_recovery")).show(ctx, |ui| {
            ui.set_width(440.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
            crate::app::ui::window_layout::scrolling_body_with_footer(ui, |ui| {
            ui.heading("Recover Unsaved Work");
            ui.label("Recovery snapshots were found. Recover a document, discard its snapshot, or decide later.");
                for snapshot in &self.document_save.recovery_records {
                    let record = &snapshot.record;
                    let discard_error = self.document_save.discard_errors.get(&record.document_id);
                    ui.separator();
                    ui.label(record.original_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "Untitled network".into()));
                    ui.small(crate::timestamp::format_utc(record.captured_unix_ms / 1000));
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, egui::Button::new("Recover")).on_hover_text("Open this snapshot as unsaved work, retaining its original project file and saved version.").on_disabled_hover_text("Wait for the active discard to finish before recovering a snapshot.").clicked() { recover = Some(snapshot.clone()); }
                        let label = if discard_error.is_some() { "Retry discard" } else { "Discard Recovery" };
                        if ui.add_enabled(!busy, egui::Button::new(label)).on_hover_text("Permanently remove this recovery snapshot.").on_disabled_hover_text("Wait for the active discard to finish.").clicked() { discard = Some(snapshot.generation.clone()); }
                    });
                    if let Some((_, error)) = discard_error { ui.colored_label(ui.visuals().error_fg_color, error); }
                }
                for (id, (generation,error)) in &self.document_save.discard_errors {
                    if self.document_save.recovery_records.iter().any(|snapshot| snapshot.record.document_id == *id) { continue; }
                    ui.separator();
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    if ui.add_enabled(!busy, egui::Button::new("Retry discard"))
                        .on_hover_text("Try removing the earlier recovery snapshot again.")
                        .on_disabled_hover_text("Wait for the active discard to finish.")
                        .clicked()
                    { discard = Some(generation.clone()); }
                }
            }, |ui| {
            if ui.add_enabled(!busy, egui::Button::new("Later")).on_disabled_hover_text("Wait for the current recovery operation to finish.").on_hover_text("Keep the recovery snapshots and continue. Reopen this list from the File menu.").clicked() { self.document_save.show_recovery = false; }
            });
        });
        if response.should_close() && !busy {
            self.document_save.show_recovery = false;
        }
        if let Some(record) = recover {
            self.document_save.show_recovery = false;
            self.request_document_transition(
                ctx,
                super::network_document::DocumentTransition::Recover(Box::new(record)),
            );
        }
        if let Some(generation) = discard {
            self.document_save.discarding = Some(generation.document_id().to_owned());
            let tx = self.document_save.recovery_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let result = crate::network_recovery::remove_record(
                    &crate::network_recovery::recovery_directory(),
                    &generation,
                );
                let _ = tx.send(RecoveryReply::Discarded { generation, result });
                ctx.request_repaint();
            });
        }
    }

    /// Prepares a recovery record off the UI thread; `finish_recovery_document` installs it.
    pub(crate) fn restore_recovery_document(
        &mut self,
        snapshot: ScannedRecovery,
        ctx: &egui::Context,
    ) {
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.network_close_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = (|| {
                if cancel.load(Ordering::Relaxed) {
                    return Err("Recovery canceled.".into());
                }
                let lease = snapshot
                    .generation
                    .claim(&crate::network_recovery::recovery_directory())?;
                let (record, mesh) = prepare_recovery(snapshot.record, &cancel)?;
                Ok((record, mesh, lease))
            })();
            let reply = match result {
                Ok((record, mesh, lease)) => NetworkCloseReply::RecoveryPrepared {
                    lease,
                    request,
                    record: Box::new(record),
                    mesh,
                },
                Err(message) => NetworkCloseReply::RecoveryFailed { request, message },
            };
            let _ = tx.send(reply);
            ctx.request_repaint();
        });
    }

    /// Installs a prepared recovery record as the open document, marked dirty and keeping its
    /// original path and saved baseline so Save still targets the project file.
    pub(crate) fn finish_recovery_document(
        &mut self,
        record: RecoveryRecord,
        mesh: MeshNetwork,
        lease: RecoveryLease,
        ctx: &egui::Context,
    ) {
        self.create_new_network(ctx);
        self.mesh = mesh;
        if self.mesh.network_link_cache.is_some() {
            self.document_save.note_link_cache_change();
        }
        self.current_network_path = record.original_path.clone();
        self.vectors.overlays = self.mesh.config.vector_overlays.clone();
        self.coverage_settings.hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
        self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
        self.restore_coverage_workspace();
        self.network_document.saved = record.saved_state;
        self.network_document.disk_revision = record.disk_revision;
        self.network_document.changed();
        self.document_save.recovery_id = record.document_id.clone();
        self.document_save
            .recovery_records
            .retain(|r| r.record.document_id != record.document_id);
        self.document_save
            .discard_errors
            .remove(&record.document_id);
        self.document_save.lifetime = Arc::new(RecoveryLifetime {
            leases: Mutex::new(vec![lease]),
            ..Default::default()
        });
        self.document_save.dirty = true;
        self.document_save.observed = None;
        self.document_save.recovery_saved_at = Some(record.captured_unix_ms);
        self.recalculate_opened_network(ctx);
        self.trigger_coverage_for_selection(ctx, false);
        if let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::network_document::{NetworkDocumentState, same_document};
    use crate::graph::{models::NodeProfile, routing::MeshNetwork};
    use std::sync::Arc;

    #[test]
    fn save_as_to_open_project_uses_its_loaded_revision_and_old_recovery_requires_a_choice() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("loaded.yaml");
        std::fs::write(&path, "first").unwrap();
        let DiskRevision::Present(loaded) = crate::network_file::disk_revision(&path).unwrap()
        else {
            unreachable!()
        };
        std::fs::write(&path, "other editor").unwrap();
        let alias = super::super::network_document::absolute_network_path(path.clone());
        for target in [SaveTarget::Current, SaveTarget::Choose] {
            assert_eq!(
                target
                    .expected_revision(&path, Some(&alias), Some(loaded))
                    .unwrap(),
                DiskRevision::Present(loaded)
            );
            assert!(matches!(
                target.expected_revision(&path, Some(&alias), None),
                Err(SaveError::Changed { .. })
            ));
        }
        assert!(matches!(
            SaveTarget::Copy(alias.clone()).expected_revision(&path, Some(&path), Some(loaded)),
            Err(SaveError::Failed(_))
        ));
        assert_eq!(
            SaveTarget::Copy(alias)
                .expected_revision(
                    &directory.path().join("copy.yaml"),
                    Some(&path),
                    Some(loaded)
                )
                .unwrap(),
            DiskRevision::Missing
        );
    }

    #[test]
    fn checkpoint_help_matches_the_authored_save_status() {
        let mut state = DocumentSaveState::default();
        assert!(
            state
                .recovery_checkpoint_detail(0)
                .contains("no unsaved edits")
        );
        state.mark_changed();
        assert!(
            state
                .recovery_checkpoint_detail(0)
                .contains("has unsaved changes")
        );
    }

    #[test]
    fn recovery_process_desktop_restore_save_as_and_shutdown() {
        use crate::network_recovery::{read_records, recovery_directory, write_record};
        use std::time::{Duration, Instant};
        const CHILD: &str = "RIDGECAST_DESKTOP_RECOVERY_TEST";
        let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
            let dir = tempfile::tempdir().unwrap();
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .current_dir(dir.path())
                .env(CHILD, dir.path())
                .args(["--exact", "app::document_save::tests::recovery_process_desktop_restore_save_as_and_shutdown", "--nocapture"])
                .output().unwrap();
            let log = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success()
                    && log.contains("Recovery warning")
                    && log.contains("desktop recovery complete"),
                "{log}"
            );
            return;
        };
        assert!(root.starts_with(std::env::temp_dir()));
        assert_eq!(
            root.canonicalize().unwrap(),
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
        crate::shared_config::TEST_STORAGE
            .set(root.join("cache"))
            .unwrap();
        let settings = crate::engine::terrain::TerrainManagerConfig {
            downloads_offline: true,
            ..Default::default()
        };
        std::fs::write(
            "terrain_config.json",
            serde_json::to_vec(&settings).unwrap(),
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = RidgeCastApp::prepare_test_desktop(&ctx);
        app.document_save.scan_token = Some(Arc::new(()));
        let dir = recovery_directory();
        assert!(dir.starts_with(&root));
        let record = RecoveryRecord {
            version: 1,
            document_id: "abandoned".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(MeshNetwork::new().to_state()),
            saved_state: None,
        };
        drop(write_record(&dir, &record).unwrap());
        let path = dir.join("abandoned.json");
        let deadline = Instant::now() + Duration::from_secs(20);
        let wait = || {
            assert!(Instant::now() < deadline, "desktop worker timed out");
            std::thread::sleep(Duration::from_millis(5));
        };
        for stale in [true, false] {
            let snapshot = read_records(&dir).records.pop().unwrap();
            app.restore_recovery_document(snapshot, &ctx);
            if stale {
                app.network_document.changed();
            }
            while app.network_close_rx.is_some() {
                app.poll_new_network(&ctx);
                wait();
            }
            assert_eq!(read_records(&dir).records.len(), usize::from(stale));
            assert_eq!(app.document_save.recovery_id == "abandoned", !stale);
        }
        assert!(path.exists());
        std::fs::write(&path, "{").unwrap();
        let copy = root.join("copy.yaml");
        app.save_local_project(
            &ctx,
            SaveTarget::Overwrite(copy.clone(), DiskRevision::Missing),
        );
        while app.document_save.is_saving() {
            app.poll_document_save(&ctx);
            wait();
        }
        assert!(copy.is_file());
        assert_ne!(app.document_save.recovery_id, "abandoned");
        app.begin_document_shutdown(&ctx);
        while app.document_save.shutdown.is_some() {
            app.poll_document_save(&ctx);
            wait();
        }
        assert!(app.network_document.allow_close, "{:?}", app.error_dialog);
        assert_eq!(std::fs::read(&path).unwrap(), b"{");
        assert!(
            RecoveryLease::try_acquire(&dir, "abandoned")
                .unwrap()
                .is_some()
        );
        eprintln!("desktop recovery complete");
    }

    #[test]
    fn recovery_process_external_replacement_detaches_during_checkpoint() {
        let dir = tempfile::tempdir().unwrap();
        let lifetime = RecoveryLifetime::default();
        let record = RecoveryRecord {
            version: 1,
            document_id: "changed".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(MeshNetwork::new().to_state()),
            saved_state: None,
        };
        lifetime
            .persist(dir.path(), &record, 0, true)
            .unwrap()
            .unwrap();
        let path = dir.path().join("changed.json");
        let mut replacement = record.clone();
        replacement.captured_unix_ms = 2;
        let bytes = serde_json::to_vec(&replacement).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        assert!(matches!(
            lifetime.persist(dir.path(), &record, 0, true),
            Some(Err(RecoveryFailure::OwnershipLost(_)))
        ));
        let found = crate::network_recovery::read_records(dir.path())
            .records
            .pop()
            .unwrap();
        assert_eq!(found.record.captured_unix_ms, 2);
        lifetime.cleanup(|_, error| panic!("{error}"));
        assert_eq!(std::fs::read(path).unwrap(), bytes);
    }

    #[test]
    fn recovery_process_save_as_protects_edits_until_the_new_checkpoint_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let mut state = DocumentSaveState::default();
        let mut record = RecoveryRecord {
            version: 1,
            document_id: state.recovery_id.clone(),
            disk_revision: None,
            original_path: Some("first.yaml".into()),
            captured_unix_ms: 1,
            state: Arc::new(MeshNetwork::new().to_state()),
            saved_state: None,
        };
        state
            .lifetime
            .persist(dir.path(), &record, 0, true)
            .unwrap()
            .unwrap();
        let before = dir.path().join(format!("{}.json", record.document_id));
        state.activate_saved_copy(1);
        assert_ne!(state.recovery_id, record.document_id);
        assert!(
            state
                .lifetime
                .persist(dir.path(), &record, 0, false)
                .is_none()
        );
        record.document_id = state.recovery_id.clone();
        record.original_path = Some("copy.yaml".into());
        let frequency = record.state.frequency_mhz;
        Arc::make_mut(&mut record.state).frequency_mhz = f64::NAN;
        assert!(
            state
                .lifetime
                .persist(dir.path(), &record, 1, true)
                .unwrap()
                .is_err()
        );
        assert!(before.exists());
        Arc::make_mut(&mut record.state).frequency_mhz = frequency + 1.0;
        state
            .lifetime
            .persist(dir.path(), &record, 1, true)
            .unwrap()
            .unwrap();
        assert!(!before.exists());
        assert!(
            crate::network_recovery::read_records(dir.path())
                .records
                .is_empty()
        );
        drop(state);
        let copy = crate::network_recovery::read_records(dir.path())
            .records
            .pop()
            .unwrap();
        assert_eq!(copy.record.original_path, record.original_path);
        assert_eq!(copy.record.document_id, record.document_id);
    }

    #[test]
    fn failed_discard_leaves_a_retry_for_the_record_and_does_not_affect_save_status() {
        let mut state = DocumentSaveState {
            discarding: Some("prior".into()),
            ..Default::default()
        };
        let dir = tempfile::tempdir().unwrap();
        let lease = RecoveryLease::try_acquire(dir.path(), "prior")
            .unwrap()
            .unwrap();
        state.finish_recovery_discard(
            lease.generation().clone(),
            Err("Could not remove prior".into()),
        );
        assert!(state.has_recovery_entries());
        assert!(state.discarding.is_none());
        assert!(state.recovery_error.is_none());
        assert_eq!(state.status_text(), "Saved");

        state.finish_recovery_discard(lease.generation().clone(), Ok(()));
        assert!(!state.has_recovery_entries());
    }

    #[test]
    fn alternative_recovery_keeps_saved_base_and_pending_decision_distinct() {
        use crate::analysis::alternative::{AlternativeV1, membership, preview_apply};
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 7,
            ..Default::default()
        });
        let saved = DocumentCapture(mesh.clone()).authored_state();
        let edits = membership(&mesh, &[7], &[]).unwrap();
        let option = AlternativeV1::new(&mesh, "Fallback".into(), edits, &|| false).unwrap();
        mesh.config.alternatives = vec![option.clone()].into();
        let state = DocumentCapture(mesh).authored_state();
        assert!(!same_document(&state, &saved, &[]));
        let record = RecoveryRecord {
            version: 1,
            document_id: "alternative".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state,
            saved_state: Some(saved),
        };
        let root = tempfile::tempdir().unwrap();
        drop(crate::network_recovery::write_record(root.path(), &record).unwrap());
        let loaded = crate::network_recovery::read_records(root.path())
            .records
            .pop()
            .unwrap();
        let (record, restored) = prepare_recovery(loaded.record, &AtomicBool::new(false)).unwrap();
        assert!(record.saved_state.unwrap().config.alternatives.is_empty());
        assert_eq!(restored.config.alternatives[0], option);
        assert!(preview_apply(&restored, &option).is_ok());
    }

    #[test]
    fn derived_only_recovery_round_trips_evidence_without_authored_dirtiness() {
        use crate::graph::link_results::{NetworkLinkCache, PairOutcome, PairRecord, PruneReason};
        let mut mesh = MeshNetwork::new();
        for id in 1..=2 {
            mesh.add_node(NodeProfile {
                id,
                ..Default::default()
            });
        }
        let saved = Arc::new(mesh.to_state());
        let mut cache = NetworkLinkCache::new("f".repeat(64), 10.0);
        cache.append(vec![PairRecord {
            source: 1,
            target: 2,
            outcome: PairOutcome::Pruned {
                reason: PruneReason::RadioHorizon,
            },
        }]);
        mesh.network_link_cache = Some(cache);
        let state = Arc::new(mesh.to_state());
        assert!(same_document(&state, &saved, &[]));
        let record = RecoveryRecord {
            version: 1,
            document_id: "derived-only".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state,
            saved_state: Some(saved),
        };
        let root = tempfile::tempdir().unwrap();
        let lifetime = RecoveryLifetime::default();
        let mut status = DocumentSaveState::default();
        status.note_link_cache_change();
        let retain = status.dirty || status.cache_revision != status.saved_cache_revision;
        lifetime
            .persist(root.path(), &record, 0, retain)
            .unwrap()
            .unwrap();
        drop(lifetime);
        let loaded = crate::network_recovery::read_records(root.path())
            .records
            .pop()
            .unwrap();
        let (_, restored) = prepare_recovery(loaded.record, &AtomicBool::new(false)).unwrap();
        assert!(matches!(
            restored.network_link_cache.as_ref().unwrap().get(1, 2),
            Some(PairOutcome::Pruned { .. })
        ));
        let mut restored_status = DocumentSaveState::default();
        if restored.network_link_cache.is_some() {
            restored_status.note_link_cache_change();
        }
        assert_ne!(
            restored_status.cache_revision, restored_status.saved_cache_revision,
            "restored evidence remains protected until explicitly saved"
        );
        assert!(!restored_status.dirty);
    }

    #[test]
    fn derived_link_progress_checkpoints_are_throttled_without_marking_authored_edits() {
        let now = std::time::Instant::now();
        let stamp = (4, 7);
        let mut state = DocumentSaveState {
            observed: Some(stamp),
            last_cache_checkpoint: Some(now),
            ..Default::default()
        };
        state.note_link_cache_change();
        assert!(!state.dirty);
        assert_eq!(state.status_text(), "Saved");
        assert!(!state.checkpoint_due(stamp, now + std::time::Duration::from_secs(1)));
        assert!(state.checkpoint_due(stamp, now + std::time::Duration::from_secs(2)));
        assert!(
            state.checkpoint_due((4, 8), now),
            "authored changes checkpoint immediately"
        );
    }

    #[test]
    fn retired_and_obsolete_workers_cannot_recreate_or_remove_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let record = RecoveryRecord {
            version: 1,
            document_id: "worker-test".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(MeshNetwork::new().to_state()),
            saved_state: None,
        };
        let lifetime = RecoveryLifetime::default();
        lifetime.revision.store(2, Ordering::SeqCst);
        lifetime
            .persist(dir.path(), &record, 2, true)
            .unwrap()
            .unwrap();
        assert!(lifetime.persist(dir.path(), &record, 1, false).is_none());
        assert!(dir.path().join("worker-test.json").exists());
        lifetime.active.store(false, Ordering::SeqCst);
        lifetime.cleanup(|_, error| panic!("{error}"));
        assert!(lifetime.persist(dir.path(), &record, 2, true).is_none());
        assert!(
            crate::network_recovery::read_records(dir.path())
                .records
                .is_empty()
        );
    }

    #[test]
    fn recovery_resolves_referenced_layers_and_saved_baseline() {
        use crate::vector_layers::{VectorOverlay, VectorStorageMode};
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("points.geojson"),
            r#"{"type":"FeatureCollection","features":[{"type":"Feature","geometry":{"type":"Point","coordinates":[-105,40]},"properties":{}}]}"#).unwrap();
        let mut state = MeshNetwork::new().to_state();
        state.config.vector_overlays.push(VectorOverlay {
            storage_mode: VectorStorageMode::ReferencedPath("points.geojson".into()),
            ..Default::default()
        });
        let state = Arc::new(state);
        let record = RecoveryRecord {
            version: 1,
            document_id: "layer-test".into(),
            disk_revision: None,
            original_path: Some(dir.path().join("plan.yaml")),
            captured_unix_ms: 1,
            state: state.clone(),
            saved_state: Some(state),
        };
        let (resolved, mesh) = prepare_recovery(record, &AtomicBool::new(false)).unwrap();
        assert_eq!(mesh.config.vector_overlays[0].features.len(), 1);
        assert!(same_document(
            &resolved.state,
            resolved.saved_state.as_ref().unwrap(),
            &[]
        ));
        assert!(mesh.config.vector_overlays[0].load_error.is_none());
    }

    #[test]
    fn recovery_keeps_missing_references_relinkable() {
        use crate::vector_layers::{VectorOverlay, VectorStorageMode};
        let dir = tempfile::tempdir().unwrap();
        let mut state = MeshNetwork::new().to_state();
        state.config.vector_overlays.push(VectorOverlay {
            name: "Missing layer".into(),
            storage_mode: VectorStorageMode::ReferencedPath("missing.geojson".into()),
            ..Default::default()
        });
        let record = RecoveryRecord {
            version: 1,
            document_id: "missing-test".into(),
            disk_revision: None,
            original_path: Some(dir.path().join("plan.yaml")),
            captured_unix_ms: 1,
            state: Arc::new(state),
            saved_state: None,
        };
        let (_, mesh) = prepare_recovery(record, &AtomicBool::new(false)).unwrap();
        let layer = &mesh.config.vector_overlays[0];
        assert_eq!(layer.name, "Missing layer");
        assert!(layer.load_error.is_some());
        assert_eq!(
            layer.source_path.as_ref().unwrap(),
            &dir.path().join("missing.geojson")
        );
    }

    #[test]
    fn recovery_rejects_non_local_categorical_raster_references() {
        use crate::engine::local_raster::{LocalRasterSource, RasterRole};
        let mut state = MeshNetwork::new().to_state();
        state
            .config
            .coverage_workspace
            .get_or_insert_with(Default::default)
            .land_cover
            .worldcover_sources
            .push(LocalRasterSource {
                sha256: "0".repeat(64),
                name: "Unsafe recovery source".into(),
                original_path: "crop.tif".into(),
                cached_path: "//example.invalid/share/crop.tif".into(),
                role: RasterRole::EsaWorldCover2021,
                bounds: crate::engine::terrain::RasterBounds {
                    west: 20.,
                    south: 1.,
                    east: 21.,
                    north: 2.,
                },
                width: 1,
                height: 1,
                vertical_units: "categorical".into(),
                vertical_datum: "none".into(),
                vertical_offset_m: 0.,
                enabled: true,
            });
        let record = RecoveryRecord {
            version: 1,
            document_id: "remote-source-test".into(),
            disk_revision: None,
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(state),
            saved_state: None,
        };
        let Err(error) = prepare_recovery(record, &AtomicBool::new(false)) else {
            panic!("recovery accepted a non-local categorical raster reference");
        };
        assert!(error.contains("network share"), "{error}");
    }

    #[test]
    fn recovery_does_not_save_a_live_editor_change() {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Original".into(),
            ..Default::default()
        });
        let original = Arc::new(mesh.to_state());
        let mut document = NetworkDocumentState::default();
        document.replace(original.clone());
        let mut edited = (*original).clone();
        edited.nodes[0].name = "Still editing".into();
        let mut status = DocumentSaveState {
            dirty: !same_document(&edited, document.saved.as_ref().unwrap(), &[]),
            recovery_saved_at: Some(1),
            ..Default::default()
        };
        assert_eq!(status.status_text(), "Unsaved changes");
        assert!(!same_document(
            &edited,
            document.saved.as_ref().unwrap(),
            &[]
        ));
        document.latest_explicit_write_id = 1;
        assert!(document.saved(document.epoch, 1, Arc::new(edited.clone())));
        status.dirty = !same_document(&edited, document.saved.as_ref().unwrap(), &[]);
        assert_eq!(status.status_text(), "Saved");
    }

    #[test]
    fn edit_during_save_and_undo_use_the_saved_content() {
        let baseline = Arc::new(MeshNetwork::new().to_state());
        let mut document = NetworkDocumentState::default();
        document.replace(baseline.clone());
        let mut after = (*baseline).clone();
        after.frequency_mhz += 1.0;
        document.changed();
        assert!(document.saved(document.epoch, 2, baseline.clone()));
        assert!(!same_document(
            &after,
            document.saved.as_ref().unwrap(),
            &[]
        ));
        assert!(same_document(
            &baseline,
            document.saved.as_ref().unwrap(),
            &[]
        ));
    }
}
