//! Saved network identity and the asynchronous New Network workflow.

use super::RidgeCastApp;
use crate::graph::models::NodeId;
use crate::graph::routing::{MeshNetwork as MeshNetworkForImport, MeshState, NetworkConfig};
use eframe::egui;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, mpsc};

/// What the user asked to do that replaces or closes the open document. Each is
/// held in `NetworkDocumentState::transition` while unsaved changes are checked.
#[derive(Clone)]
pub(crate) enum DocumentTransition {
    Starter(ridgecast_engine::starter::Scenario),
    New,
    Open { path: PathBuf, remember: bool },
    Online(super::online_networks::OnlineTarget),
    Quit,
    InstallUpdate,
    SourceImport,
    Recover(Box<crate::network_recovery::ScannedRecovery>),
}

/// Token a background load or import carries so its reply can be recognised as
/// stale. `epoch` and `generation` identify the document and which load this
/// is; `authored_revision` detects edits made while the worker ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct NetworkLoadRequest {
    epoch: u64,
    generation: u64,
    authored_revision: u64,
}

/// Identity and saved baseline of the open network, used to decide whether it
/// has unsaved changes and whether a worker's reply still applies. Owned by the
/// UI thread.
#[derive(Default)]
pub(crate) struct NetworkDocumentState {
    /// Bumped whenever the document is replaced (new, open, recover), which
    /// invalidates every reply still in flight for the old one.
    pub(crate) epoch: u64,
    /// Bumped on any change, including a save landing, so an in-flight "has this
    /// changed" check knows to rerun.
    pub(crate) revision: u64,
    /// Bumped only by authored edits; a load or import started before an edit
    /// is refused rather than overwriting it.
    authored_revision: u64,
    pub(crate) loading: bool,
    /// Id of the newest save (autosave or explicit) accepted as the baseline.
    pub(crate) last_write_id: u64,
    /// Id of the newest user-initiated save; only it may switch the document to a
    /// new file path.
    pub(crate) latest_explicit_write_id: u64,
    /// Authored state as last written to disk; `None` for a never-saved network.
    pub(crate) saved: Option<Arc<MeshState>>,
    pub(crate) disk_revision: Option<crate::network_file::NetworkRevision>,
    pub(crate) close_error: Option<String>,
    pub(crate) transition: Option<DocumentTransition>,
    pub(crate) allow_close: bool,
    pub(crate) load_cancel: Arc<std::sync::atomic::AtomicBool>,
    load_generation: u64,
    /// Full coverage runs that solved new coverage rather than reading it all
    /// from the cache.
    coverage_solves: u64,
    /// Selections whose coverage was newly solved since the saved baseline,
    /// each with the `coverage_solves` count that recorded it.
    solved_selections: Vec<(u64, Vec<NodeId>)>,
    /// `(write_id, coverage_solves)` as of the explicit save in flight.
    saving_coverage_solves: Option<(u64, u64)>,
}

impl NetworkDocumentState {
    /// Abandons any load in flight: its worker is told to stop and its reply
    /// will no longer match.
    pub(crate) fn cancel_load(&mut self) {
        self.load_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.load_generation = self.load_generation.wrapping_add(1);
        self.loading = false;
    }
    /// Supersedes any earlier load and returns the token the new worker must
    /// send back with its reply.
    pub(crate) fn begin_load(&mut self) -> NetworkLoadRequest {
        self.load_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.load_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        // A second file choice supersedes the first without changing the
        // identity used by saves and imports of the currently open network.
        self.load_generation = self.load_generation.wrapping_add(1);
        self.loading = true;
        NetworkLoadRequest {
            epoch: self.epoch,
            generation: self.load_generation,
            authored_revision: self.authored_revision,
        }
    }

    /// Whether the reply for `request` may be applied: it is the current load
    /// and no authored edit happened since it started.
    pub(crate) fn accepts_load(&self, request: NetworkLoadRequest) -> bool {
        self.matches_load(request) && request.authored_revision == self.authored_revision
    }

    /// Whether `request` is still the load this document is waiting for. A
    /// superseded or canceled load is not, whatever finished in the meantime.
    pub(crate) fn is_current_load(&self, request: NetworkLoadRequest) -> bool {
        self.matches_load(request)
    }

    /// Ends the loading state if `request` is the current load, and returns
    /// whether its result should be applied (see [`Self::accepts_load`]).
    pub(crate) fn finish_load(&mut self, request: NetworkLoadRequest) -> bool {
        if !self.matches_load(request) {
            return false;
        }
        self.loading = false;
        self.accepts_load(request)
    }

    fn matches_load(&self, request: NetworkLoadRequest) -> bool {
        request.epoch == self.epoch && request.generation == self.load_generation
    }

    pub(crate) fn authored_revision(&self) -> u64 {
        self.authored_revision
    }

