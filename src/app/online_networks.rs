//! Desktop lifecycle for pasted and published online networks.

use super::RidgeCastApp;
use super::network_document::{DocumentTransition, NetworkLoadRequest, loaded_document_baseline};
use super::online_api::{
    Access, Invite, NetworkSummary, OnlineClient, OnlineError, OwnerFile, ShareLink, SharedData,
    Snapshot, WorkingConnection, WorkingFile, new_request_id,
};
use crate::graph::models::NodeProfile;
use crate::graph::routing::{MeshNetwork, MeshState};
use egui::Context;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

mod conflict;
mod conflict_ui;
mod field_merge;
mod freshness;
mod local_update;
mod owner_workflow;
mod publisher;
mod ui;
mod working_session;
use publisher::PublisherSession;
use working_session::{SyncState, Transfer};

pub(crate) use owner_workflow::OwnerCreation;

#[derive(Clone)]
pub(crate) enum OnlineTarget {
    Invitation(ShareLink),
    Publisher(OnlineClient, String, bool),
    Refresh(OnlineClient, String),
    Admin {
        file: OwnerFile,
        path: PathBuf,
    },
    Working {
        file: Box<WorkingFile>,
        path: PathBuf,
    },
    Create(Box<OwnerCreation>),
}

struct ActiveNetwork {
    client: Option<OnlineClient>,
    file: WorkingFile,
    path: PathBuf,
    written_revision: u64,
    sync: working_session::SyncState,
    pending_shared: bool,
    retry_at: Option<Instant>,
    was_offline: bool,
    revoked: bool,
    managed_publisher: bool,
    freshness: freshness::Freshness,
}

#[derive(Default)]
pub(crate) struct OnlineNetworks {
    active: Option<ActiveNetwork>,
    pending: Option<Pending>,
    publisher: Option<PublisherSession>,
    editor_baseline: Option<NodeProfile>,
    local_update: local_update::LocalUpdate,
    drag_sync_pending: bool,
    published: Option<Vec<NetworkSummary>>,
    invites: Vec<Invite>,
    invite_list_loaded: bool,
    dialog: Option<ui::Dialog>,
    status: Option<String>,
    freshness_check: Option<freshness::PendingCheck>,
    conflict_preview: Option<conflict_ui::PreparedReview>,
}

struct Pending {
    receiver: mpsc::Receiver<Reply>,
    epoch: u64,
    kind: Job,
}

#[derive(Clone, Copy, PartialEq)]
enum Job {
    Open {
        request: NetworkLoadRequest,
        refresh: bool,
    },
    Save,
    Copy,
    Publish,
    Publisher,
    ReconnectPublisher,
    ApplyConflict {
        request: NetworkLoadRequest,
    },
    Invite,
    OwnerPath,
    ReadOwner,
    Create {
        request: NetworkLoadRequest,
    },
}

enum Reply {
    Opened(Box<Opened>),
    WorkingSaved(Box<working_session::SavedWork>, bool),
    Cancelled,
    LocalCopySaved,
    Published(
        PublisherSession,
        NetworkSummary,
        Option<Vec<NetworkSummary>>,
    ),
    Publisher(PublisherSession, Vec<NetworkSummary>),
    PublisherReconnected(PublisherSession, Box<Snapshot>),
    ReviewReady(Box<conflict_ui::PreparedReview>),
    Invites(Vec<Invite>),
    InviteCreated(String, ShareLink, Option<Vec<Invite>>),
    InviteRevoked(String, Option<Vec<Invite>>),
    InviteOutcomeUnknown(OnlineError, &'static str),
    Unpublished(String),
    OwnerSelected(OwnerFile, PathBuf),
    WorkingSelected(Box<WorkingFile>, PathBuf),
    OwnerPath(Box<OwnerCreation>),
    OwnerCreated(PublisherSession, Box<Reply>),
    ResumeOwner(OwnerFile, PathBuf),
    OwnerCreateFailed {
        error: OnlineError,
        saved: Option<(OwnerFile, PathBuf)>,
    },
    Failed(OnlineError),
    CopyFailed(String),
}

struct Opened {
    client: Option<OnlineClient>,
    file: WorkingFile,
    path: PathBuf,
    mesh: MeshNetwork,
    baseline: Arc<MeshState>,
    refresh: bool,
    connected: bool,
    checked_at: Option<u64>,
    pending: bool,
    credential_notice: Option<String>,
}

fn can_edit_nodes(access: Option<Access>, revoked: bool) -> bool {
    !revoked
        && matches!(
            access,
            None | Some(Access::Edit | Access::Publisher | Access::Admin)
        )
}

fn can_edit_catalog(access: Option<Access>, revoked: bool) -> bool {
    !revoked && matches!(access, None | Some(Access::Publisher | Access::Admin))
}

impl OnlineNetworks {
    fn publisher_client(&self) -> Option<&OnlineClient> {
        self.publisher.as_ref().map(|session| &session.client)
    }

    pub(crate) fn is_busy(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn is_saving(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|job| job.kind == Job::Save)
    }

    pub(crate) fn blocks_transition(&self) -> bool {
        self.pending.as_ref().is_some_and(|job| {
            matches!(
                job.kind,
                Job::Copy
                    | Job::Publish
                    | Job::Invite
                    | Job::OwnerPath
                    | Job::Create { .. }
                    | Job::ApplyConflict { .. }
                    | Job::Open { refresh: true, .. }
            )
        })
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.active
            .as_ref()
            .map(|active| active.file.snapshot.title.as_str())
    }

