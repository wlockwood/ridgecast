//! The online-network dialog window and its action handlers.

use super::super::publisher::PublisherCredential;
use super::super::working_session::is_managed_publisher_file;
use super::super::{
    Access, Job, NetworkSummary, OnlineClient, OnlineError, OnlineTarget, Reply, RidgeCastApp,
    SharedData,
};
use super::invitation_forms::{guide_form, invitation_form, manage_invites_form};
use super::owner_forms::{
    create_owner_form, owner_connect_form, publisher_form, reconnect_form, recover_access,
};
use super::publish_preview::{PreviewState, PublishPreview, filter_publish_attributes};
use super::widgets::{
    DialogFooter, button, button_with_reason, labeled_value, network_identity,
    online_controls_blocked, primary_button, work_online_button,
};
use super::{ADMIN_FILE_WARNING, Action, Dialog, InviteAction, Screen};
use crate::app::network_document::DocumentTransition;
use egui::Context;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

impl RidgeCastApp {
    pub(crate) fn show_online_dialog(&mut self, ctx: &Context) {
        self.show_online_local_update(ctx);
        let Some(mut dialog) = self.online_networks.dialog.take() else {
            return;
        };
        if (dialog.screen.access_ended() && !self.online_networks.access_ended())
            || dialog
                .reconnect_epoch
                .is_some_and(|epoch| epoch != self.network_document.epoch)
            || dialog
                .preview
                .as_ref()
                .is_some_and(|((epoch, _), _)| *epoch != self.network_document.epoch)
        {
            return;
        }
        let pending = self
            .online_networks
            .pending
            .as_ref()
            .map(|pending| pending.kind);
        let busy = pending.is_some();
        let checking_transition = self.network_document.transition.is_some()
            || self.network_close_rx.is_some()
            || (self.network_document.loading && !busy);
        let local_action_blocked = busy || checking_transition;
        let network_action_reason =
            online_controls_blocked(local_action_blocked, self.online_permitted());
        dialog.discard_sent_secret(busy);
        if dialog.screen == Screen::Publish && !busy {
            self.update_publish_preview(ctx, &mut dialog);
        }
        let mut action = None;
        let mut footer_action = None;
        let mut go_online = false;
        let open_in_flight = matches!(pending, Some(Job::Open { refresh: false, .. }));
        let can_dismiss =
            !checking_transition && !self.show_new_network_confirm && !dialog.screen.access_ended();
        let publisher_notice = self
            .online_networks
            .publisher
            .as_ref()
            .filter(|_| dialog.screen == Screen::Published)
            .and_then(|session| session.notice);
        let status = self.online_networks.status.clone();
        let footer = DialogFooter {
            progress: pending.map(|job| match job {
                Job::Copy => "Saving local copy…",
                Job::OwnerPath => "Preparing the private admin file…",
                Job::ReadOwner => "Reading the selected admin file…",
                Job::Create { .. } => "Creating the online network…",
                Job::ReconnectPublisher => "Verifying publisher access…",
                _ => "Contacting the host…",
            }),
            status: status.as_deref().or(publisher_notice),
            close: can_dismiss.then_some((
                if open_in_flight {
                    "Cancel Open"
                } else if dialog.from_guide {
                    "Back"
                } else {
                    "Close"
                },
                !busy || open_in_flight,
            )),
            confirm_close: dialog.confirm_close,
        };
        let modal = egui::Modal::new(egui::Id::new("online_network_dialog")).show(ctx, |ui| {
            ui.set_width(465.0_f32.min(ctx.content_rect().width() - 32.0).max(160.0));
            crate::app::ui::window_layout::scrolling_body_with_footer(ui, |ui| {
                if !self.online_permitted() && dialog.screen.uses_host() {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Work Offline is on.");
                        go_online = work_online_button(ui);
                    });
                }
                match dialog.screen {
                    Screen::Guide => {
                        action = guide_form(ui, &mut dialog, local_action_blocked.then_some("Wait for the current operation to finish."), self.is_online_network());
                        if matches!(dialog.screen, Screen::CreateOwner | Screen::Publish) {
                            self.populate_publisher_form(&mut dialog);
                        }
                    }
                    Screen::Paste => {
                        ui.heading("Open Shared Network");
                        action = invitation_form(ui, &mut dialog, local_action_blocked, self.online_permitted()).map(Action::Open);
                    }
                    Screen::Opening => {
                        ui.heading("Open Shared Network");
                        if !busy {
                            ui.label("Your current network is still open.");
                            if button(ui, true, "Paste Another Link", "Enter a new invitation or retry with the original one.") {
                                dialog = Dialog::new(Screen::Paste);
                            }
                        }
                    }
                    Screen::OpeningManaged => {
                        ui.heading("Manage This Network");
                        if !busy {
                            ui.label("Choose the network again from File → Manage Published Networks… to retry.");
                        }
                    }
                    Screen::OpeningOwner => {
                        ui.heading(if matches!(pending, Some(Job::Create { .. })) {
                            "New Online Network"
                        } else {
                            "Open Online Network"
                        });
                        if !busy {
                            ui.label("Your current network is still open.");
                        }
                    }
                    Screen::CreateOwner => action = create_owner_form(
                        ui, &mut dialog, self.online_networks.publisher_client(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::ConnectOwner => {
                        if let Some((file, _)) = &dialog.owner
                            && owner_connect_form(ui, file, busy || checking_transition, self.online_permitted())
                        {
                            action = Some(Action::ConnectOwner);
                        }
                    }
                    Screen::OpenWorking => {
                        if let Some((file, path)) = &dialog.working {
                            ui.heading("Open Online Working File");
                            network_identity(ui, &file.snapshot.title, file.connection.origin(), file.snapshot.access);
                            ui.label("Open the copy saved on this computer. When online, RidgeCast can sync completed edits with this host.");
                            match file.snapshot.access {
                                Access::Admin => ui.label(ADMIN_FILE_WARNING),
                                Access::View | Access::Edit => ui.label("Keep this file private. Anyone with it can use the invitation it contains."),
                                Access::Publisher if is_managed_publisher_file(file, path) => ui.label("RidgeCast can reconnect using the publisher token saved for this host."),
                                Access::Publisher => ui.label("This copy opens locally. To reconnect to the host, open the network from File → Manage Published Networks…"),
                            };
                            if primary_button(ui, !local_action_blocked, "Open Working File", "Open the local working file, including edits waiting to sync.", "Wait for the current operation to finish.") {
                                action = Some(Action::OpenWorking);
                            }
                        }
                    }
                    Screen::Publish | Screen::Connect => action = publisher_form(
                        ui, &mut dialog, self.online_networks.publisher_client(),
                        busy || checking_transition, self.online_permitted()),
                    Screen::ReconnectPublisher => {
                        if let Some(active) = self.online_networks.active.as_ref().filter(|active| active.managed_publisher) {
                            action = reconnect_form(ui, &mut dialog, &active.file.snapshot.title, active.file.connection.origin(), local_action_blocked, self.online_permitted());
                        }
                    }
                    Screen::Published => {
                        let published = self.online_networks.published.as_deref().unwrap_or_default();
                        ui.heading("Published Networks");
                        if let Some(client) = self.online_networks.publisher_client() {
                            labeled_value(ui, "Host", client.origin());
                            labeled_value(ui, "Access", Access::Publisher.label());
                        }
                        if published.is_empty() {
                            ui.label("This host has no published networks.");
                        }
                        if let Some(id) = &dialog.just_published {
                            ui.label("Your network is published and your local network is still open. Open the shared copy to edit it or choose Manage This Network… to create invitations.");
                            if primary_button(ui, network_action_reason.is_none(), "Open Published Copy", "Open the copy you just published. RidgeCast asks what to do with unsaved work before switching.", network_action_reason.unwrap_or_default()) {
                                action = Some(Action::OpenPublished(id.clone(), false));
                            }
                            if button_with_reason(ui, network_action_reason.is_none(), "Manage This Network…", "Open the new shared copy to create invitations or unpublish it. RidgeCast asks what to do with unsaved work before switching.", network_action_reason.unwrap_or_default()) {
                                action = Some(Action::OpenPublished(id.clone(), true));
                            }
                            ui.separator();
                        } else if !published.is_empty() {
                            ui.label("Open a network to edit its sites, or manage its invitations and publication.");
                        }
                        for network in published {
                            ui.push_id(network.id.as_str(), |ui| {
                                let name = if published.iter().any(|other| network.id != other.id && network.title == other.title) {
                                    let short_id = network.id.split_once('-').map_or(network.id.as_str(), |(head, _)| head);
                                    format!("{} · {short_id}", network.title)
                                } else {
                                    network.title.clone()
                                };
                                ui.label(name).on_hover_text(format!("Network ID {}", network.id));
                                ui.horizontal_wrapped(|ui| {
                                    if button_with_reason(ui, network_action_reason.is_none(), "Open Network", "Open this network in its publisher working file.", network_action_reason.unwrap_or_default()) {
                                        action = Some(Action::OpenPublished(network.id.clone(), false));
                                    }
                                    if button_with_reason(ui, network_action_reason.is_none(), "Manage This Network…", "Open this network and manage its invitations or publication.", network_action_reason.unwrap_or_default()) {
                                        action = Some(Action::OpenPublished(network.id.clone(), true));
                                    }
                                });
                                if network.id != published.last().map_or("", |last| last.id.as_str()) {
                                    ui.separator();
                                }
                            });
                        }
                        if button_with_reason(ui, !local_action_blocked, "Change or Refresh Host…", "Refresh this host's list or connect to another host with its publisher token.", "Wait for the current operation to finish.") {
                            dialog = Dialog::new(Screen::Connect);
                            if let Some(client) = self.online_networks.publisher_client() {
                                dialog.host = client.origin().to_owned();
                            }
                        }
                    }
                    Screen::Share => {
                        ui.heading("Manage This Network");
                        let access_blocked = if let Some(active) = &self.online_networks.active {
                            network_identity(ui, &active.file.snapshot.title, active.file.connection.origin(), active.file.snapshot.access);
                            if active.revoked && active.managed_publisher {
                                Some("Close this dialog and use Reconnect as Publisher… in the status bar.")
                            } else if active.revoked {
                                Some(recover_access(active.file.snapshot.access))
                            } else if active.client.is_none() {
                                Some("Reconnect this working file to manage the network.")
                            } else {
                                None
                            }
                        } else {
                            Some("Open the online network before managing its invitations.")
                        };
                        action = manage_invites_form(
                            ui, &mut dialog, self.online_networks.invite_list_loaded
                                .then_some(self.online_networks.invites.as_slice()),
                            busy || checking_transition, self.online_permitted(),
                            access_blocked,
                        );
                    }
                    Screen::SyncConflict => {
                        self.online_conflict_ui(ui, &mut dialog.conflict_review);
                    }
                    Screen::Unpublished => {
                        ui.heading("Network Unpublished");
                        ui.label("The host removed this network and ended its invitations. The working file remains available offline. Export a standalone copy if you want to keep editing it.");
                        if button_with_reason(ui, !local_action_blocked, "Export Local Copy…",
                            "Save the open network in a separate file that you can open offline.", "Wait for the current operation to finish.") {
                            action = Some(Action::CopyLocal);
                        }
                        if button_with_reason(ui, !local_action_blocked, "Close Shared Network", "Close this shared view after handling any unsaved work.", "Wait for the current operation to finish.") {
                            action = Some(Action::CloseRevoked);
                        }
                    }
                }
            }, |ui| footer_action = footer.show(ui));
        });
        let dismiss = can_dismiss && (!busy || open_in_flight) && modal.should_close();
        let action = footer_action
            .or(action)
            .or(go_online.then_some(Action::TurnOffOffline))
            .or(dismiss.then_some(Action::Close));
        match action {
            Some(Action::KeepDialogOpen) => {
                dialog.confirm_close = false;
                self.online_networks.dialog = Some(dialog);
            }
            Some(Action::Close) if dialog.has_uncopied_link() => {
                dialog.confirm_close = true;
                self.online_networks.dialog = Some(dialog);
            }
            Some(Action::Close) if dialog.from_guide => {
                self.online_networks.status = None;
                self.online_networks.dialog = Some(Dialog::new(Screen::Guide));
            }
            Some(Action::OpenFile) => self.request_open_network(ctx, None),
            Some(Action::Close | Action::CloseWithoutCopying) => {
                if open_in_flight {
                    self.cancel_online_open();
                }
                if matches!(
                    self.network_document.transition,
                    Some(DocumentTransition::Online(_))
                ) {
                    self.network_close_rx = None;
                    self.cancel_document_transition();
                }
            }
            Some(Action::CloseRevoked) => {
                self.online_networks.dialog = Some(dialog);
                self.request_new_network(ctx);
            }
            action => {
                self.handle_online_action(ctx, &mut dialog, action);
                if self.online_networks.dialog.is_none() {
                    self.online_networks.dialog = Some(dialog);
                }
            }
        }
    }

