//! Asynchronous clipboard reads for pasted invitations.

use super::CLIPBOARD_UNAVAILABLE;
use egui::Context;
use std::sync::mpsc;
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct InvitationClipboard {
    pub(super) revision: u64,
    pub(super) pending: Option<ClipboardRead>,
    pub(super) message: Option<&'static str>,
}

pub(super) struct ClipboardRead {
    pub(super) revision: u64,
    pub(super) receiver: mpsc::Receiver<Result<Zeroizing<String>, String>>,
}

impl InvitationClipboard {
    pub(super) fn request(&mut self, ctx: &Context) {
        let receiver = crate::app::ui::windows::clipboard_worker(ctx, || {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.get_text())
                .map(Zeroizing::new)
                .map_err(|_| CLIPBOARD_UNAVAILABLE.to_owned())
        });
        self.pending = Some(ClipboardRead {
            revision: self.revision,
            receiver,
        });
        self.message = None;
    }

    pub(super) fn poll(&mut self, secret: &mut Zeroizing<String>) {
        let Some(pending) = &self.pending else {
            return;
        };
        let value = match pending.receiver.try_recv() {
            Ok(value) => value.ok(),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        let current = pending.revision == self.revision;
        self.pending = None;
        if !current {
            return;
        }
        if let Some(value) = value.filter(|value| !value.trim().is_empty()) {
            if value.len() <= 2048 {
                *secret = value;
            } else {
                self.message = Some("The clipboard text is too long for a RidgeCast invitation.");
            }
        } else {
            self.message = Some(CLIPBOARD_UNAVAILABLE);
        }
    }
}