    pub(crate) fn access_ended(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.revoked)
    }

    pub(crate) fn reset_document(&mut self) {
        self.active = None;
        self.editor_baseline = None;
        self.drag_sync_pending = false;
        self.invites.clear();
        self.invite_list_loaded = false;
        self.status = None;
        self.conflict_preview = None;
    }

    fn spawn(
        &mut self,
        ctx: &Context,
        epoch: u64,
        kind: Job,
        work: impl FnOnce() -> Reply + Send + 'static,
    ) {
        let (sender, receiver) = mpsc::channel();
        self.pending = Some(Pending {
            receiver,
            epoch,
            kind,
        });
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = sender.send(work());
            ctx.request_repaint();
        });
    }

    fn retire_open(&mut self) -> bool {
        if self
            .pending
            .as_ref()
            .is_some_and(|pending| matches!(pending.kind, Job::Open { refresh: false, .. }))
        {
            // Its blocking GET can finish later, but this receiver is retired.
            self.pending.take();
            true
        } else {
            false
        }
    }
}

impl RidgeCastApp {
    fn remember_publisher_session(&mut self, session: PublisherSession) {
        let origin = session.client.origin();
        if self
            .online_networks
            .publisher_client()
            .is_some_and(|client| client.origin() != origin)
        {
            self.online_networks.published = None;
        }
        if self
            .interface_preferences
            .online_publisher_origin
            .as_deref()
            != Some(origin)
        {
            self.interface_preferences.online_publisher_origin = Some(origin.to_owned());
            self.save_interface_preferences();
        }
        if let Some(notice) = session.notice {
            match &mut self.online_networks.status {
                Some(status) => {
                    status.push(' ');
                    status.push_str(notice);
                }
                status => *status = Some(notice.to_owned()),
            }
        }
        self.online_networks.publisher = Some(session);
    }

    pub(crate) fn notice_online_operation_pending(&mut self) {
        self.online_networks.status = Some(
            "Finish the current online operation before opening another network or closing RidgeCast."
                .into(),
        );
    }

    pub(crate) fn is_online_network(&self) -> bool {
        self.online_networks.active.is_some()
    }

    pub(crate) fn can_edit_shared_nodes(&self) -> bool {
        self.online_networks
            .active
            .as_ref()
            .is_none_or(|active| can_edit_nodes(Some(active.file.snapshot.access), active.revoked))
    }

    pub(crate) fn can_edit_shared_catalog(&self) -> bool {
        self.online_networks.active.as_ref().is_none_or(|active| {
            can_edit_catalog(Some(active.file.snapshot.access), active.revoked)
        })
    }