    fn update_publish_preview(&self, ctx: &Context, dialog: &mut Dialog) {
        let revision = (
            self.network_document.epoch,
            self.network_document.authored_revision(),
        );
        if dialog
            .preview
            .as_ref()
            .is_none_or(|(started, _)| *started != revision)
        {
            let mesh = self.mesh.analysis_source_snapshot();
            let (sender, receiver) = mpsc::channel();
            let ctx = ctx.clone();
            std::thread::spawn(move || {
                let _ = sender.send(PublishPreview::collect(&mesh));
                ctx.request_repaint();
            });
            dialog.preview = Some((revision, PreviewState::Pending(receiver)));
            return;
        }
        let Some((_, state)) = &mut dialog.preview else {
            return;
        };
        let PreviewState::Pending(receiver) = state else {
            return;
        };
        match receiver.try_recv() {
            Ok(preview) => {
                dialog.included_fields.retain(|key| {
                    preview
                        .fields
                        .binary_search_by(|(field, _)| field.cmp(key))
                        .is_ok()
                });
                *state = PreviewState::Ready(preview);
            }
            Err(mpsc::TryRecvError::Disconnected) => *state = PreviewState::Failed,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(120))
            }
        }
    }

    fn handle_online_action(&mut self, ctx: &Context, dialog: &mut Dialog, action: Option<Action>) {
        match action {
            Some(Action::Open(link)) => {
                // Keep the paste form intact until the user resolves the current document.
                // Starting the actual open replaces this dialog and drops the pasted text.
                self.request_document_transition(
                    ctx,
                    DocumentTransition::Online(OnlineTarget::Invitation(link)),
                );
            }
            Some(Action::OpenPublished(id, manage)) => {
                if let Some(client) = self.online_networks.publisher_client().cloned() {
                    if manage
                        && self.online_networks.active.as_ref().is_some_and(|active| {
                            active.managed_publisher
                                && !active.revoked
                                && active.client.is_some()
                                && active.file.connection.id() == id
                                && active.file.connection.origin() == client.origin()
                        })
                    {
                        self.open_online_management(ctx);
                    } else {
                        self.request_document_transition(
                            ctx,
                            DocumentTransition::Online(OnlineTarget::Publisher(client, id, manage)),
                        );
                    }
                }
            }
            Some(Action::TurnOffOffline) => self.set_work_offline(false),
            Some(Action::ConnectOwner) => {
                if let Some((file, path)) = dialog.owner.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Admin { file, path }),
                    );
                }
            }
            Some(Action::OpenWorking) => {
                if let Some((file, path)) = dialog.working.clone() {
                    self.request_document_transition(
                        ctx,
                        DocumentTransition::Online(OnlineTarget::Working { file, path }),
                    );
                }
            }
            Some(Action::ReconnectPublisher) => self.request_publisher_reconnect(ctx, dialog),
            Some(Action::PublishWithAdmin(origin)) => self.request_publish_with_admin_file(
                ctx,
                origin,
                dialog.title.trim().to_owned(),
                dialog.secret.clone(),
                dialog.included_fields.clone(),
            ),
            Some(Action::CreateOwner(origin)) => self.request_create_online_network(
                ctx,
                origin,
                dialog.title.trim().to_owned(),
                dialog.secret.clone(),
                dialog.owner.clone(),
            ),
            Some(Action::Publish | Action::Connect) if self.start_online_action() => {
                let host = dialog.host.trim().to_owned();
                let session = self.online_networks.publisher.clone();
                let token = dialog.secret.clone();
                let submitting_secret =
                    (!token.is_empty()).then(|| Arc::new(AtomicBool::new(false)));
                dialog.submitting_secret = submitting_secret.clone();
                let title = dialog.title.trim().to_owned();
                let included = dialog.included_fields.clone();
                let publish = matches!(action, Some(Action::Publish));
                if publish {
                    self.flush_open_node_edit();
                    self.commit_systems_edit();
                    self.commit_groups_edit();
                }
                let capture = publish.then(|| self.capture_document());
                let job = if publish {
                    Job::Publish
                } else {
                    Job::Publisher
                };
                self.online_networks
                    .spawn(ctx, self.network_document.epoch, job, move || {
                        let result = (|| {
                            let credential = PublisherCredential::resolve(&host, token, session)?;
                            let client = &credential.client;
                            let mark_sent = || {
                                if let Some(sent) = &submitting_secret {
                                    sent.store(true, Ordering::Release);
                                }
                            };
                            if let Some(capture) = capture {
                                let mut data =
                                    SharedData::capture_for_publication(&capture.authored_state())?;
                                filter_publish_attributes(&mut data, &included);
                                let body = OnlineClient::prepare_publication(&title, &data)?;
                                let publication = client.publish_prepared(body);
                                if !matches!(publication, Err(OnlineError::Offline)) {
                                    mark_sent();
                                }
                                let snapshot = publication?;
                                let networks = client.list_networks().ok();
                                Ok(Reply::Published(
                                    credential.remember_verified(),
                                    NetworkSummary {
                                        id: snapshot.id,
                                        title: snapshot.title,
                                    },
                                    networks,
                                ))
                            } else {
                                let networks = client.list_networks();
                                if !matches!(networks, Err(OnlineError::Offline)) {
                                    mark_sent();
                                }
                                let networks = networks?;
                                Ok(Reply::Publisher(credential.remember_verified(), networks))
                            }
                        })();
                        result.unwrap_or_else(Reply::Failed)
                    });
            }
            Some(Action::CreateInvite) => {
                self.request_invites(
                    ctx,
                    Some(InviteAction::Create {
                        label: dialog.label.trim().to_owned(),
                        access: dialog.access,
                        days: dialog.days,
                    }),
                );
            }
            Some(Action::RefreshInvites) => self.request_invites(ctx, None),
            Some(Action::Revoke(id)) => {
                self.request_invites(ctx, Some(InviteAction::Revoke(id)));
            }
            Some(Action::Unpublish) => self.request_invites(ctx, Some(InviteAction::Unpublish)),
            Some(Action::CopyLocal) => self.request_online_copy(ctx),
            _ => {}
        }
    }

    fn request_publisher_reconnect(&mut self, ctx: &Context, dialog: &mut Dialog) {
        if dialog.reconnect_epoch != Some(self.network_document.epoch) {
            return;
        }
        let Some(active) = self
            .online_networks
            .active
            .as_ref()
            .filter(|active| active.managed_publisher)
        else {
            return;
        };
        let origin = active.file.connection.origin().to_owned();
        let network = active.file.connection.id().to_owned();
        if !self.start_online_action() {
            return;
        }
        let token = dialog.secret.clone();
        let session = self.online_networks.publisher.clone();
        let submitting = (!token.is_empty()).then(|| Arc::new(AtomicBool::new(false)));
        dialog.submitting_secret = submitting.clone();
        self.online_networks.spawn(
            ctx,
            self.network_document.epoch,
            Job::ReconnectPublisher,
            move || {
                let result = (|| {
                    let credential = PublisherCredential::resolve(&origin, token, session)?;
                    let snapshot = credential.client.open(&network);
                    if !matches!(snapshot, Err(OnlineError::Offline))
                        && let Some(sent) = &submitting
                    {
                        sent.store(true, Ordering::Release);
                    }
                    let snapshot = snapshot?;
                    Ok(Reply::PublisherReconnected(
                        credential.remember_verified(),
                        Box::new(snapshot),
                    ))
                })();
                result.unwrap_or_else(Reply::Failed)
            },
        );
    }

    pub(super) fn request_invites(&mut self, ctx: &Context, action: Option<InviteAction>) {
        if !self.start_online_action() {
            return;
        }
        let Some(active) = self
            .online_networks
            .active
            .as_ref()
            .filter(|active| !active.revoked && active.file.snapshot.access.can_manage())
        else {
            return;
        };
        let id = active.file.snapshot.id.clone();
        let Some(client) = active.client.clone() else {
            return;
        };
        let outcome_help = match &action {
            Some(InviteAction::Create { .. }) => Some(
                "An invitation may have been created. Refresh the list before trying again. Revoke any new invitation whose link you could not copy.",
            ),
            Some(InviteAction::Revoke(_)) => {
                Some("The invitation may have been revoked. Refresh the list to check.")
            }
            Some(InviteAction::Unpublish) => Some(
                "The network may have been unpublished. Check File → Manage Published Networks… or ask the host operator to verify.",
            ),
            None => None,
        };
        self.online_networks
            .spawn(ctx, self.network_document.epoch, Job::Invite, move || {
                let result = (|| {
                    match action {
                        Some(InviteAction::Create {
                            label,
                            access,
                            days,
                        }) => {
                            let invite = client.create_invite(&id, &label, access, days)?;
                            let link = client.invite_link(&id, &invite.token)?;
                            // Keep the one-time link even when the list refresh fails.
                            Ok(Reply::InviteCreated(
                                invite.id,
                                link,
                                client.list_invites(&id).ok(),
                            ))
                        }
                        Some(InviteAction::Revoke(invite)) => {
                            client.revoke_invite(&id, &invite)?;
                            Ok(Reply::InviteRevoked(invite, client.list_invites(&id).ok()))
                        }
                        Some(InviteAction::Unpublish) => {
                            client.delete_network(&id)?;
                            Ok(Reply::Unpublished(id))
                        }
                        None => Ok(Reply::Invites(client.list_invites(&id)?)),
                    }
                })();
                result.unwrap_or_else(|error: OnlineError| {
                    if error.is_ambiguous()
                        && let Some(help) = outcome_help
                    {
                        Reply::InviteOutcomeUnknown(error, help)
                    } else {
                        Reply::Failed(error)
                    }
                })
            });
    }
}
