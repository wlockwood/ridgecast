//! Explicit-save state and independent recovery snapshots.

use super::{
    RidgeCastApp,
    network_document::{NetworkCloseReply, same_document},
};
use crate::{
    graph::routing::{MeshNetwork, MeshState},
    network_recovery::RecoveryRecord,
};
use eframe::egui;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc,
};

/// Serializes every write or delete of a recovery record. Workers re-check `RecoveryLifetime`
/// while holding it, so a stale capture can never recreate a record that was just retired.
static RECOVERY_WRITER: Mutex<()> = Mutex::new(());

/// Worker-side: resolves referenced vector layers (relative to the original project path) in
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
        for layer in &mut Arc::make_mut(state).config.vector_overlays {
            layer.resolve_reference(&project, cancel)?;
        }
    }
    let mesh = MeshNetwork::from_state((*record.state).clone());
    Ok((record, mesh))
}

/// The graph and node profiles are shared; conversion and serialization happen
/// on a worker, avoiding dense computed-link clones in the event loop.
pub(crate) struct DocumentCapture(MeshNetwork);
impl DocumentCapture {
    pub(crate) fn authored_state(self) -> Arc<MeshState> {
        let mesh = self.0;
        Arc::new(MeshState {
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
}
impl Default for RecoveryLifetime {
    fn default() -> Self {
        Self {
            active: AtomicBool::new(true),
            revision: AtomicU64::new(0),
        }
    }
}

/// Writes (`dirty`) or removes (clean) the recovery record, but only if the document is still
/// live and `revision` is current. `None` means the work was obsolete and nothing was touched.
/// Blocking file I/O: call from a worker only.
fn persist_current_recovery(
    root: &std::path::Path,
    record: &RecoveryRecord,
    lifetime: &RecoveryLifetime,
    revision: u64,
    dirty: bool,
) -> Option<Result<(), String>> {
    let _lock = RECOVERY_WRITER.lock().unwrap_or_else(|e| e.into_inner());
    if !lifetime.active.load(Ordering::SeqCst)
        || lifetime.revision.load(Ordering::SeqCst) != revision
    {
        return None;
    }
    Some(if dirty {
        crate::network_recovery::write_record(root, record)
    } else {
        crate::network_recovery::remove_record(root, &record.document_id)
    })
}

/// Worker results delivered to `poll_document_save` over `recovery_rx`.
enum RecoveryReply {
    Finished {
        epoch: u64,
        revision: u64,
        at: Option<u64>,
        result: Result<(), String>,
    },
    Scanned(crate::network_recovery::RecoveryScan),
    Discarded {
        id: String,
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

/// Save, dirty-tracking and crash-recovery state for the open document.
pub(crate) struct DocumentSaveState {
    pub(crate) dirty: bool,
    pub(crate) error: Option<String>,
    pub(crate) recovery_error: Option<String>,
    pub(crate) recovery_saved_at: Option<u64>,
    pub(crate) recovery_records: Vec<RecoveryRecord>,
    pub(crate) show_recovery: bool,
    pub(crate) saving: Option<mpsc::Receiver<NetworkCloseReply>>,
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
    scanned: bool,
    discarding: Option<String>,
    discard_errors: std::collections::BTreeMap<String, String>,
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
            scanned: false,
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

    pub(crate) fn has_recovery_entries(&self) -> bool {
        !self.recovery_records.is_empty() || !self.discard_errors.is_empty()
    }

    fn finish_recovery_discard(&mut self, id: String, result: Result<(), String>) {
        if self.discarding.as_ref() == Some(&id) {
            self.discarding = None;
        }
        match result {
            Ok(()) => {
                self.recovery_records
                    .retain(|record| record.document_id != id);
                self.discard_errors.remove(&id);
            }
            Err(error) => {
                self.discard_errors.insert(id, error);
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
        let id = self.recovery_id.clone();
        let tx = self.recovery_tx.clone();
        std::thread::spawn(move || {
            let _lock = RECOVERY_WRITER.lock().unwrap_or_else(|e| e.into_inner());
            let result = crate::network_recovery::remove_record(
                &crate::network_recovery::recovery_directory(),
                &id,
            );
            let _ = tx.send(RecoveryReply::Discarded { id, result });
        });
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
        mesh.config.vector_overlays = self.vector_overlays.clone();
        mesh.config.coverage_range_m = self.coverage_range_m;
        mesh.config.coverage_hex_resolution_m = self.coverage_hex_resolution_m;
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
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.flush_coverage_edit();
        let capture = self.capture_document();
        let path = if save_as {
            None
        } else {
            self.current_network_path.clone()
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
                        .save_file(),
                )
                .map(|f| f.path().to_path_buf())
            });
            let result = path
                .map(|path| {
                    super::actions::write_network_snapshot_ordered(&path, &state, write_id)
                        .and_then(|written| {
                            if written {
                                // Computed links belong in explicit files, but do not need
                                // to be retained in the authored baseline/recovery records.
                                state.links.clear();
                                state.network_link_cache = None;
                                Ok((
                                    super::network_document::absolute_network_path(path),
                                    Arc::new(state),
                                ))
                            } else {
                                Err("A newer save superseded this operation. Please save again."
                                    .into())
                            }
                        })
                })
                .transpose();
            let _ = tx.send(NetworkCloseReply::Saved {
                epoch,
                write_id,
                result,
            });
            ctx.request_repaint();
        });
    }

    /// Per-frame pump for save, recovery and shutdown worker replies; also kicks off the one-time
    /// recovery scan after the first load. Replies for a replaced document (epoch) are ignored.
    pub(crate) fn poll_document_save(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.document_save.saving {
            match rx.try_recv() {
                Ok(reply) => {
                    self.document_save.saving = None;
                    if let NetworkCloseReply::Saved {
                        epoch,
                        write_id,
                        result,
                    } = reply
                        && epoch == self.network_document.epoch
                    {
                        match result {
                            Ok(Some((path, state))) => {
                                let accepted = if self.current_network_path.as_ref() != Some(&path)
                                {
                                    self.network_document.activate_save(epoch, write_id, state)
                                } else {
                                    self.network_document.saved(epoch, write_id, state)
                                };
                                if accepted {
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
                            Err(error) => {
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
                        self.document_save.recovery_error = result.err();
                        self.document_save.recovery_saved_at = at;
                    }
                }
                RecoveryReply::Scanned(scan) => {
                    self.document_save.recovery_records = scan
                        .records
                        .into_iter()
                        .filter(|r| r.document_id != self.document_save.recovery_id)
                        .collect();
                    self.document_save.show_recovery = self.document_save.has_recovery_entries();
                    if !scan.warnings.is_empty() {
                        self.error_dialog = Some(scan.warnings.join("\n"));
                    }
                }
                RecoveryReply::Discarded { id, result } => {
                    self.document_save.finish_recovery_discard(id, result);
                }
            }
        }
        if !self.network_document.loading && !self.document_save.scanned {
            self.document_save.scanned = true;
            let tx = self.document_save.recovery_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = tx.send(RecoveryReply::Scanned(
                    crate::network_recovery::read_records(
                        &crate::network_recovery::recovery_directory(),
                    ),
                ));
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
            let online = self.online_networks.baseline();
            let authored_selections = self.network_document.authored_selections();
            let (tx, rx) = mpsc::channel();
            self.document_save.assessment = Some(rx);
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let cache = capture.0.network_link_cache.clone();
                let mut state = capture.authored_state();
                Arc::make_mut(&mut state).network_link_cache = cache;
                let dirty = if let Some(online) = online {
                    super::online_networks::online_document_changes(
                        &state,
                        &online,
                        saved.as_deref(),
                        &authored_selections,
                    )
                    .any()
                } else {
                    saved
                        .as_ref()
                        .is_none_or(|saved| !same_document(&state, saved, &authored_selections))
                };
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
            original_path: self.current_network_path.clone(),
            captured_unix_ms: crate::timestamp::now_unix_seconds().saturating_mul(1000),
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
            let Some(result) = persist_current_recovery(
                &root,
                &record,
                &lifetime,
                assessment.revision,
                retain_recovery,
            ) else {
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
        self.import_cancel.store(true, Ordering::Relaxed);
        self.document_save
            .lifetime
            .active
            .store(false, Ordering::SeqCst);
        let id = self.document_save.recovery_id.clone();
        if self.performance.poll() {
            self.performance.calibrate_coverage(&mut self.coverage_eta);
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
            let _lock = RECOVERY_WRITER.lock().unwrap_or_else(|e| e.into_inner());
            let result = crate::network_recovery::remove_record(
                &crate::network_recovery::recovery_directory(),
                &id,
            );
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
                for record in &self.document_save.recovery_records {
                    let discard_error = self.document_save.discard_errors.get(&record.document_id);
                    ui.separator();
                    ui.label(record.original_path.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "Untitled network".into()));
                    ui.small(crate::timestamp::format_utc(record.captured_unix_ms / 1000));
                    ui.horizontal(|ui| {
                        if ui.add_enabled(!busy, egui::Button::new("Recover")).on_hover_text("Open this snapshot as unsaved work, retaining its original project file and saved version.").clicked() { recover = Some(record.clone()); }
                        let label = if discard_error.is_some() { "Retry discard" } else { "Discard Recovery" };
                        if ui.add_enabled(!busy, egui::Button::new(label)).on_hover_text("Permanently remove this recovery snapshot.").on_disabled_hover_text("Wait for the active discard to finish.").clicked() { discard = Some(record.document_id.clone()); }
                    });
                    if let Some(error) = discard_error { ui.colored_label(ui.visuals().error_fg_color, error); }
                }
                for (id, error) in &self.document_save.discard_errors {
                    if self.document_save.recovery_records.iter().any(|record| record.document_id == *id) { continue; }
                    ui.separator();
                    ui.colored_label(ui.visuals().error_fg_color, error);
                    if ui.add_enabled(!busy, egui::Button::new("Retry discard"))
                        .on_hover_text("Try removing the earlier recovery snapshot again.")
                        .on_disabled_hover_text("Wait for the active discard to finish.")
                        .clicked()
                    { discard = Some(id.clone()); }
                }
            }, |ui| {
            if ui.add_enabled(!busy, egui::Button::new("Later")).on_hover_text("Keep the recovery snapshots and continue. Reopen this list from the File menu.").clicked() { self.document_save.show_recovery = false; }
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
        if let Some(id) = discard {
            self.document_save.discarding = Some(id.clone());
            let tx = self.document_save.recovery_tx.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _lock = RECOVERY_WRITER.lock().unwrap_or_else(|e| e.into_inner());
                let result = crate::network_recovery::remove_record(
                    &crate::network_recovery::recovery_directory(),
                    &id,
                );
                let _ = tx.send(RecoveryReply::Discarded { id, result });
                ctx.request_repaint();
            });
        }
    }

    /// Prepares a recovery record off the UI thread; `finish_recovery_document` installs it.
    pub(crate) fn restore_recovery_document(
        &mut self,
        record: RecoveryRecord,
        ctx: &egui::Context,
    ) {
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.network_close_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let reply = match prepare_recovery(record, &cancel) {
                Ok((record, mesh)) => NetworkCloseReply::RecoveryPrepared {
                    request,
                    record,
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
        ctx: &egui::Context,
    ) {
        self.create_new_network(ctx);
        self.mesh = mesh;
        if self.mesh.network_link_cache.is_some() {
            self.document_save.note_link_cache_change();
        }
        self.current_network_path = record.original_path.clone();
        self.vector_overlays = self.mesh.config.vector_overlays.clone();
        self.coverage_hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
        self.coverage_range_m = self.mesh.config.coverage_range_m;
        self.restore_coverage_workspace();
        self.network_document.saved = record.saved_state;
        self.network_document.changed();
        self.document_save.recovery_id = record.document_id.clone();
        self.document_save
            .recovery_records
            .retain(|r| r.document_id != record.document_id);
        self.document_save
            .discard_errors
            .remove(&record.document_id);
        self.document_save.lifetime = Arc::new(RecoveryLifetime::default());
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
    fn failed_discard_leaves_a_retry_for_the_record_and_does_not_affect_save_status() {
        let mut state = DocumentSaveState {
            discarding: Some("prior".into()),
            ..Default::default()
        };
        state.finish_recovery_discard("prior".into(), Err("Could not remove prior".into()));
        assert!(state.has_recovery_entries());
        assert!(state.discarding.is_none());
        assert!(state.recovery_error.is_none());
        assert_eq!(state.status_text(), "Saved");

        state.finish_recovery_discard("prior".into(), Ok(()));
        assert!(!state.has_recovery_entries());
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
        persist_current_recovery(root.path(), &record, &lifetime, 0, retain)
            .unwrap()
            .unwrap();
        let loaded = crate::network_recovery::read_records(root.path())
            .records
            .pop()
            .unwrap();
        let (_, restored) = prepare_recovery(loaded, &AtomicBool::new(false)).unwrap();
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
            original_path: None,
            captured_unix_ms: 1,
            state: Arc::new(MeshNetwork::new().to_state()),
            saved_state: None,
        };
        let lifetime = RecoveryLifetime::default();
        lifetime.revision.store(2, Ordering::SeqCst);
        persist_current_recovery(dir.path(), &record, &lifetime, 2, true)
            .unwrap()
            .unwrap();
        assert!(persist_current_recovery(dir.path(), &record, &lifetime, 1, false).is_none());
        assert_eq!(
            crate::network_recovery::read_records(dir.path())
                .records
                .len(),
            1
        );
        lifetime.active.store(false, Ordering::SeqCst);
        crate::network_recovery::remove_record(dir.path(), &record.document_id).unwrap();
        assert!(persist_current_recovery(dir.path(), &record, &lifetime, 2, true).is_none());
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