    pub(crate) fn online_history_blocker(&self) -> Option<&'static str> {
        if self.online_networks.access_ended() {
            Some("Shared access ended. Export a standalone copy to continue editing.")
        } else if self.online_networks.is_saving() {
            Some("Wait for the current save and sync operation to finish.")
        } else {
            None
        }
    }

    pub(crate) fn online_save_blocker(&self) -> Option<&'static str> {
        self.online_networks
            .is_busy()
            .then_some("Wait for the current online network operation to finish.")
    }

    fn online_permitted(&self) -> bool {
        self.terrain_manager.download_control_state()
            != crate::engine::download_tracker::DownloadControlState::Offline
    }

    fn start_online_action(&mut self) -> bool {
        let error = if !self.online_permitted() {
            "Turn off Work Offline in Settings to contact a shared network."
        } else if self.online_networks.pending.is_some() {
            "Wait for the current online network operation to finish."
        } else {
            self.online_networks.status = None;
            return true;
        };
        self.online_networks.status = Some(error.into());
        false
    }

    pub(crate) fn start_online_load(&mut self, ctx: &Context, target: OnlineTarget) {
        let cached = matches!(&target, OnlineTarget::Working { .. });
        if if cached {
            self.online_networks.is_busy()
        } else {
            !self.start_online_action()
        } {
            return;
        }
        let request = self.network_document.begin_load();
        if let OnlineTarget::Create(creation) = target {
            self.start_owner_creation(ctx, request, *creation);
            return;
        }
        let refresh = matches!(target, OnlineTarget::Refresh(..));
        let saved = self
            .online_networks
            .active
            .as_ref()
            .filter(|_| refresh)
            .map(|active| (active.file.clone(), active.path.clone()));
        let publisher = self.online_networks.publisher_client().cloned();
        self.online_networks.dialog = Some(
            if matches!(
                &target,
                OnlineTarget::Admin { .. } | OnlineTarget::Working { .. }
            ) {
                ui::Dialog::opening_owner()
            } else if matches!(&target, OnlineTarget::Publisher(_, _, true)) {
                ui::Dialog::opening_managed()
            } else {
                ui::Dialog::opening()
            },
        );
        let cancel = self.network_document.load_cancel.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::Open { request, refresh },
            move || {
                if cancel.load(Ordering::Relaxed) {
                    return Reply::Cancelled;
                }
                let result = match target {
                    OnlineTarget::Admin { file, path } => {
                        return owner_workflow::open_owner_file(file, path, &cancel);
                    }
                    OnlineTarget::Working { file, path } => {
                        WorkingFile::load(&path).and_then(|latest| {
                            if !file.connection.same_scope(&latest.connection) {
                                return Err(OnlineError::OwnerFileChanged);
                            }
                            working_session::reopen_file(latest, path, publisher.as_ref())
                        })
                    }
                    OnlineTarget::Invitation(link) => {
                        let invitation = zeroize::Zeroizing::new(link.format_for_copy());
                        let connection = WorkingConnection::for_link(link);
                        working_session::default_path(&connection, Some(invitation.as_str()))
                            .and_then(|path| {
                                Self::open_or_create_working(connection, path, None, &cancel)
                            })
                    }
                    OnlineTarget::Publisher(client, id, _) => WorkingConnection::for_publisher(
                        client.origin(),
                        &id,
                    )
                    .and_then(|connection| {
                        let path = working_session::default_path(&connection, None)?;
                        Self::open_or_create_working(connection, path, Some(client), &cancel)
                    }),
                    OnlineTarget::Refresh(client, id) => match saved {
                        Some((mut file, path)) => client.open(&id).and_then(|snapshot| {
                            if cancel.load(Ordering::Relaxed) {
                                return Err(OnlineError::Offline);
                            }
                            // A refresh is read-only with respect to pending shared edits.
                            // Conflict recovery is the only path that can rebase a draft.
                            if file.sync_blocked || working_session::has_pending(&file) {
                                return Err(OnlineError::Conflict);
                            }
                            let mut state =
                                snapshot.data.clone().into_mesh_state(snapshot.next_node_id);
                            if file.snapshot.epoch == snapshot.epoch {
                                preserve_workspace(&mut state, &file.local, &file.snapshot);
                            }
                            file.local = Arc::new(state);
                            file.snapshot = Arc::new(snapshot);
                            file.prepared = None;
                            file.prepared_scope = None;
                            file.sync_blocked = false;
                            file.recovery = None;
                            file.epoch_drafts = Default::default();
                            file.last_loaded_at = working_session::unix_seconds();
                            Ok(working_session::open_file(
                                file,
                                path,
                                Some(client),
                                true,
                                true,
                            ))
                        }),
                        None => Err(OnlineError::InvalidOwnerFile),
                    },
                    OnlineTarget::Create(_) => unreachable!("creation has its own worker"),
                };
                if cancel.load(Ordering::Relaxed) {
                    return Reply::Cancelled;
                }
                match result {
                    Ok(opened) => Reply::Opened(Box::new(opened)),
                    Err(error) => Reply::Failed(error),
                }
            },
        );
    }

    fn open_or_create_working(
        connection: WorkingConnection,
        path: PathBuf,
        publisher: Option<OnlineClient>,
        cancel: &std::sync::atomic::AtomicBool,
    ) -> Result<Opened, OnlineError> {
        let client = connection
            .client(publisher.as_ref())?
            .ok_or(OnlineError::Denied)?;
        if path
            .try_exists()
            .map_err(|_| OnlineError::OwnerFileUnavailable)?
        {
            let file = WorkingFile::load(&path)?;
            if !file.connection.same_scope(&connection) {
                return Err(OnlineError::InvalidOwnerFile);
            }
            // Use the file's stored scope even when a fresh link led to this path.
            let client = file.connection.client(publisher.as_ref())?;
            return Ok(working_session::open_file(file, path, client, false, false));
        }
        let snapshot = client.open(connection.id())?;
        if cancel.load(Ordering::Relaxed) {
            return Err(OnlineError::Offline);
        }
        let state = snapshot.data.clone().into_mesh_state(snapshot.next_node_id);
        let parent = path.parent().ok_or(OnlineError::InvalidOwnerFile)?;
        std::fs::create_dir_all(parent).map_err(|_| OnlineError::OwnerFileUnavailable)?;
        let mut file = working_session::new_file(connection, snapshot, state);
        file.write_new(&path)?;
        Ok(working_session::open_file(
            file,
            path,
            Some(client),
            true,
            false,
        ))
    }

    pub(crate) fn request_online_save(&mut self, ctx: &Context) {
        if self.online_save_blocker().is_some() {
            return;
        }
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let state = if !self.online_permitted()
            && !matches!(active.sync, SyncState::Conflict | SyncState::AccessEnded)
        {
            SyncState::Offline
        } else if active.sync == SyncState::LocalError {
            if active.client.is_some() {
                SyncState::Checking
            } else {
                SyncState::CredentialsRequired
            }
        } else {
            active.sync
        };
        self.write_online_work(ctx, Transfer::Local(state), None);
    }

    fn write_online_work(
        &mut self,
        ctx: &Context,
        transfer: Transfer,
        staged_node: Option<NodeProfile>,
    ) {
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let client = active.client.clone();
        let file = active.file.clone();
        let path = active.path.clone();
        let capture = self.capture_document();
        let terrain = self.terrain_manager.clone();
        let revision = self.network_document.revision;
        let epoch = self.network_document.epoch;
        self.online_networks.spawn(ctx, epoch, Job::Save, move || {
            let partial = staged_node.is_some();
            let mut local = capture.authored_state();
            if let Some(before) = staged_node {
                keep_editor_draft_out_of_save(Arc::make_mut(&mut local), before);
            }
            match working_session::save_work(
                file,
                &path,
                local,
                revision,
                client.as_ref(),
                transfer,
                || {
                    terrain.download_control_state()
                        != crate::engine::download_tracker::DownloadControlState::Offline
                },
            ) {
                Ok(saved) => Reply::WorkingSaved(Box::new(saved), partial),
                Err(error) => Reply::CopyFailed(format!(
                    "Could not save this network's working file. {error}"
                )),
            }
        });
    }

    pub(crate) fn poll_online_workspace(&mut self, ctx: &Context) {
        let offline = !self.online_permitted();
        let paused = self.online_networks.is_busy()
            || self.network_document.transition.is_some()
            || self.network_document.loading
            || self.dragging_node.is_some();
        let staged = self
            .online_networks
            .editor_baseline
            .as_ref()
            .filter(|before| {
                self.mesh
                    .get_node(before.id)
                    .is_some_and(|current| !same_shared_node(current, before))
            });
        let drag_pending = self.online_networks.drag_sync_pending;
        let Some(active) = self.online_networks.active.as_mut() else {
            return;
        };
        if active.was_offline && !offline && !active.file.sync_blocked && !active.revoked {
            active.sync = if active.client.is_some() {
                SyncState::Checking
            } else {
                SyncState::CredentialsRequired
            };
            active.retry_at = None;
        }
        active.was_offline = offline;
        if paused || (staged.is_some() && !drag_pending) {
            return;
        }
        let changed = active.written_revision != self.network_document.revision;
        let online = !offline && !active.revoked;
        let due = active.retry_at.is_none_or(|when| Instant::now() >= when);
        let check_connection = active.sync.retryable();
        let upload = online && active.client.is_some() && !active.file.sync_blocked;
        let transport_due = upload
            && due
            && (check_connection
                || (active.pending_shared && active.sync == working_session::SyncState::InSync));
        if ((changed || drag_pending)
            && (active.sync != working_session::SyncState::LocalError || due))
            || transport_due
        {
            let transfer = if upload && due {
                Transfer::Online { check_connection }
            } else {
                let state = if offline
                    && !matches!(active.sync, SyncState::Conflict | SyncState::AccessEnded)
                {
                    SyncState::Offline
                } else {
                    active.sync
                };
                Transfer::Local(state)
            };
            let staged_node = staged.cloned();
            self.online_networks.drag_sync_pending = false;
            self.write_online_work(ctx, transfer, staged_node);
        } else if (upload || changed)
            && let Some(when) = active.retry_at
        {
            ctx.request_repaint_after(when.saturating_duration_since(Instant::now()));
        }
    }

    pub(crate) fn request_online_copy(&mut self, ctx: &Context) {
        if self.online_networks.pending.is_some() {
            return;
        }
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        self.flush_coverage_edit();
        let capture = self.capture_document();
        self.online_networks
            .spawn(ctx, self.network_document.epoch, Job::Copy, move || {
                let path = pollster::block_on(
                    rfd::AsyncFileDialog::new()
                        .set_file_name("network-copy.json")
                        .add_filter("Network JSON", &["json"])
                        .add_filter("RidgeCast network", &["ridgecast"])
                        .add_filter("Network YAML", &["yaml", "yml"])
                        .save_file(),
                );
                let Some(path) = path else {
                    return Reply::Cancelled;
                };
                let state = capture.authored_state();
                match crate::network_file::write_network_file(path.path(), &state) {
                    Ok(()) => Reply::LocalCopySaved,
                    Err(message) => Reply::CopyFailed(message),
                }
            });
    }

    fn request_online_refresh(&mut self, ctx: &Context) {
        if self.online_refresh_blocker().is_none()
            && let Some(active) = self.online_networks.active.as_ref()
            && let Some(client) = &active.client
        {
            let target = OnlineTarget::Refresh(client.clone(), active.file.snapshot.id.clone());
            self.request_document_transition(ctx, DocumentTransition::Online(target));
        }
    }

    fn cancel_online_open(&mut self) {
        if self.online_networks.retire_open() {
            self.network_document.cancel_load();
        }
    }

    pub(crate) fn poll_online_network(&mut self, ctx: &Context) {
        self.poll_online_freshness(ctx);
        let Some(pending) = &self.online_networks.pending else {
            return;
        };
        if let Job::Open {
            request,
            refresh: false,
        } = pending.kind
            && !self.network_document.is_current_load(request)
        {
            self.online_networks.retire_open();
            return;
        }
        let reply = match pending.receiver.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(120));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => Reply::CopyFailed(
                "The online operation stopped. Your current network is still open.".into(),
            ),
        };
        let kind = pending.kind;
        let epoch = pending.epoch;
        self.online_networks.pending = None;
        if let Job::Open { request, .. }
        | Job::Create { request }
        | Job::ApplyConflict { request } = kind
        {
            let current = self.network_document.is_current_load(request);
            if !self.network_document.finish_load(request) {
                if current {
                    self.record_online_error(
                        "The current network changed while the shared data was loading. Your edits were kept. Open or refresh again when ready."
                            .into(),
                    );
                }
                return;
            }
        } else if epoch != self.network_document.epoch {
            return;
        }
        let (reply, owner_publisher) = match reply {
            Reply::OwnerCreated(session, open_result) => (*open_result, Some(session)),
            reply => (reply, None),
        };
        match reply {
            Reply::Opened(opened) => {
                let manage = self
                    .online_networks
                    .dialog
                    .as_ref()
                    .is_some_and(ui::Dialog::wants_manage);
                let Opened {
                    client,
                    file,
                    path,
                    mesh,
                    baseline,
                    connected,
                    checked_at,
                    pending,
                    refresh,
                    credential_notice,
                } = *opened;
                // Refresh and conflict review stage an existing file. Only checkpoint
                // it after the document's load guard accepted the staged result.
                let previous_local = self
                    .online_networks
                    .active
                    .as_ref()
                    .filter(|_| refresh)
                    .map(|active| active.file.local.clone());
                self.current_network_path = Some(path.clone());
                self.mesh = mesh;
                self.finish_network_install(baseline, ctx, !refresh);
                let managed_publisher = working_session::is_managed_publisher_file(&file, &path);
                let copied_publisher =
                    file.snapshot.access == Access::Publisher && !managed_publisher;
                let sync = if file.sync_blocked && !copied_publisher {
                    working_session::SyncState::Conflict
                } else if client.is_none() {
                    working_session::SyncState::CredentialsRequired
                } else if connected {
                    working_session::SyncState::InSync
                } else {
                    working_session::SyncState::Checking
                };
                let recent = crate::config::RecentNetwork::verified(
                    path.clone(),
                    &file.snapshot.title,
                    file.connection.origin(),
                    file.snapshot.access,
                );
                self.online_networks.active = Some(ActiveNetwork {
                    client,
                    file,
                    path: path.clone(),
                    written_revision: if previous_local.is_some() {
                        self.network_document.revision.wrapping_sub(1)
                    } else {
                        self.network_document.revision
                    },
                    sync,
                    pending_shared: pending,
                    retry_at: None,
                    was_offline: !self.online_permitted(),
                    revoked: false,
                    managed_publisher,
                    freshness: freshness::Freshness::new(checked_at),
                });
                self.online_networks.conflict_preview = None;
                self.online_networks.dialog = None;
                if connected {
                    self.record_recent_network(recent);
                } else {
                    self.add_recent_network(path);
                }
                self.online_networks.status = credential_notice;
                if let Some(previous_local) = previous_local {
                    self.network_document.saved = Some(previous_local);
                    self.document_save.mark_changed();
                    self.request_online_save(ctx);
                }
                if manage {
                    self.open_online_management(ctx);
                }
            }
            Reply::WorkingSaved(saved, partial) => {
                let working_session::SavedWork {
                    file,
                    revision,
                    sync,
                    pending,
                    attempted_online,
                    message,
                    host_snapshot,
                } = *saved;
                let unchanged = !partial && self.network_document.revision == revision;
                let retry_at = (sync == working_session::SyncState::Offline
                    && self.online_permitted())
                .then(|| Instant::now() + Duration::from_secs(8));
                let mut verified_recent = None;
                if let Some(active) = self.online_networks.active.as_mut() {
                    if let Some(snapshot) = &host_snapshot {
                        active
                            .freshness
                            .observe(file.snapshot.differs_from(snapshot));
                        verified_recent = Some(crate::config::RecentNetwork::verified(
                            active.path.clone(),
                            &snapshot.title,
                            file.connection.origin(),
                            snapshot.access,
                        ));
                    }
                    if !Arc::ptr_eq(&active.file.local, &file.local) {
                        self.online_networks.conflict_preview = None;
                    }
                    self.mesh.next_node_id = self.mesh.next_node_id.max(file.snapshot.next_node_id);
                    self.network_document.saved = Some(file.local.clone());
                    self.network_document.revision = self.network_document.revision.wrapping_add(1);
                    active.written_revision = if unchanged {
                        self.network_document.revision
                    } else {
                        revision
                    };
                    active.file = file;
                    active.sync = sync;
                    active.pending_shared = pending;
                    if attempted_online {
                        active.retry_at = retry_at;
                    }
                    active.revoked |= sync == working_session::SyncState::AccessEnded;
                }
                if let Some(recent) = verified_recent {
                    self.record_recent_network(recent);
                }
                if unchanged {
                    self.document_save.dirty = false;
                }
                if message.is_some()
                    || !matches!(sync, SyncState::Conflict | SyncState::AccessEnded)
                {
                    self.online_networks.status = message;
                }
                if self.network_document.transition.is_some() {
                    self.resume_document_transition(ctx);
                }
            }
            Reply::Cancelled => {}
            Reply::LocalCopySaved => {
                self.online_networks.status = Some("Local copy saved".into());
            }
            Reply::OwnerSelected(file, path) => {
                self.online_networks.dialog = Some(ui::Dialog::owner_file(file, path));
            }
            Reply::WorkingSelected(file, path) => {
                self.online_networks.dialog = Some(ui::Dialog::working_file(file, path));
            }
            Reply::OwnerPath(creation) => {
                self.request_document_transition(
                    ctx,
                    DocumentTransition::Online(OnlineTarget::Create(creation)),
                );
            }
            Reply::ResumeOwner(file, path) => {
                self.online_networks.dialog = Some(ui::Dialog::resume_owner_file(file, path));
            }
            Reply::OwnerCreateFailed { error, saved } => {
                self.online_networks.dialog = saved.map_or_else(
                    || Some(ui::Dialog::create_owner()),
                    |(file, path)| Some(ui::Dialog::owner_file(file, path)),
                );
                self.record_online_error(if error.is_access_denied() {
                    "The host rejected the publisher token. Paste the current token for this host and retry creation.".into()
                } else {
                    error.to_string()
                });
            }
            Reply::Published(session, network, networks) => {
                self.remember_publisher_session(session);
                self.online_networks.dialog = Some(ui::Dialog::published_copy(network.id.clone()));
                self.online_networks.published = Some(networks.unwrap_or_else(|| vec![network]));
            }
            Reply::Publisher(session, networks) => {
                if let Some(active) = self.online_networks.active.as_mut()
                    && active.managed_publisher
                    && let Ok(Some(verified)) = active.file.connection.client(Some(&session.client))
                {
                    active.client = Some(verified);
                    active.revoked = false;
                    active.sync = if active.file.sync_blocked {
                        SyncState::Conflict
                    } else {
                        SyncState::Checking
                    };
                    active.retry_at = None;
                    active.freshness.reconnect();
                }
                self.remember_publisher_session(session);
                self.online_networks.published = Some(networks);
                self.online_networks.dialog = Some(ui::Dialog::published());
            }
            Reply::PublisherReconnected(session, snapshot) => {
                if let Some(active) = self.online_networks.active.as_mut()
                    && active.managed_publisher
                    && snapshot.id == active.file.snapshot.id
                    && snapshot.access == Access::Publisher
                    && let Ok(Some(client)) = active.file.connection.client(Some(&session.client))
                {
                    active.client = Some(client);
                    active.revoked = false;
                    active.sync = if active.file.sync_blocked {
                        SyncState::Conflict
                    } else {
                        SyncState::InSync
                    };
                    active.retry_at = None;
                    active.freshness.reconnect();
                    active
                        .freshness
                        .observe(active.file.snapshot.differs_from(&snapshot));
                    let recent = crate::config::RecentNetwork::verified(
                        active.path.clone(),
                        &snapshot.title,
                        active.file.connection.origin(),
                        snapshot.access,
                    );
                    self.online_networks.conflict_preview = None;
                    self.online_networks.dialog = None;
                    self.online_networks.status = None;
                    self.remember_publisher_session(session);
                    self.record_recent_network(recent);
                }
            }
            Reply::ReviewReady(preview) => {
                if let Some(active) = self.online_networks.active.as_mut()
                    && preview.matches(&active.file)
                {
                    active
                        .freshness
                        .observe(active.file.snapshot.differs_from(&preview.preview.latest));
                    self.online_networks.conflict_preview = Some(*preview);
                }
            }
            Reply::Invites(invites) => {
                self.online_networks.invites = invites;
                self.online_networks.invite_list_loaded = true;
            }
            Reply::InviteCreated(id, link, invites) => {
                if let Some(invites) = invites {
                    self.online_networks.invites = invites;
                    self.online_networks.invite_list_loaded = true;
                } else {
                    self.online_networks.status =
                        Some("Invitation created. The invitation list could not refresh.".into());
                }
                if let Some(dialog) = self.online_networks.dialog.as_mut() {
                    dialog.set_invitation(id, link);
                }
            }
            Reply::InviteRevoked(id, invites) => {
                if let Some(dialog) = self.online_networks.dialog.as_mut() {
                    dialog.clear_invitation(&id);
                }
                self.online_networks.status = Some(if let Some(invites) = invites {
                    self.online_networks.invites = invites;
                    self.online_networks.invite_list_loaded = true;
                    "Invitation revoked.".into()
                } else {
                    self.online_networks
                        .invites
                        .retain(|invite| invite.id != id);
                    "Invitation revoked. The invitation list could not refresh.".into()
                });
            }
            Reply::InviteOutcomeUnknown(error, help) => {
                self.record_online_error(format!("{error} {help}"));
            }
            Reply::Unpublished(id) => {
                if let Some(networks) = &mut self.online_networks.published {
                    networks.retain(|network| network.id != id);
                }
                if let Some(active) = self.online_networks.active.as_mut() {
                    active.revoked = true;
                    active.sync = SyncState::AccessEnded;
                }
                self.online_networks.invites.clear();
                self.online_networks.invite_list_loaded = false;
                self.online_networks.dialog = Some(ui::Dialog::unpublished());
                self.online_networks.status =
                    Some("Network unpublished. Its invitations are no longer active.".into());
            }
            Reply::Failed(error) => {
                if kind == Job::ReadOwner {
                    self.error_dialog = Some(error.to_string());
                    return;
                }
                self.online_failure(
                    &error,
                    matches!(
                        kind,
                        Job::Save
                            | Job::Invite
                            | Job::ApplyConflict { .. }
                            | Job::Open { refresh: true, .. }
                    ),
                );
                if error.is_ambiguous() && kind == Job::Publish {
                    self.record_online_error(format!("{error} Check Manage Published Networks before publishing the same network again."));
                } else if error.is_access_denied()
                    && matches!(
                        kind,
                        Job::Publisher | Job::Publish | Job::ReconnectPublisher
                    )
                {
                    self.record_online_error("The host rejected the publisher token. Paste the current token for this host and try again.".into());
                }
            }
            Reply::CopyFailed(message) => {
                if kind == Job::Save {
                    if let Some(active) = self.online_networks.active.as_mut() {
                        active.sync = working_session::SyncState::LocalError;
                        active.retry_at = Some(Instant::now() + Duration::from_secs(15));
                    }
                    self.record_online_error(message);
                } else {
                    self.online_networks.status = Some(message);
                }
            }
            Reply::OwnerCreated(..) => unreachable!("creation results are unwrapped above"),
        }
        if let Some(session) = owner_publisher {
            self.online_networks.published = None;
            self.remember_publisher_session(session);
        }
    }

    fn online_failure(&mut self, error: &OnlineError, active_operation: bool) {
        if active_operation
            && error.is_access_denied()
            && let Some(active) = self.online_networks.active.as_mut()
        {
            active.revoked = true;
            active.sync = working_session::SyncState::AccessEnded;
            self.online_networks.invites.clear();
            self.online_networks.invite_list_loaded = false;
        }
        self.record_online_error(error.to_string());
    }

    fn record_online_error(&mut self, message: String) {
        self.online_networks.status = Some(message.clone());
        if self.network_document.transition.is_some() {
            self.network_document.close_error = Some(message);
            self.show_new_network_confirm = true;
        }
    }
}

