//! The File-menu entries and status line for online networks.

use super::super::working_session::SyncState;
use super::super::{Access, OnlineClient, RidgeCastApp};
use super::owner_forms::recover_access;
use super::widgets::{button_with_reason, online_controls_blocked, work_online_button};
use super::{Dialog, Screen};
use egui::{Context, Ui};

impl RidgeCastApp {
    fn publisher_form_host(&self) -> &str {
        self.online_networks
            .active
            .as_ref()
            .filter(|active| {
                active.managed_publisher && (active.client.is_none() || active.revoked)
            })
            .map(|active| active.file.connection.origin())
            .or_else(|| {
                self.online_networks
                    .publisher_client()
                    .map(OnlineClient::origin)
            })
            .or(self
                .interface_preferences
                .online_publisher_origin
                .as_deref())
            .unwrap_or_default()
    }

    pub(super) fn populate_publisher_form(&self, dialog: &mut Dialog) {
        dialog.host = self.publisher_form_host().to_owned();
        if dialog.screen == Screen::Publish {
            dialog.title = self
                .current_network_path
                .as_deref()
                .and_then(std::path::Path::file_stem)
                .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
        }
    }

    pub(crate) fn open_shared_network_form(&mut self) -> bool {
        if let Some(dialog) = &self.online_networks.dialog {
            return dialog.screen == Screen::Paste;
        }
        if self.online_networks.is_busy()
            || self.online_networks.local_update.is_open()
            || self.network_document.loading
            || self.network_document.transition.is_some()
        {
            return false;
        }
        self.online_networks.status = None;
        self.online_networks.dialog = Some(Dialog::new(Screen::Paste));
        true
    }

    pub(in crate::app::online_networks) fn open_online_management(&mut self, ctx: &Context) {
        self.online_networks.invites.clear();
        self.online_networks.invite_list_loaded = false;
        self.online_networks.dialog = Some(Dialog::new(Screen::Share));
        if self.online_permitted() {
            self.request_invites(ctx, None);
        }
    }