    /// Invalidates all in-flight replies so nothing changes the document once
    /// shutdown has begun.
    pub(crate) fn seal_for_shutdown(&mut self) {
        // Closing cancels pending imports/loads instead of accepting new authored
        // changes after the user has decided what to save.
        self.cancel_load();
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Records an authored edit.
    pub(crate) fn changed(&mut self) {
        self.revision = self.revision.wrapping_add(1);
        self.authored_revision = self.authored_revision.wrapping_add(1);
    }

    /// Starts a new document identity with `state` as its saved baseline.
    pub(crate) fn replace(&mut self, state: Arc<MeshState>) {
        self.load_cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.loading = false;
        self.epoch = self.epoch.wrapping_add(1);
        self.last_write_id = 0;
        self.latest_explicit_write_id = 0;
        self.disk_revision = None;
        self.solved_selections.clear();
        self.saving_coverage_solves = None;
        self.changed();
        self.saved = Some(state);
    }

    /// Selecting a different file changes which successful snapshot is the
    /// baseline. An autosave to the previous file cannot supersede this choice.
    pub(crate) fn activate_save(
        &mut self,
        epoch: u64,
        write_id: u64,
        state: Arc<MeshState>,
    ) -> bool {
        if epoch != self.epoch || write_id != self.latest_explicit_write_id {
            return false;
        }
        self.last_write_id = 0;
        self.saved(epoch, write_id, state)
    }
    /// Accepts a finished save as the new baseline. Returns `false` for another
    /// epoch or a write older than one already accepted (saves can finish out of
    /// order).
    pub(crate) fn saved(&mut self, epoch: u64, write_id: u64, state: Arc<MeshState>) -> bool {
        if epoch != self.epoch || write_id < self.last_write_id {
            return false;
        }
        self.saved = Some(state);
        self.last_write_id = write_id;
        self.revision = self.revision.wrapping_add(1);
        if let Some((_, solves)) = self
            .saving_coverage_solves
            .take_if(|(saving, _)| *saving == write_id)
        {
            // Coverage solved after the snapshot was taken is still unsaved.
            self.solved_selections
                .retain(|(solved_at, _)| *solved_at > solves);
        }
        true
    }

    /// Records the explicit save `write_id` as the one in flight.
    pub(crate) fn begin_explicit_save(&mut self, write_id: u64) {
        self.latest_explicit_write_id = write_id;
        self.saving_coverage_solves = Some((write_id, self.coverage_solves));
    }

    /// A full coverage run for `selection` solved new coverage instead of
    /// reading it from the cache. Showing that selection is now worth saving.
    pub(crate) fn coverage_solved(&mut self, selection: Vec<NodeId>) {
        self.coverage_solves = self.coverage_solves.wrapping_add(1);
        self.solved_selections
            .retain(|(_, solved)| *solved != selection);
        self.solved_selections
            .push((self.coverage_solves, selection));
        // Reassess: an unchanged selection may now differ from the save.
        self.revision = self.revision.wrapping_add(1);
    }

    /// Selections that count as an edit when shown; see [`same_document`].
    pub(crate) fn authored_selections(&self) -> Vec<Vec<NodeId>> {
        self.solved_selections
            .iter()
            .map(|(_, selection)| selection.clone())
            .collect()
    }
}

/// Replies from the worker threads behind the New/Open/Quit workflow, received
/// on `network_close_rx` and applied on the UI thread.
pub(crate) enum NetworkCloseReply {
    RecoveryPrepared {
        request: NetworkLoadRequest,
        record: Box<crate::network_recovery::RecoveryRecord>,
        lease: crate::network_recovery::RecoveryLease,
        mesh: MeshNetworkForImport,
    },
    /// Preparing the recovery record failed (or was canceled by a newer load).
    RecoveryFailed {
        request: NetworkLoadRequest,
        message: String,
    },
    SourcePrepared {
        request: NetworkLoadRequest,
        mesh: MeshNetworkForImport,
        baseline: Arc<MeshState>,
    },
    SourcePreparationFailed {
        request: NetworkLoadRequest,
        message: String,
    },
    OpenSelected {
        epoch: u64,
        path: Option<PathBuf>,
    },
    Checked {
        epoch: u64,
        revision: u64,
        changed: bool,
    },
}

/// Whether `current` has no unsaved authored changes relative to `saved`.
///
/// Link predictions and the next-id allocator can change without an authored
/// edit. Node order also changes after undoing a deletion, so compare by id.
///
/// Selecting nodes only views the network, so a different selection is an edit
/// only when it is one of `authored_selections`: selections whose coverage was
/// newly solved since the save, which saving lets the next session reuse.
pub(super) fn same_document(
    current: &MeshState,
    saved: &MeshState,
    authored_selections: &[Vec<NodeId>],
) -> bool {
    if current.frequency_mhz != saved.frequency_mhz
        || !same_config(&current.config, &saved.config, authored_selections)
        || current.systems != saved.systems
        || current.groups != saved.groups
        || current.nodes.len() != saved.nodes.len()
    {
        return false;
    }
    let nodes: HashMap<_, _> = saved.nodes.iter().map(|node| (node.id, node)).collect();
    current
        .nodes
        .iter()
        .all(|node| nodes.get(&node.id).is_some_and(|saved| *saved == node))
}

pub(super) fn same_config(
    current: &NetworkConfig,
    saved: &NetworkConfig,
    authored_selections: &[Vec<NodeId>],
) -> bool {
    if current == saved {
        return true;
    }
    let (Some(current_workspace), Some(saved_workspace)) =
        (&current.coverage_workspace, &saved.coverage_workspace)
    else {
        return false;
    };
    let selection = &current_workspace.selected_nodes;
    if *selection != saved_workspace.selected_nodes && authored_selections.contains(selection) {
        return false;
    }
    let mut viewed = current.clone();
    if let Some(workspace) = &mut viewed.coverage_workspace {
        workspace.selected_nodes = saved_workspace.selected_nodes.clone();
        workspace.selection_order = saved_workspace.selection_order.clone();
    }
    viewed == *saved
}

/// Canonicalizes `path`, falling back to it unchanged if that fails.
pub(crate) fn absolute_network_path(path: PathBuf) -> PathBuf {
    // Called on workers, where resolving relative paths and symlinks is safe.
    dunce::canonicalize(&path)
        .or_else(|_| std::path::absolute(&path))
        .unwrap_or(path)
}

/// Build on the load worker: copying node profiles and the system catalog must
/// finish before the loaded mesh reaches the UI event loop.
pub(crate) fn loaded_document_baseline(mesh: &MeshNetworkForImport) -> Arc<MeshState> {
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

impl RidgeCastApp {
    // Each pushed command resynchronizes every editor baseline. Keep other
    // gestures detached until their own commands have been recorded.
    fn bank_alternative_edits(&mut self) {
        let groups = self.groups.groups_edit_baseline.take();
        self.flush_system_selection_edits();
        self.groups.groups_edit_baseline = groups;
        self.commit_groups_edit();
        self.flush_coverage_edit();
    }

    /// Metadata edits participate in save/recovery and undo without touching
    /// the graph or asking for a new propagation run.
    pub(crate) fn record_alternatives(&mut self, after: crate::analysis::alternative::Catalog) {
        self.bank_alternative_edits();
        let before = std::mem::replace(&mut self.mesh.config.alternatives, after.clone());
        self.push_command(super::NetworkCommand::AlternativesChanged { before, after });
        self.save_network();
    }

    /// Only after worker revalidation against the reviewed project stamp.
    /// Preserve unrelated workspace and catalog fields and use a single delta
    /// for undo, without retaining a pair of dense network snapshots.
    pub(crate) fn record_alternative_application(
        &mut self,
        preview: crate::analysis::alternative::ApplyPreview,
        ctx: &egui::Context,
    ) {
        self.bank_alternative_edits();
        self.mesh.next_node_id = preview.network.next_node_id;
        self.mesh.adopt_prepared_graph(preview.network);
        self.mesh.links_inputs = None;
        self.mesh.network_link_cache = None;
        self.push_command(super::NetworkCommand::MultipleNodesImported(
            preview.changes,
        ));
        self.save_network();
        self.trigger_recalculation(ctx, None);
        self.trigger_coverage_for_selection(ctx, false);
    }

    /// Authored state of the open network for change detection. Links are left
    /// empty; UI-owned settings are folded into the config so they count as part
    /// of the document.
    pub(crate) fn document_snapshot(&self) -> Arc<MeshState> {
        // Change detection needs authored state, not the potentially dense graph
        // of computed links. Do not clone those links just to ask about edits.
        let mut config = self.mesh.config.clone();
        config.coverage_workspace = Some(self.coverage_workspace());
        config.vector_overlays = self.vectors.overlays.clone();
        config.coverage_range_m = self.coverage_settings.range_m;
        config.coverage_hex_resolution_m = self.coverage_settings.hex_resolution_m;
        Arc::new(MeshState {
            schema_version: Default::default(),
            extensions: self.mesh.config.file_extensions.clone(),
            nodes: self.mesh.nodes().cloned().collect(),
            links: Vec::new(),
            systems: self.mesh.systems.as_ref().clone(),
            groups: self.mesh.groups.as_ref().clone(),
            frequency_mhz: self.mesh.frequency_mhz,
            config,
            next_node_id: self.mesh.next_node_id,
            coverage_hex_resolution_m: None,
            coverage_range_m: None,
            links_inputs: None,
            network_link_cache: None,
        })
    }
    pub(crate) fn reset_network_document(&mut self) {
        self.reset_network_document_with_state(self.document_snapshot());
    }

    pub(crate) fn reset_network_document_with_state(&mut self, mut state: Arc<MeshState>) {
        // Load replies transfer the worker's sole Arc. Updating restored UI
        // configuration therefore does not copy the nodes or system catalog.
        let state_config = &mut Arc::make_mut(&mut state).config;
        *state_config = self.mesh.config.clone();
        state_config.coverage_workspace = Some(self.coverage_workspace());
        state_config.vector_overlays = self.vectors.overlays.clone();
        state_config.coverage_range_m = self.coverage_settings.range_m;
        state_config.coverage_hex_resolution_m = self.coverage_settings.hex_resolution_m;
        self.document_save.new_document();
        self.online_networks.reset_document();
        self.network_document.replace(state);
        self.map_3d.replace_document(self.network_document.epoch);
        self.portfolios = Default::default();
        self.channel_planner = Default::default();
        self.viewshed = Default::default();
        self.coverage_display.rf_3d_publication.clear();
        self.coverage_display.visual_owner_colors = None;
        self.coverage_display.visual_rx = None;
        self.coverage_reports = Default::default();
        self.packet_delivery.reset_for_document();
        self.site_scan.site_workbench.reset_for_document();
        self.site_settings.placement = Default::default();
        self.field_log.reset();
        self.clear_field_evidence();
        self.waev_comparison.reset();
        let old_noise = std::mem::take(&mut self.link_run.ambient_noise_results);
        rayon::spawn(move || drop(old_noise));
        self.height_study.reset_for_document();
        self.cancel_bundle_adoption();
        self.network_close_rx = None;
        self.network_document.close_error = None;
        self.show_new_network_confirm = false;
        self.network_document.transition = None;
    }

    pub(crate) fn request_new_network(&mut self, ctx: &egui::Context) {
        self.request_document_transition(ctx, DocumentTransition::New);
    }

    pub(crate) fn request_open_network(&mut self, ctx: &egui::Context, path: Option<PathBuf>) {
        if let Some(path) = path {
            if crate::network_file::is_online_admin_path(&path) {
                self.request_open_owner_file(ctx, path);
                return;
            }
            self.request_document_transition(
                ctx,
                DocumentTransition::Open {
                    path,
                    remember: true,
                },
            );
        } else if self.network_close_rx.is_none()
            && self.network_document.transition.is_none()
            && !self.network_document.loading
        {
            // Opening the picker does not replace the current document. Check for unsaved work
            // after it supplies a destination, including any edits made while choosing it.
            let (tx, rx) = mpsc::channel();
            self.network_close_rx = Some(rx);
            let epoch = self.network_document.epoch;
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let path = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .add_filter(
                            "Network Files",
                            &[
                                "json",
                                "yaml",
                                "yml",
                                "ridgecast",
                                crate::network_file::ONLINE_ADMIN_EXTENSION,
                            ],
                        )
                        .pick_file(),
                )
                .map(|file| file.path().to_path_buf());
                let _ = tx.send(NetworkCloseReply::OpenSelected { epoch, path });
                ctx.request_repaint();
            });
        }
    }

    pub(crate) fn request_quit(&mut self, ctx: &egui::Context) {
        self.request_document_transition(ctx, DocumentTransition::Quit);
    }

    pub(crate) fn request_document_transition(
        &mut self,
        ctx: &egui::Context,
        transition: DocumentTransition,
    ) {
        if self.network_close_rx.is_some() || self.document_save.has_save_conflict() {
            return;
        }
        if self.online_networks.blocks_transition() {
            self.notice_online_operation_pending();
            return;
        }
        self.flush_coverage_edit();
        self.network_document.cancel_load();
        self.network_document.transition = Some(transition);
        self.network_document.close_error = None;
        if !self.document_save.is_saving() && !self.online_networks.is_saving() {
            self.check_document_transition(ctx);
        }
    }

    pub(crate) fn resume_document_transition(&mut self, ctx: &egui::Context) {
        self.show_new_network_confirm = false;
        self.check_document_transition(ctx);
    }

    /// Compares the live document to the saved baseline on a worker and replies
    /// with `NetworkCloseReply::Checked`; the UI thread decides whether to prompt.
    fn check_document_transition(&mut self, ctx: &egui::Context) {
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        let capture = self.capture_document();
        let saved = self.network_document.saved.clone();
        let authored_selections = self.network_document.authored_selections();
        let epoch = self.network_document.epoch;
        let revision = self.network_document.revision;
        let (tx, rx) = mpsc::channel();
        self.network_close_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let current = capture.authored_state();
            let changed = saved
                .as_ref()
                .is_none_or(|saved| !same_document(&current, saved, &authored_selections));
            let _ = tx.send(NetworkCloseReply::Checked {
                epoch,
                revision,
                changed,
            });
            ctx.request_repaint();
        });
    }

    pub(crate) fn save_and_new_network(&mut self, ctx: &egui::Context) {
        self.network_document.close_error = None;
        self.request_document_save(ctx, false);
    }

    pub(crate) fn poll_new_network(&mut self, ctx: &egui::Context) {
        let Some(rx) = self.network_close_rx.as_ref() else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.network_close_rx = None;
                self.network_document.cancel_load();
                self.cancel_document_transition();
                self.error_dialog = Some(
                    "The network operation did not finish. Your current network is still open."
                        .into(),
                );
                return;
            }
        };
        self.network_close_rx = None;
        match reply {
            NetworkCloseReply::RecoveryPrepared {
                request,
                lease,
                record,
                mesh,
            } => {
                if self.network_document.finish_load(request) {
                    self.finish_recovery_document(*record, mesh, lease, ctx);
                }
            }
            NetworkCloseReply::RecoveryFailed { request, message } => {
                // A load that was superseded or canceled failed on purpose; say nothing.
                if self.network_document.is_current_load(request) {
                    self.network_document.cancel_load();
                    self.cancel_document_transition();
                    self.error_dialog = Some(format!(
                        "Could not restore the recovered network: {message}. Your current network is still open."
                    ));
                }
            }
            NetworkCloseReply::SourcePrepared {
                request,
                mesh,
                baseline,
            } => {
                if !self.network_document.finish_load(request) {
                    return;
                }
                self.create_new_network(ctx);
                self.mesh = mesh;
                self.network_document.replace(baseline);
                self.document_save.mark_changed();
                self.trigger_recalculation(ctx, None);
                if let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
                    self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
                }
            }
            NetworkCloseReply::SourcePreparationFailed { request, message } => {
                if self.network_document.finish_load(request) {
                    self.error_dialog = Some(message);
                }
            }
            NetworkCloseReply::OpenSelected { epoch, path } => {
                if epoch != self.network_document.epoch {
                    return;
                }
                if let Some(path) = path {
                    // Edits from an import arriving while the picker was open
                    // get the same decision as edits made before choosing Open.
                    self.request_open_network(ctx, Some(path));
                }
            }
            NetworkCloseReply::Checked {
                epoch,
                revision,
                changed,
            } => {
                if epoch != self.network_document.epoch {
                    return;
                }
                self.flush_open_node_edit();
                self.commit_systems_edit();
                self.commit_groups_edit();
                if revision != self.network_document.revision {
                    self.check_document_transition(ctx);
                } else if changed && self.is_online_network() && !self.online_networks.is_busy() {
                    self.request_online_save(ctx);
                } else if changed {
                    self.show_new_network_confirm = true;
                } else {
                    self.continue_document_transition(ctx);
                }
            }
        }
    }

    /// Drops the pending transition and its prompt; the current document stays open.
    pub(crate) fn cancel_document_transition(&mut self) {
        self.cancel_bundle_adoption();
        self.network_document.transition = None;
        self.network_document.close_error = None;
        self.show_new_network_confirm = false;
    }

    /// Runs the pending transition once unsaved changes are resolved (saved,
    /// discarded, or none).
    pub(crate) fn continue_document_transition(&mut self, ctx: &egui::Context) {
        self.show_new_network_confirm = false;
        self.network_document.close_error = None;
        match self.network_document.transition.take() {
            Some(DocumentTransition::Starter(scenario)) => self.start_starter(ctx, scenario),
            Some(DocumentTransition::New) => self.create_new_network(ctx),
            Some(DocumentTransition::Quit) => {
                self.begin_document_shutdown(ctx);
            }
            Some(DocumentTransition::InstallUpdate) => self.begin_update_installation(ctx),
            Some(DocumentTransition::Recover(record)) => {
                self.restore_recovery_document(*record, ctx)
            }
            Some(DocumentTransition::SourceImport) => self.prepare_source_import(ctx),
            Some(DocumentTransition::Open { path, remember }) => {
                self.load_network_async(path, remember)
            }
            Some(DocumentTransition::Online(target)) => {
                self.start_online_load(ctx, target);
            }
            None => {}
        }
    }

    /// Builds, on a worker, a fresh network holding the staged source-import
    /// nodes and the current system and group catalogs. Replies with `SourcePrepared`.
    pub(crate) fn prepare_source_import(&mut self, ctx: &egui::Context) {
        let Some(nodes) = self.document_save.staged_nodes.take() else {
            return;
        };
        let systems = self.mesh.systems.clone();
        let groups = self.mesh.groups.clone();
        let group_target = self.imports.online_import_group_target.clone();
        let request = self.network_document.begin_load();
        let cancel = self.network_document.load_cancel.clone();
        let (tx, rx) = mpsc::channel();
        self.network_close_rx = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut mesh = MeshNetworkForImport::new();
            mesh.systems = systems;
            mesh.groups = groups;
            let baseline = Arc::new(mesh.to_state());
            let target_group_ids = mesh.resolve_import_group_target(&group_target);
            for mut node in nodes {
                if cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return;
                }
                if let Some(id) = node.system_id.as_deref()
                    && mesh.materialize_builtin_system(id).is_none()
                {
                    let _ = tx.send(NetworkCloseReply::SourcePreparationFailed {
                        request,
                        message: format!("{} refers to missing radio profile {id}. Choose an available profile in Node Sources, then retry.", node.name),
                    });
                    ctx.request_repaint();
                    return;
                }
                for group_id in &target_group_ids {
                    node.add_group(group_id.clone());
                }
                mesh.add_node(node);
            }
            let _ = tx.send(NetworkCloseReply::SourcePrepared {
                request,
                mesh,
                baseline,
            });
            ctx.request_repaint();
        });
    }

    /// Replaces the open document with an empty network and clears every piece
    /// of state derived from the old one, including in-flight imports.
    pub(crate) fn create_new_network(&mut self, ctx: &egui::Context) {
        self.leave_starter(ctx);
        self.node_import
            .cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        self.node_import.cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.node_import.importing_nodes = Arc::new(std::sync::atomic::AtomicBool::new(false));
        self.node_import.fetched_nodes = Arc::new(std::sync::Mutex::new(None));
        self.node_import.fetch_error = Arc::new(std::sync::Mutex::new(None));
        self.node_import.status_logs = Arc::new(std::sync::Mutex::new(Vec::new()));
        self.site_scan.import_rx = None;
        self.site_scan.suppression_work.cancel();
        self.mesh = crate::graph::routing::MeshNetwork::new();
        self.vectors.import.cancel();
        self.vectors.overlays.clear();
        self.current_network_path = None;
        self.coverage_settings.workspace_ready = true;
        self.coverage_settings.hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
        self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
        self.reset_history();
        self.node_edit.editing_node = None;
        self.node_edit.bulk_editing_nodes = None;
        self.link_inspection.evaluate_link = None;
        self.dragging_node = None;
        self.amateur.selected.clear();
        self.selection.prev_selected_hams.clear();
        self.restore_coverage_workspace();
        self.mesh.config.coverage_workspace = Some(self.coverage_workspace());
        self.link_inspection.selected_link = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.preview_link_eval = None;
        self.link_inspection.selected_link_details = None;
        self.link_inspection.hovered_link = None;
        self.invalidate_node_health();
        self.graph_display.independent_paths.unpin();
        self.clear_node_site_scores();
        self.reset_network_document();
        self.trigger_coverage_for_selection(ctx, false);
        self.trigger_recalculation(ctx, None);
        // Leave the empty network unsaved so it cannot overwrite the file the
        // user just chose to preserve with Save and Continue.
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::models::{DirectedLink, NodeProfile};
    use crate::graph::routing::MeshNetwork;

    fn network() -> MeshState {
        let mut mesh = MeshNetwork::new();
        mesh.add_node(NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            ..Default::default()
        });
        mesh.add_node(NodeProfile {
            id: 2,
            name: "Valley".into(),
            ..Default::default()
        });
        mesh.to_state()
    }

    fn selecting(state: &MeshState, selection: &[NodeId]) -> MeshState {
        let mut state = state.clone();
        let workspace = state.config.coverage_workspace.get_or_insert_default();
        workspace.selected_nodes = selection.to_vec();
        workspace.selection_order = selection.to_vec();
        state
    }

    #[test]
    fn selection_is_an_edit_only_once_its_coverage_was_newly_solved() {
        let saved = selecting(&network(), &[1]);
        let mut document = NetworkDocumentState::default();
        document.replace(Arc::new(saved.clone()));
        let viewing = selecting(&saved, &[2]);
        assert!(same_document(
            &viewing,
            &saved,
            &document.authored_selections()
        ));

        // Coverage for another selection does not make this one worth saving.
        document.coverage_solved(vec![1, 2]);
        assert!(same_document(
            &viewing,
            &saved,
            &document.authored_selections()
        ));

        document.coverage_solved(vec![2]);
        assert!(!same_document(
            &viewing,
            &saved,
            &document.authored_selections()
        ));
        // Returning to the saved selection leaves nothing to save.
        assert!(same_document(
            &saved,
            &saved,
            &document.authored_selections()
        ));

        // Other workspace settings stay edits whatever the selection.
        let mut restyled = selecting(&saved, &[2]);
        restyled.config.coverage_workspace.as_mut().unwrap().opacity = 0.25;
        assert!(!same_document(&restyled, &saved, &[]));
    }

    #[test]
    fn saving_clears_only_coverage_solved_before_the_snapshot() {
        let mut document = NetworkDocumentState::default();
        document.replace(Arc::new(network()));
        document.coverage_solved(vec![1]);
        document.begin_explicit_save(7);
        document.coverage_solved(vec![2]);
        assert!(document.saved(document.epoch, 7, Arc::new(network())));
        assert_eq!(document.authored_selections(), [vec![2]]);

        document.replace(Arc::new(network()));
        assert!(document.authored_selections().is_empty());
    }

    #[test]
    fn loaded_baseline_keeps_authored_content_without_computed_links() {
        let mut state = network();
        state.links.push(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 12.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        let mesh = MeshNetwork::from_state(state.clone());
        let baseline = loaded_document_baseline(&mesh);
        assert!(baseline.links.is_empty());
        assert!(same_document(&state, &baseline, &[]));
        assert_eq!(Arc::strong_count(&baseline), 1);
    }

    #[test]
    fn shutdown_invalidates_pending_loads_and_explicit_save_completions() {
        let state = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(state.clone());
        let load = document.begin_load();
        let cancel = document.load_cancel.clone();
        let epoch = document.epoch;
        document.latest_explicit_write_id = 1;
        document.seal_for_shutdown();
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!document.loading);
        assert!(!document.finish_load(load));
        assert!(!document.saved(epoch, 1, state.clone()));
        assert!(!document.activate_save(epoch, 1, state));
    }

    #[test]
    fn latest_network_load_wins_in_either_completion_order() {
        for newest_finishes_first in [false, true] {
            let mut document = NetworkDocumentState::default();
            document.replace(Arc::new(network()));
            let startup = document.begin_load();
            let selected = document.begin_load();
            assert_ne!(
                startup, selected,
                "each load must identify its requested file"
            );
            let completions = if newest_finishes_first {
                [selected, startup]
            } else {
                [startup, selected]
            };
            let mut accepted = Vec::new();
            for request in completions {
                if document.accepts_load(request) {
                    accepted.push(request);
                    document.replace(Arc::new(network()));
                }
            }
            assert_eq!(accepted, vec![selected]);
        }
    }

    #[test]
    fn authored_edits_during_loading_retain_the_current_document() {
        let mut document = NetworkDocumentState::default();
        document.replace(Arc::new(network()));
        let request = document.begin_load();
        document.changed();
        assert!(!document.finish_load(request));
        assert!(!document.loading);
        assert!(document.saved.is_some());
    }

    #[test]
    fn only_the_awaited_load_can_report_edits_made_while_loading() {
        let mut document = NetworkDocumentState::default();
        document.replace(Arc::new(network()));
        let canceled = document.begin_load();
        document.cancel_load();
        assert!(!document.is_current_load(canceled));
        assert!(!document.finish_load(canceled));

        let superseded = document.begin_load();
        let awaited = document.begin_load();
        document.changed();
        assert!(!document.is_current_load(superseded));
        assert!(document.is_current_load(awaited));
        assert!(!document.finish_load(awaited));
        assert!(!document.is_current_load(superseded));
    }

    #[test]
    fn canceled_load_never_replaces_current_document() {
        let mut document = NetworkDocumentState::default();
        document.replace(Arc::new(network()));
        let request = document.begin_load();
        let cancel = document.load_cancel.clone();
        document.cancel_load();
        assert!(cancel.load(std::sync::atomic::Ordering::Relaxed));
        assert!(!document.finish_load(request));
    }

    #[test]
    fn replacing_the_network_invalidates_pending_loads_and_saves() {
        let mut document = NetworkDocumentState::default();
        let old = Arc::new(network());
        document.replace(old.clone());
        let request = document.begin_load();
        let epoch = document.epoch;
        document.latest_explicit_write_id = 1;
        document.replace(Arc::new(network()));
        assert!(!document.accepts_load(request));
        assert!(!document.saved(epoch, 1, old.clone()));
        assert!(!document.activate_save(epoch, 1, old));
    }

    #[test]
    fn autosave_completion_does_not_invalidate_the_selected_load() {
        let state = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(state.clone());
        let request = document.begin_load();
        assert!(document.saved(document.epoch, 1, state));
        assert!(document.accepts_load(request));
    }

    #[test]
    fn unchanged_or_reverted_network_does_not_need_confirmation() {
        let saved = network();
        let mut current = saved.clone();
        assert!(same_document(&current, &saved, &[]));
        current.nodes[0].name = "Edited".into();
        assert!(!same_document(&current, &saved, &[]));
        current.nodes[0] = saved.nodes[0].clone();
        assert!(same_document(&current, &saved, &[]));
    }

    #[test]
    fn node_system_and_network_settings_changes_need_confirmation() {
        let saved = network();
        let mut current = saved.clone();
        current.nodes.pop();
        assert!(!same_document(&current, &saved, &[]));
        let mut current = saved.clone();
        current.systems.clear();
        assert!(!same_document(&current, &saved, &[]));
        let mut current = saved.clone();
        current.frequency_mhz += 1.0;
        assert!(!same_document(&current, &saved, &[]));
        let mut current = saved.clone();
        current.config.coverage_range_m += 100.0;
        assert!(!same_document(&current, &saved, &[]));
    }

    #[test]
    fn recalculated_links_order_and_id_allocator_do_not_dirty_the_network() {
        let saved = network();
        let mut current = saved.clone();
        current.nodes.reverse();
        current.next_node_id += 1;
        current.links.push(DirectedLink {
            source_id: 1,
            target_id: 2,
            path_loss_db: 100.0,
            snr_db: 12.0,
            rsl_dbm: -80.0,
            receiver_noise: None,
            provenance: Default::default(),
        });
        assert!(same_document(&current, &saved, &[]));
    }

    #[test]
    fn a_save_from_the_previous_network_cannot_mark_a_new_network_clean() {
        let original = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(original.clone());
        let old_epoch = document.epoch;
        let mut new_network = (*original).clone();
        new_network.nodes.clear();
        document.replace(Arc::new(new_network.clone()));
        assert!(!document.saved(old_epoch, 1, original));
        assert!(same_document(
            &new_network,
            document.saved.as_ref().unwrap(),
            &[]
        ));
    }

    #[test]
    fn saving_a_snapshot_does_not_hide_edits_made_while_it_was_written() {
        let original = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(original.clone());
        let snapshot = original.clone();
        let mut current = (*original).clone();
        current.nodes[0].name = "Edit during save".into();
        document.changed();
        let checked_revision = document.revision;
        assert!(document.saved(document.epoch, 1, snapshot));
        assert_ne!(checked_revision, document.revision);
        assert!(!same_document(
            &current,
            document.saved.as_ref().unwrap(),
            &[]
        ));
    }

    #[test]
    fn save_before_new_network_round_trips_and_failed_save_preserves_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("current.json");
        let saved = network();
        super::super::actions::write_network_snapshot_ordered(&path, &saved, 1, None).unwrap();
        let (loaded, _) = crate::network_file::read_network_file(&path).unwrap();
        assert!(same_document(&saved, &loaded.to_state(), &[]));
        let original_bytes = std::fs::read(&path).unwrap();
        let mut invalid = saved.clone();
        invalid.nodes[0].lat = f64::NAN;
        assert!(
            super::super::actions::write_network_snapshot_ordered(&path, &invalid, 2, None)
                .is_err()
        );
        assert_eq!(original_bytes, std::fs::read(&path).unwrap());
    }

    #[test]
    fn delayed_older_save_cannot_overwrite_save_and_continue() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("current.json");
        let old = network();
        let mut newer = old.clone();
        newer.nodes[0].name = "Changes preserved by Save and Continue".into();
        super::super::actions::write_network_snapshot_ordered(&path, &newer, 2, None).unwrap();
        assert!(
            super::super::actions::write_network_snapshot_ordered(&path, &old, 1, None).is_err()
        );
        let (loaded, _) = crate::network_file::read_network_file(&path).unwrap();
        assert!(same_document(&newer, &loaded.to_state(), &[]));
    }

    #[test]
    fn delayed_save_completion_cannot_replace_a_newer_saved_baseline() {
        let old = Arc::new(network());
        let mut new_state = (*old).clone();
        new_state.nodes[0].name = "New save".into();
        let newer = Arc::new(new_state);
        let mut document = NetworkDocumentState::default();
        document.replace(old.clone());
        assert!(document.saved(document.epoch, 2, newer.clone()));
        assert!(!document.saved(document.epoch, 1, old));
        assert!(same_document(&newer, document.saved.as_ref().unwrap(), &[]));
    }

    #[test]
    fn autosaving_previous_file_does_not_cancel_save_as_selection() {
        let original = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(original.clone());
        document.latest_explicit_write_id = 10;
        let mut current = (*original).clone();
        current.nodes[0].name = "Edit after Save As started".into();
        assert!(document.saved(document.epoch, 11, Arc::new(current.clone())));
        assert!(document.activate_save(document.epoch, 10, original));
        assert!(!same_document(
            &current,
            document.saved.as_ref().unwrap(),
            &[]
        ));
    }

    #[test]
    fn older_save_as_cannot_reactivate_a_previously_selected_file() {
        let original = Arc::new(network());
        let mut document = NetworkDocumentState::default();
        document.replace(original.clone());
        document.latest_explicit_write_id = 20;
        assert!(!document.activate_save(document.epoch, 19, original));
    }
}
