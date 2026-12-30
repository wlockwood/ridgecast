use super::conflict_ui::ConflictReview;
use super::{Access, OwnerFile, ShareLink, WorkingFile};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use zeroize::Zeroizing;

use clipboard::InvitationClipboard;
use publish_preview::PreviewState;

mod clipboard;
mod dialog_host;
mod invitation_forms;
mod menu;
mod owner_forms;
mod publish_preview;
#[cfg(test)]
mod tests;
mod widgets;

pub(super) use publish_preview::filter_publish_attributes;
pub(super) use widgets::primary_button;

const ADMIN_FILE_WARNING: &str = "Anyone with this file can administer this network. Keep it private. Use view or edit links to share the network.";
const TURN_OFF_OFFLINE: &str = "Turn off Work Offline to let RidgeCast contact the host. Other RidgeCast downloads and pending uploads can also resume.";
const CLIPBOARD_UNAVAILABLE: &str =
    "No text could be read from the clipboard. Paste the invitation into the field directly.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Screen {
    Guide,
    Paste,
    Opening,
    OpeningManaged,
    OpeningOwner,
    CreateOwner,
    ConnectOwner,
    OpenWorking,
    Publish,
    Connect,
    ReconnectPublisher,
    Published,
    Share,
    SyncConflict,
    Unpublished,
}

impl Screen {
    fn access_ended(self) -> bool {
        self == Self::Unpublished
    }

    fn uses_host(self) -> bool {
        matches!(
            self,
            Self::Guide
                | Self::Paste
                | Self::CreateOwner
                | Self::ConnectOwner
                | Self::Publish
                | Self::Connect
                | Self::ReconnectPublisher
                | Self::Published
                | Self::Share
                | Self::SyncConflict
        )
    }
}

pub(super) struct Dialog {
    screen: Screen,
    from_guide: bool,
    reconnect_epoch: Option<u64>,
    host: String,
    secret: Zeroizing<String>,
    title: String,
    just_published: Option<String>,
    owner: Option<(OwnerFile, PathBuf)>,
    publish_admin: bool,
    working: Option<(Box<WorkingFile>, PathBuf)>,
    included_fields: BTreeSet<String>,
    preview: Option<((u64, u64), PreviewState)>,
    clipboard: InvitationClipboard,
    submitting_secret: Option<Arc<AtomicBool>>,
    label: String,
    access: Access,
    days: u16,
    invitation: Option<(String, ShareLink)>,
    link_copied: bool,
    confirm_close: bool,
    confirm_unpublish: bool,
    confirm_revoke: Option<String>,
    conflict_review: ConflictReview,
}

impl Dialog {
    fn new(screen: Screen) -> Self {
        Self {
            screen,
            from_guide: false,
            reconnect_epoch: None,
            host: String::new(),
            secret: Zeroizing::default(),
            title: String::new(),
            just_published: None,
            owner: None,
            publish_admin: false,
            working: None,
            included_fields: BTreeSet::new(),
            preview: None,
            clipboard: InvitationClipboard::default(),
            submitting_secret: None,
            label: String::new(),
            access: Access::View,
            days: 7,
            invitation: None,
            link_copied: false,
            confirm_close: false,
            confirm_unpublish: false,
            confirm_revoke: None,
            conflict_review: ConflictReview::default(),
        }
    }

    pub(super) fn opening() -> Self {
        Self::new(Screen::Opening)
    }

    pub(super) fn opening_managed() -> Self {
        Self::new(Screen::OpeningManaged)
    }

    pub(super) fn wants_manage(&self) -> bool {
        self.screen == Screen::OpeningManaged
    }

    pub(super) fn opening_owner() -> Self {
        Self::new(Screen::OpeningOwner)
    }

    pub(super) fn create_owner() -> Self {
        Self::new(Screen::CreateOwner)
    }

    pub(super) fn owner_file(file: OwnerFile, path: PathBuf) -> Self {
        let mut dialog = Self::new(Screen::ConnectOwner);
        dialog.owner = Some((file, path));
        dialog
    }

    pub(super) fn working_file(file: Box<WorkingFile>, path: PathBuf) -> Self {
        let mut dialog = Self::new(Screen::OpenWorking);
        dialog.working = Some((file, path));
        dialog
    }

    pub(super) fn resume_owner_file(file: OwnerFile, path: PathBuf) -> Self {
        let mut dialog = Self::create_owner();
        dialog.host = file.origin().to_owned();
        dialog.title = file.title().to_owned();
        dialog.owner = Some((file, path));
        dialog
    }

    pub(super) fn published() -> Self {
        Self::new(Screen::Published)
    }

    pub(super) fn published_copy(id: String) -> Self {
        let mut dialog = Self::published();
        dialog.just_published = Some(id);
        dialog
    }

    pub(super) fn unpublished() -> Self {
        Self::new(Screen::Unpublished)
    }

    fn discard_sent_secret(&mut self, busy: bool) {
        if let Some(submitted) = &self.submitting_secret {
            let sent = submitted.load(Ordering::Acquire);
            if sent {
                self.secret = Zeroizing::default();
            }
            if sent || !busy {
                self.submitting_secret = None;
            }
        }
    }

    pub(super) fn set_invitation(&mut self, id: String, link: ShareLink) {
        self.invitation = Some((id, link));
        self.link_copied = false;
        self.confirm_close = false;
    }

    fn has_uncopied_link(&self) -> bool {
        self.invitation.is_some() && !self.link_copied
    }

    pub(super) fn clear_invitation(&mut self, id: &str) {
        if self
            .invitation
            .as_ref()
            .is_some_and(|(issued, _)| issued == id)
        {
            self.invitation = None;
            self.link_copied = false;
            self.confirm_close = false;
        }
    }
}

enum Action {
    Open(ShareLink),
    OpenPublished(String, bool),
    OpenFile,
    TurnOffOffline,
    ConnectOwner,
    OpenWorking,
    CreateOwner(String),
    Publish,
    PublishWithAdmin(String),
    Connect,
    ReconnectPublisher,
    CreateInvite,
    RefreshInvites,
    Revoke(String),
    Unpublish,
    CloseRevoked,
    CopyLocal,
    Close,
    CloseWithoutCopying,
    KeepDialogOpen,
}

enum InviteAction {
    Create {
        label: String,
        access: Access,
        days: u16,
    },
    Revoke(String),
    Unpublish,
}