fn preserve_workspace(state: &mut MeshState, current: &MeshState, previous: &Snapshot) {
    let durable_ids: std::collections::HashSet<_> =
        previous.data.nodes.iter().map(|node| node.id).collect();
    preserve_workspace_for_ids(state, current, &durable_ids);
}

fn preserve_workspace_for_ids(
    state: &mut MeshState,
    current: &MeshState,
    durable_ids: &std::collections::HashSet<crate::graph::models::NodeId>,
) {
    let retained: std::collections::HashSet<_> = state
        .nodes
        .iter()
        .map(|node| node.id)
        .filter(|id| durable_ids.contains(id))
        .collect();
    state.config = current.config.clone();
    // MeshNetwork::from_state restores config.file_extensions from this field.
    state.extensions.clone_from(&current.extensions);
    if let Some(coverage) = &mut state.config.coverage_workspace {
        coverage.selected_nodes.retain(|id| retained.contains(id));
        coverage.selection_order.retain(|id| retained.contains(id));
    }
    Arc::make_mut(&mut state.config.directed_link_assumptions)
        .retain(|link| retained.contains(&link.source_id) && retained.contains(&link.target_id));
    if let Some(facilities) = state.config.facilities.as_mut() {
        Arc::make_mut(facilities).retain(|facility| match facility.service {
            crate::analysis::facilities::FacilityServiceMode::GraphNode { node_id } => {
                retained.contains(&node_id)
            }
            crate::analysis::facilities::FacilityServiceMode::RfPoint { .. } => true,
        });
    }
    let by_id: std::collections::HashMap<_, _> =
        current.nodes.iter().map(|node| (node.id, node)).collect();
    for node in &mut state.nodes {
        if retained.contains(&node.id)
            && let Some(local) = by_id.get(&node.id)
        {
            copy_local_node_fields(node, local);
        }
    }
}