    pub(crate) fn show_online_file_menu(
        &mut self,
        ui: &mut Ui,
        help: &mut crate::app::ui::menu_tooltip::FileMenuHelp,
    ) {
        let busy = self.online_networks.is_busy()
            || self.network_document.loading
            || self.network_document.transition.is_some()
            || self.network_close_rx.is_some();
        let form_blocked = busy.then_some("Wait for the current operation to finish.");
        let unavailable = online_controls_blocked(busy, self.online_permitted());
        let access = self.online_networks.active.as_ref().map(|active| {
            (
                active.file.snapshot.access,
                active.revoked,
                active.client.is_some(),
                active.managed_publisher,
            )
        });
        if help.button(
            ui,
            "Online Networks…",
            "Choose whether to join a shared network, open a file, or share a network of your own.",
            form_blocked,
        ) {
            self.online_networks.status = None;
            self.online_networks.dialog = Some(Dialog::new(Screen::Guide));
            ui.close();
        }
        if help.button(
            ui,
            "New Online Network…",
            "Create an empty network on your HTTPS host. Use File → Open Network… to reopen its private admin file.",
            form_blocked,
        ) {
            let mut dialog = Dialog::create_owner();
            self.populate_publisher_form(&mut dialog);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if help.button(
            ui,
            "Open Shared Network…",
            "Paste a view or edit invitation and check the host before connecting.",
            form_blocked,
        ) {
            self.open_shared_network_form();
            ui.close();
        }
        if help.button(
            ui,
            "Publish Local Network…",
            "Put a copy of the local network you have open on a RidgeCast host. You can then share view or edit links. Your local network stays open.",
            form_blocked.or(access.is_some().then_some("This network is already online. To publish a separate network, open a local network first.")),
        ) {
            let mut dialog = Dialog::new(Screen::Publish);
            self.populate_publisher_form(&mut dialog);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
            ui.close();
        }
        if help.button(
            ui,
            "Manage Published Networks…",
            "Open and manage published networks. Connect with the token saved for your host or enter a new one.",
            form_blocked,
        ) {
            self.online_networks.status = None;
            let reconnect = access.is_some_and(|(_, revoked, connected, managed)| {
                managed && (revoked || !connected)
            });
            self.online_networks.dialog = Some(if self.online_networks.published.is_some() && !reconnect {
                Dialog::published()
            } else {
                let mut dialog = Dialog::new(Screen::Connect);
                dialog.host = self.publisher_form_host().to_owned();
                dialog
            });
            ui.close();
        }
        if let Some((access, revoked, connected, managed_publisher)) = access {
            let lost_access = revoked.then(|| recover_access(access));
            let needs_connection = (!connected).then_some(if managed_publisher {
                "Use Reconnect as Publisher… in the status bar."
            } else {
                "This is a copy of a publisher file. Open the network from Manage Published Networks… to connect."
            });
            if help.button(
                ui,
                "Refresh Shared Network",
                "Fetch current shared sites and settings. RidgeCast asks what to do with any unsaved changes first.",
                unavailable.or(lost_access)
                    .or(needs_connection)
                    .or_else(|| self.online_refresh_blocker()),
            ) {
                self.request_online_refresh(ui.ctx());
                ui.close();
            }
            if help.button(
                ui,
                "Manage This Network…",
                "List, create, or revoke invitations for this network, or unpublish it.",
                unavailable.or(lost_access).or(needs_connection)
                    .or((!access.can_manage()).then_some("Guest links grant site access. To manage the network, open its private admin file or use Manage Published Networks… with the publisher token.")),
            ) {
                self.open_online_management(ui.ctx());
                ui.close();
            }
            if help.button(
                ui,
                "Import Sites into Shared Network…",
                "Preview and add sites that use existing shared radio systems and groups.",
                self.online_local_import_blocker(),
            ) {
                self.request_online_local_import(ui.ctx());
                ui.close();
            }
            if help.button(ui, "Update from Local Project…", "Match sites from a local project and preview the changes before applying them to the shared network.", self.online_local_update_blocker()) {
                self.request_online_local_update(ui.ctx());
                ui.close();
            }
        }
    }

    pub(crate) fn show_online_status(&mut self, ui: &mut Ui) {
        let Some(active) = self.online_networks.active.as_ref() else {
            return;
        };
        let unpublished = self
            .online_networks
            .dialog
            .as_ref()
            .is_some_and(|dialog| dialog.screen == Screen::Unpublished);
        let access = active.file.snapshot.access;
        let state = if unpublished {
            "Unpublished"
        } else if active.revoked {
            "Access ended"
        } else if self.online_networks.is_saving() {
            "Saving / syncing…"
        } else if active.managed_publisher && active.client.is_none() && self.online_permitted() {
            "Publisher token needed"
        } else {
            match active.sync {
                SyncState::Conflict => "Sync conflict",
                SyncState::AccessEnded => "Access ended",
                SyncState::LocalError => "Working file needs attention",
                SyncState::Invalid => "Edits need attention",
                _ if !self.online_permitted() || active.sync == SyncState::Offline => {
                    if active.pending_shared {
                        "Offline · Changes to sync"
                    } else {
                        "Offline"
                    }
                }
                SyncState::CredentialsRequired if !active.managed_publisher => "Local copy",
                SyncState::CredentialsRequired => "Publisher token needed",
                SyncState::Checking => "Connecting…",
                SyncState::InSync if active.pending_shared => "Changes to sync",
                SyncState::InSync if access == Access::View => "Connected",
                SyncState::InSync => "Your edits uploaded",
                SyncState::Offline => unreachable!(),
            }
        };
        ui.label(format!("{state} · {}", access.label())).on_hover_text(format!(
            "{} on {}. Working file: {}. Choose File → Refresh Shared Network to fetch collaborators’ edits.",
            active.file.snapshot.title, active.file.connection.origin(), active.path.display(),
        ));
        let reconnect =
            active.managed_publisher && (active.client.is_none() || active.revoked) && !unpublished;
        let recovery_hint =
            (active.revoked && !unpublished && !reconnect).then(|| recover_access(access));
        if active.sync == SyncState::Conflict && ui.button("Review Sync Conflict…")
            .on_hover_text("Review which shared sites or settings changed and choose how to apply your draft.")
            .clicked()
        {
            self.online_networks.dialog = Some(Dialog::new(Screen::SyncConflict));
        }
        let permitted = self.online_permitted();
        if !permitted && !unpublished && work_online_button(ui) {
            self.set_work_offline(false);
        }
        let reconnect_blocked = online_controls_blocked(self.online_networks.is_busy(), permitted);
        if reconnect
            && button_with_reason(
                ui,
                reconnect_blocked.is_none(),
                "Reconnect as Publisher…",
                "Use the saved or current publisher token for this working file's host. Your draft stays open.",
                reconnect_blocked.unwrap_or_default(),
            )
        {
            let mut dialog = Dialog::new(Screen::ReconnectPublisher);
            dialog.reconnect_epoch = Some(self.network_document.epoch);
            self.online_networks.status = None;
            self.online_networks.dialog = Some(dialog);
        }
        if let Some(hint) = recovery_hint {
            ui.small(hint);
        }
        self.online_freshness_ui(ui);
        if let Some(status) = &self.online_networks.status {
            ui.small(status)
                .on_hover_text("Most recent online network operation.");
        }
    }
}
