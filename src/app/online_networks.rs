//! Desktop lifecycle for pasted and published online networks.

use super::RidgeCastApp;
use super::network_document::{
    DocumentTransition, NetworkLoadRequest, loaded_document_baseline, same_config,
};
use super::online_api::{
    Access, Invite, NetworkSummary, OnlineClient, OnlineError, OwnerFile, PreparedSave, ShareLink,
    SharedData, Snapshot, new_request_id,
};
use crate::graph::models::{NodeId, NodeProfile};
use crate::graph::routing::{MeshNetwork, MeshState};
use egui::Context;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

mod owner_workflow;
mod ui;

pub(crate) use owner_workflow::OwnerCreation;

#[derive(Clone)]
pub(crate) enum OnlineTarget {
    Invitation(ShareLink),
    Publisher(OnlineClient, String),
    Refresh(OnlineClient, String),
    Admin { file: OwnerFile, path: PathBuf },
    Create(Box<OwnerCreation>),
}

struct ActiveNetwork {
    client: OnlineClient,
    baseline: Arc<Snapshot>,
    last_read: Instant,
    revoked: bool,
    needs_refresh: bool,
}

#[derive(Default)]
pub(crate) struct OnlineNetworks {
    active: Option<ActiveNetwork>,
    pending: Option<Pending>,
    retry: Option<Arc<PreparedSave>>,
    post_capture_commands: Option<usize>,
    publisher: Option<OnlineClient>,
    published: Vec<NetworkSummary>,
    invites: Vec<Invite>,
    invite_list_loaded: bool,
    dialog: Option<ui::Dialog>,
    status: Option<String>,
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
    Invite,
    OwnerPath,
    ReadOwner,
    Create {
        request: NetworkLoadRequest,
    },
}

enum Reply {
    Opened(Box<Opened>),
    Saved(Arc<Snapshot>),
    NoChanges,
    SaveFailed(OnlineError, Option<Arc<PreparedSave>>, bool),
    Cancelled,
    LocalCopySaved(Arc<MeshState>),
    Published(OnlineClient, NetworkSummary, Option<Vec<NetworkSummary>>),
    Publisher(OnlineClient, Vec<NetworkSummary>),
    Invites(Vec<Invite>),
    InviteCreated(String, ShareLink, Option<Vec<Invite>>),
    InviteRevoked(String, Option<Vec<Invite>>),
    InviteOutcomeUnknown(OnlineError, &'static str),
    Unpublished(String),
    OwnerSelected(OwnerFile, PathBuf),
    OwnerPath(Box<OwnerCreation>),
    ResumeOwner(OwnerFile, PathBuf),
    OwnerCreateFailed {
        error: OnlineError,
        saved: Option<(OwnerFile, PathBuf)>,
    },
    Failed(OnlineError),
    CopyFailed(String),
}

struct Opened {
    client: OnlineClient,
    snapshot: Arc<Snapshot>,
    mesh: MeshNetwork,
    baseline: Arc<MeshState>,
    local_baseline: Option<Arc<MeshState>>,
    refresh: bool,
    owner_path: Option<PathBuf>,
    owner_file_warning: Option<String>,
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
                Job::Copy | Job::Publish | Job::Invite | Job::OwnerPath | Job::Create { .. }
            )
        })
    }

    pub(crate) fn note_command(&mut self) {
        if let Some(count) = self.post_capture_commands.as_mut() {
            *count = count.saturating_add(1);
        }
    }

    pub(crate) fn baseline(&self) -> Option<Arc<Snapshot>> {
        self.active.as_ref().map(|active| active.baseline.clone())
    }

    pub(crate) fn title(&self) -> Option<&str> {
        self.active
            .as_ref()
            .map(|active| active.baseline.title.as_str())
    }

    pub(crate) fn access_ended(&self) -> bool {
        self.active.as_ref().is_some_and(|active| active.revoked)
    }

    pub(crate) fn reset_document(&mut self) {
        self.active = None;
        self.retry = None;
        self.post_capture_commands = None;
        self.invites.clear();
        self.invite_list_loaded = false;
        self.status = None;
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
}