fn copy_local_node_fields(destination: &mut NodeProfile, from: &NodeProfile) {
    destination.external_key.clone_from(&from.external_key);
    destination.extensions.clone_from(&from.extensions);
    destination.radio = from.radio;
    destination.coverage_range_m = from.coverage_range_m;
    destination.coverage_resolution_m = from.coverage_resolution_m;
    destination.coverage_angular_resolution_deg = from.coverage_angular_resolution_deg;
    destination.range_circles = from.range_circles.clone();
    destination.planning_origin = from.planning_origin.clone();
}

fn keep_editor_draft_out_of_save(state: &mut MeshState, mut before: NodeProfile) {
    if let Some(node) = state.nodes.iter_mut().find(|node| node.id == before.id) {
        copy_local_node_fields(&mut before, node);
        *node = before;
    }
}

fn same_shared_node(node: &NodeProfile, server: &NodeProfile) -> bool {
    if node == server {
        return true;
    }
    let mut node = node.clone();
    copy_local_node_fields(&mut node, server);
    node.groups.sort_unstable();
    node.groups.dedup();
    node == *server
}

impl RidgeCastApp {
    pub(crate) fn track_online_node_editor(&mut self, id: Option<crate::graph::models::NodeId>) {
        if self.is_online_network()
            && self
                .online_networks
                .editor_baseline
                .as_ref()
                .map(|node| node.id)
                != id
        {
            self.online_networks.editor_baseline =
                id.and_then(|id| self.mesh.get_node(id).cloned());
        }
    }