impl RidgeCastApp {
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
            .is_none_or(|active| can_edit_nodes(Some(active.baseline.access), active.revoked))
    }

    pub(crate) fn can_edit_shared_catalog(&self) -> bool {
        self.online_networks
            .active
            .as_ref()
            .is_none_or(|active| can_edit_catalog(Some(active.baseline.access), active.revoked))
    }

    pub(crate) fn online_history_blocker(&self) -> Option<&'static str> {
        if self.online_networks.access_ended() {
            Some("Shared access ended. Save a local copy to continue editing.")
        } else if self.online_networks.is_saving() {
            Some("Wait for Save Online to finish before using Undo or Redo.")
        } else if self.online_networks.retry.is_some() {
            Some("Retry Save Online to confirm the earlier save before using Undo or Redo.")
        } else {
            None
        }
    }

    pub(crate) fn online_save_blocker(&self) -> Option<&'static str> {
        if self.online_networks.access_ended() {
            Some("Shared access ended. Use Save Local Copy to keep the changes you have.")
        } else if !self.can_edit_shared_nodes() {
            Some(
                "This invitation cannot save changes. Use Save Local Copy to make an editable file.",
            )
        } else if self
            .online_networks
            .active
            .as_ref()
            .is_some_and(|active| active.needs_refresh)
        {
            Some(
                "Save a local copy of your edits and refresh the network before saving online again.",
            )
        } else if !self.online_permitted() {
            Some("Turn off Work Offline in Settings to contact a shared network.")
        } else if self.online_networks.is_busy() {
            Some("Wait for the current online network operation to finish.")
        } else {
            None
        }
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

    pub(crate) fn start_online_load(
        &mut self,
        ctx: &Context,
        target: OnlineTarget,
        discard_local: bool,
    ) {
        if !self.start_online_action() {
            return;
        }
        let request = self.network_document.begin_load();
        if let OnlineTarget::Create(creation) = target {
            self.start_owner_creation(ctx, request, *creation);
            return;
        }
        let refresh = matches!(target, OnlineTarget::Refresh(..));
        let old_workspace = self
            .online_networks
            .baseline()
            .filter(|_| refresh)
            .map(|baseline| {
                (
                    (!discard_local).then(|| self.capture_document()),
                    baseline,
                    self.network_document.saved.clone(),
                )
            });
        self.online_networks.dialog = Some(if matches!(&target, OnlineTarget::Admin { .. }) {
            ui::Dialog::opening_owner()
        } else {
            ui::Dialog::opening()
        });
        let cancel = self.network_document.load_cancel.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::Open { request, refresh },
            move || {
                if cancel.load(Ordering::Relaxed) {
                    return Reply::Cancelled;
                }
                let target = match target {
                    OnlineTarget::Admin { file, path } => {
                        return owner_workflow::open_owner_file(file, path, &cancel);
                    }
                    target => target,
                };
                let result = (|| {
                    let (client, id) = match target {
                        OnlineTarget::Invitation(link) => {
                            (OnlineClient::for_link(&link)?, link.id().to_owned())
                        }
                        OnlineTarget::Publisher(client, id) | OnlineTarget::Refresh(client, id) => {
                            (client, id)
                        }
                        OnlineTarget::Admin { .. } | OnlineTarget::Create(_) => {
                            unreachable!("owner targets have a separate load path")
                        }
                    };
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    let snapshot = client.open(&id)?;
                    if cancel.load(Ordering::Relaxed) {
                        return Ok(None);
                    }
                    let mut state = snapshot.data.clone().into_mesh_state(snapshot.next_node_id);
                    let mut local_baseline = None;
                    if let Some((capture, previous, saved)) = old_workspace
                        && previous.epoch == snapshot.epoch
                    {
                        if let Some(saved) = saved {
                            let mut baseline = state.clone();
                            preserve_workspace(&mut baseline, &saved, &previous);
                            local_baseline = Some(Arc::new(baseline));
                        }
                        if let Some(capture) = capture {
                            preserve_workspace(&mut state, &capture.authored_state(), &previous);
                        } else if let Some(saved) = &local_baseline {
                            state = (**saved).clone();
                        }
                    }
                    let mesh = MeshNetwork::from_state(state);
                    let baseline = loaded_document_baseline(&mesh);
                    Ok(Some(Opened {
                        client,
                        snapshot: Arc::new(snapshot),
                        mesh,
                        baseline,
                        local_baseline,
                        refresh,
                        owner_path: None,
                        owner_file_warning: None,
                    }))
                })();
                if cancel.load(Ordering::Relaxed) {
                    return Reply::Cancelled;
                }
                match result {
                    Ok(Some(opened)) => Reply::Opened(Box::new(opened)),
                    Ok(None) => Reply::Cancelled,
                    Err(error) => Reply::Failed(error),
                }
            },
        );
    }

    pub(crate) fn request_online_save(&mut self, ctx: &Context) {
        if let Some(message) = self.online_save_blocker() {
            self.record_online_error(message.into());
            return;
        }
        self.online_networks.status = None;
        self.flush_open_node_edit();
        self.commit_systems_edit();
        self.commit_groups_edit();
        let capture = self.capture_document();
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let client = active.client.clone();
        let baseline = active.baseline.clone();
        let retry = self.online_networks.retry.take();
        let retrying = retry.is_some();
        if !retrying {
            self.online_networks.post_capture_commands = Some(0);
        }
        self.online_networks
            .spawn(ctx, self.network_document.epoch, Job::Save, move || {
                let request = match retry {
                    Some(request) => request,
                    None => match SharedData::capture(&capture.authored_state())
                        .and_then(|data| baseline.diff(&data, new_request_id()?))
                    {
                        Ok(request) if request.is_empty() => return Reply::NoChanges,
                        Ok(request) => match request.prepare() {
                            Ok(prepared) => Arc::new(prepared),
                            Err(error) => return Reply::SaveFailed(error, None, false),
                        },
                        Err(error) => return Reply::SaveFailed(error, None, false),
                    },
                };
                let result = client.save(&baseline.id, &request).and_then(|reply| {
                    let mut updated = (*baseline).clone();
                    updated.apply_save(request.request(), reply)?;
                    Ok(Arc::new(updated))
                });
                match result {
                    Ok(updated) => Reply::Saved(updated),
                    Err(error) => {
                        let error = if matches!(
                            error,
                            OnlineError::NodeConflict | OnlineError::NodeIdConflict
                        ) {
                            match client.open(&baseline.id) {
                                Ok(latest) => request
                                    .request()
                                    .describe_conflict(error, &baseline, &latest),
                                Err(error) if error.is_access_denied() => error,
                                Err(_) => error,
                            }
                        } else {
                            error
                        };
                        Reply::SaveFailed(error, Some(request), retrying)
                    }
                }
            });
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
                        .add_filter("Network YAML", &["yaml", "yml"])
                        .save_file(),
                );
                let Some(path) = path else {
                    return Reply::Cancelled;
                };
                let state = capture.authored_state();
                match crate::network_file::write_network_file(path.path(), &state) {
                    Ok(()) => Reply::LocalCopySaved(state),
                    Err(message) => Reply::CopyFailed(message),
                }
            });
    }

    fn request_online_refresh(&mut self, ctx: &Context) {
        if let Some(active) = self.online_networks.active.as_ref() {
            let target = OnlineTarget::Refresh(active.client.clone(), active.baseline.id.clone());
            self.request_document_transition(ctx, DocumentTransition::Online(target));
        }
    }

    pub(crate) fn poll_online_network(&mut self, ctx: &Context) {
        let Some(pending) = &self.online_networks.pending else {
            return;
        };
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
        if let Job::Open { request, .. } | Job::Create { request } = kind {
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
        match reply {
            Reply::Opened(opened) => {
                let Opened {
                    client,
                    snapshot,
                    mesh,
                    baseline,
                    local_baseline,
                    refresh,
                    owner_path,
                    owner_file_warning,
                } = *opened;
                self.current_network_path = None;
                self.mesh = mesh;
                self.finish_network_install(baseline, ctx, !refresh);
                if let Some(saved) = local_baseline {
                    self.network_document.saved = Some(saved);
                }
                self.online_networks.active = Some(ActiveNetwork {
                    client,
                    baseline: snapshot,
                    last_read: Instant::now(),
                    revoked: false,
                    needs_refresh: false,
                });
                self.online_networks.dialog = None;
                if let Some(path) = owner_path {
                    self.add_recent_network(path);
                }
                if let Some(warning) = owner_file_warning {
                    self.error_dialog = Some(warning);
                }
            }
            Reply::Saved(snapshot) => {
                self.flush_open_node_edit();
                self.commit_systems_edit();
                self.commit_groups_edit();
                let newer = self
                    .online_networks
                    .post_capture_commands
                    .take()
                    .unwrap_or(0);
                if let Some(active) = self.online_networks.active.as_mut() {
                    self.mesh.next_node_id = self.mesh.next_node_id.max(snapshot.next_node_id);
                    active.baseline = snapshot;
                    self.network_document.revision = self.network_document.revision.wrapping_add(1);
                    self.undo_stack
                        .drain(..self.undo_stack.len().saturating_sub(newer));
                    self.redo_stack.clear();
                }
                self.online_networks.status = Some("Saved online".into());
                if self.network_document.transition.is_some() {
                    self.resume_document_transition(ctx);
                }
            }
            Reply::NoChanges => {
                self.online_networks.post_capture_commands = None;
                self.online_networks.status = Some("No shared changes to save".into());
                if self.network_document.transition.is_some() {
                    self.resume_document_transition(ctx);
                }
            }
            Reply::SaveFailed(error, request, retrying) => {
                if matches!(
                    error,
                    OnlineError::ExpiredRequest
                        | OnlineError::RequestConflict
                        | OnlineError::StaleEpoch
                ) {
                    self.online_networks.post_capture_commands = None;
                    if let Some(active) = self.online_networks.active.as_mut() {
                        active.needs_refresh = true;
                    }
                    self.record_online_error(error.to_string());
                } else if request.is_some()
                    && (error.is_ambiguous()
                        || (retrying
                            && matches!(
                                error,
                                OnlineError::RateLimited
                                    | OnlineError::Maintenance
                                    | OnlineError::Offline
                            )))
                {
                    self.online_networks.retry = request;
                    self.record_online_error(format!(
                        "{error} The save may have reached the host. Retry Save Online to check the same changes."
                    ));
                } else {
                    self.online_networks.post_capture_commands = None;
                    self.online_failure(&error, true);
                }
            }
            Reply::Cancelled => {}
            Reply::LocalCopySaved(state) => {
                self.network_document.saved = Some(state);
                self.network_document.revision = self.network_document.revision.wrapping_add(1);
                self.online_networks.status = Some("Local copy saved".into());
            }
            Reply::OwnerSelected(file, path) => {
                self.online_networks.dialog = Some(ui::Dialog::owner_file(file, path));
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
                self.record_online_error(error.to_string());
            }
            Reply::Published(client, network, networks) => {
                self.online_networks.publisher = Some(client);
                self.online_networks.published = networks.unwrap_or_else(|| vec![network]);
                self.online_networks.dialog = Some(ui::Dialog::published());
            }
            Reply::Publisher(client, networks) => {
                self.online_networks.publisher = Some(client);
                self.online_networks.published = networks;
                self.online_networks.dialog = Some(ui::Dialog::published());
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
                self.online_networks
                    .published
                    .retain(|network| network.id != id);
                if let Some(active) = self.online_networks.active.as_mut() {
                    active.revoked = true;
                }
                self.online_networks.retry = None;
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
                        Job::Save | Job::Invite | Job::Open { refresh: true, .. }
                    ),
                );
                if error.is_ambiguous() && kind == Job::Publish {
                    self.record_online_error(format!("{error} Check Manage Published Networks before publishing the same network again."));
                }
            }
            Reply::CopyFailed(message) => {
                if kind == Job::Save {
                    self.online_networks.post_capture_commands = None;
                    if let Some(active) = self.online_networks.active.as_mut() {
                        active.needs_refresh = true;
                    }
                }
                self.online_networks.status = Some(message.clone());
                if kind == Job::Save && self.network_document.transition.is_some() {
                    self.network_document.close_error = Some(message);
                    self.show_new_network_confirm = true;
                }
            }
        }
    }

    fn online_failure(&mut self, error: &OnlineError, active_operation: bool) {
        if active_operation
            && error.is_access_denied()
            && let Some(active) = self.online_networks.active.as_mut()
        {
            active.revoked = true;
            self.online_networks.retry = None;
            self.online_networks.invites.clear();
            self.online_networks.invite_list_loaded = false;
            self.online_networks.dialog = Some(ui::Dialog::revoked());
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
    let retained: std::collections::HashSet<_> = state
        .nodes
        .iter()
        .map(|node| node.id)
        .filter(|id| durable_ids.contains(id))
        .collect();
    state.config = current.config.clone();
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
            node.coverage_range_m = local.coverage_range_m;
            node.coverage_resolution_m = local.coverage_resolution_m;
            node.coverage_angular_resolution_deg = local.coverage_angular_resolution_deg;
            node.range_circles = local.range_circles.clone();
            node.planning_origin = local.planning_origin.clone();
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct OnlineDocumentChanges {
    pub(crate) shared: bool,
    pub(crate) local: bool,
}

impl OnlineDocumentChanges {
    pub(crate) fn any(self) -> bool {
        self.shared || self.local
    }
}

pub(super) fn online_document_changes(
    current: &MeshState,
    baseline: &Snapshot,
    saved: Option<&MeshState>,
    authored_selections: &[Vec<NodeId>],
) -> OnlineDocumentChanges {
    OnlineDocumentChanges {
        shared: SharedData::capture(current).map_or(true, |current| current != baseline.data),
        local: saved
            .is_none_or(|saved| online_workspace_changed(current, saved, authored_selections)),
    }
}

fn online_workspace_changed(
    current: &MeshState,
    saved: &MeshState,
    authored_selections: &[Vec<NodeId>],
) -> bool {
    if !same_config(&current.config, &saved.config, authored_selections) {
        return true;
    }
    let saved_nodes: std::collections::HashMap<_, _> =
        saved.nodes.iter().map(|node| (node.id, node)).collect();
    let defaults = NodeProfile::default();
    current.nodes.iter().any(|node| {
        let before = saved_nodes.get(&node.id).copied().unwrap_or(&defaults);
        node.coverage_range_m != before.coverage_range_m
            || node.coverage_resolution_m != before.coverage_resolution_m
            || node.coverage_angular_resolution_deg != before.coverage_angular_resolution_deg
            || node.range_circles != before.range_circles
            || node.planning_origin != before.planning_origin
    })
}

impl RidgeCastApp {
    pub(crate) fn finish_network_install(
        &mut self,
        baseline: Arc<MeshState>,
        ctx: &Context,
        fit: bool,
    ) {
        self.vector_import.cancel();
        self.vector_overlays = self.mesh.config.vector_overlays.clone();
        self.coverage_hex_resolution_m = self.mesh.config.coverage_hex_resolution_m;
        self.coverage_range_m = self.mesh.config.coverage_range_m;
        self.reset_history();
        self.show_add_node_dialog = false;
        self.show_bulk_add_nodes_dialog = false;
        self.show_node_sources_window = false;
        self.show_systems_manager = false;
        self.show_node_groups_window = false;
        self.show_network_frequency_window = false;
        self.frequency_draft = None;
        self.show_delete_nodes_confirm = None;
        self.editing_node = None;
        self.dragging_node = None;
        self.coverage_workspace_ready = true;
        self.selected_nodes.clear();
        self.amateur.selected.clear();
        // Clear the prior result before scheduling coverage for the restored selection.
        self.trigger_coverage_for_selection(ctx, false);
        self.restore_coverage_workspace();
        self.prev_selected_hams.clear();
        self.prev_selected_nodes = self.selected_nodes.clone();
        self.reset_network_document_with_state(baseline);
        self.trigger_coverage_for_selection(ctx, false);
        self.selected_link = None;
        self.selected_link_eval = None;
        self.preview_link_eval = None;
        self.evaluate_link = None;
        self.selected_link_details = None;
        self.recalculate_opened_network(ctx);
        if fit && let Some((min_lon, max_lon, min_lat, max_lat)) = self.active_nodes_bounds() {
            self.fit_bounds(min_lon, max_lon, min_lat, max_lat);
            self.needs_initial_fit = Some((min_lon, max_lon, min_lat, max_lat));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_an_online_document_tracks_local_and_shared_edits_independently() {
        let mut saved = MeshNetwork::new().to_state();
        saved.nodes.push(NodeProfile {
            id: 1,
            name: "Hilltop".into(),
            ..Default::default()
        });
        let mut baseline = Snapshot {
            id: String::new(),
            title: "Shared network".into(),
            access: Access::Edit,
            epoch: String::new(),
            metadata_revision: 1,
            next_node_id: 2,
            data: SharedData::capture(&saved).unwrap(),
            revisions: Vec::new(),
        };
        assert!(!online_document_changes(&saved, &baseline, Some(&saved), &[]).any());

        let mut edited = saved.clone();
        edited.nodes[0].name = "New site name".into();
        let changes = online_document_changes(&edited, &baseline, Some(&saved), &[]);
        assert!(changes.shared && !changes.local);

        edited.nodes[0].coverage_range_m = Some(5000.0);
        let changes = online_document_changes(&edited, &baseline, Some(&saved), &[]);
        assert!(changes.shared && changes.local);

        baseline.data = SharedData::capture(&edited).unwrap();
        let changes = online_document_changes(&edited, &baseline, Some(&saved), &[]);
        assert!(!changes.shared && changes.local);
        assert!(!online_document_changes(&edited, &baseline, Some(&edited), &[]).any());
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