    pub(crate) fn commit_online_node_drag(
        &mut self,
        id: crate::graph::models::NodeId,
        lat: f64,
        lon: f64,
    ) {
        self.online_networks.drag_sync_pending |= self.online_networks.active.is_some();
        if let Some(before) = &mut self.online_networks.editor_baseline
            && before.id == id
        {
            before.lat = lat;
            before.lon = lon;
        }
    }

    pub(crate) fn online_node_detail_dirty(&self, node: &NodeProfile) -> bool {
        self.online_networks.active.as_ref().is_some_and(|active| {
            active
                .file
                .snapshot
                .data
                .nodes
                .iter()
                .find(|row| row.id == node.id)
                .is_none_or(|server| !same_shared_node(node, server))
        })
    }
}

impl RidgeCastApp {
    pub(crate) fn finish_network_install(
        &mut self,
        baseline: Arc<MeshState>,
        ctx: &Context,
        fit: bool,
    ) {
        self.leave_starter(ctx);
        self.vectors.import.cancel();
        self.vectors.overlays = self.mesh.config.vector_overlays.clone();
        self.coverage_settings.hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
        self.coverage_settings.range_m = self.mesh.config.coverage_range_m;
        self.reset_history();
        self.add_node.show_add_node_dialog = false;
        self.bulk_add.show_bulk_add_nodes_dialog = false;
        self.node_import.show_node_sources_window = false;
        self.show_systems_manager = false;
        self.groups.show_node_groups_window = false;
        self.radio_settings.show_network_frequency_window = false;
        self.radio_settings.frequency_draft = None;
        self.show_delete_nodes_confirm = None;
        self.node_edit.editing_node = None;
        self.dragging_node = None;
        self.coverage_settings.workspace_ready = true;
        self.selection.selected_nodes.clear();
        self.amateur.selected.clear();
        // Clear the prior result before scheduling coverage for the restored selection.
        self.trigger_coverage_for_selection(ctx, false);
        self.restore_coverage_workspace();
        self.selection.prev_selected_hams.clear();
        self.selection.prev_selected_nodes = self.selection.selected_nodes.clone();
        self.reset_network_document_with_state(baseline);
        self.trigger_coverage_for_selection(ctx, false);
        self.link_inspection.selected_link = None;
        self.link_inspection.selected_link_eval = None;
        self.link_inspection.preview_link_eval = None;
        self.link_inspection.evaluate_link = None;
        self.link_inspection.selected_link_details = None;
        self.recalculate_opened_network(ctx);
        if fit && let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            self.window.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retiring_an_open_drops_its_late_reply_and_leaves_pending_saves_alone() {
        let mut document = super::super::network_document::NetworkDocumentState::default();
        let mut online = OnlineNetworks::default();
        let (first, receiver) = mpsc::channel();
        online.pending = Some(Pending {
            receiver,
            epoch: document.epoch,
            kind: Job::Open {
                request: document.begin_load(),
                refresh: false,
            },
        });
        assert!(online.retire_open());
        assert!(!online.is_busy());
        let (save, receiver) = mpsc::channel();
        online.pending = Some(Pending {
            receiver,
            epoch: document.epoch,
            kind: Job::Save,
        });
        assert!(!online.retire_open());
        assert!(first.send(Reply::Cancelled).is_err());
        assert!(save.send(Reply::LocalCopySaved).is_ok());
        assert!(matches!(
            online.pending.unwrap().receiver.try_recv(),
            Ok(Reply::LocalCopySaved)
        ));
    }

    #[test]
    fn node_detail_indicator_ignores_local_coverage_and_detects_shared_edits() {
        let baseline = NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            ..Default::default()
        };
        let mut edited = baseline.clone();
        edited.coverage_range_m = Some(5000.0);
        assert!(same_shared_node(&edited, &baseline));
        edited.lat += 0.001;
        assert!(!same_shared_node(&edited, &baseline));
    }

    #[test]
    fn drag_can_save_its_coordinates_while_node_details_are_still_staged() {
        let committed = NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            lat: 42.0,
            ..Default::default()
        };
        let mut editing = committed.clone();
        editing.name = "Still typing".into();
        editing.coverage_range_m = Some(3000.0);
        let mut state = MeshNetwork::new().to_state();
        state.nodes = vec![editing];
        keep_editor_draft_out_of_save(&mut state, committed);
        assert_eq!(state.nodes[0].lat, 42.0);
        assert_eq!(state.nodes[0].name, "Hilltop");
        assert_eq!(state.nodes[0].coverage_range_m, Some(3000.0));
    }

    #[test]
    fn local_access_and_online_permissions_are_distinct() {
        assert!(can_edit_nodes(None, false));
        assert!(can_edit_catalog(None, false));
        assert!(!can_edit_nodes(Some(Access::View), false));
        assert!(can_edit_nodes(Some(Access::Edit), false));
        assert!(!can_edit_catalog(Some(Access::Edit), false));
        assert!(can_edit_catalog(Some(Access::Publisher), false));
        assert!(!can_edit_nodes(Some(Access::Publisher), true));
        assert!(!can_edit_catalog(Some(Access::Publisher), true));
    }

    #[test]
    fn refresh_keeps_local_settings_only_for_previously_shared_ids() {
        let first = crate::graph::models::NodeProfile {
            id: 0,
            ..Default::default()
        };
        let draft = crate::graph::models::NodeProfile {
            id: 1,
            ..Default::default()
        };
        let mut current = MeshNetwork::new().to_state();
        current.nodes = vec![first.clone(), draft.clone()];
        current.nodes[0].coverage_range_m = Some(5000.0);
        current.nodes[1].coverage_range_m = Some(8000.0);
        current.config.coverage_workspace = Some(crate::coverage_workspace::CoverageWorkspace {
            selected_nodes: vec![0, 1],
            selection_order: vec![0, 1],
            ..Default::default()
        });
        let mut incoming = MeshNetwork::new().to_state();
        incoming.nodes = vec![first.clone(), draft];
        let baseline = Snapshot {
            id: String::new(),
            title: String::new(),
            access: Access::Edit,
            epoch: String::new(),
            metadata_revision: 1,
            next_node_id: 1,
            data: SharedData {
                frequency_mhz: 915.0,
                systems: Default::default(),
                groups: Default::default(),
                nodes: vec![first],
            },
            revisions: Vec::new(),
        };
        preserve_workspace(&mut incoming, &current, &baseline);
        assert_eq!(incoming.nodes[0].coverage_range_m, Some(5000.0));
        assert_eq!(incoming.nodes[1].coverage_range_m, None);
        assert_eq!(
            incoming.config.coverage_workspace.unwrap().selected_nodes,
            vec![0]
        );
    }
}
