//! Native file dialogs that never block the UI thread.
//!
//! A native dialog runs its own message loop until the user answers, so calling
//! one from a frame freezes the map and every window behind it. These helpers
//! show the dialog on a worker thread and park its answer in egui's temporary
//! memory under the caller's `egui::Id`, where a later frame collects it with
//! [`take`]. Keeping the pending state in egui memory means a window needs no
//! extra fields to own one dialog.

use std::path::PathBuf;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

/// The answer a worker thread will send: the chosen path, or `None` if the
/// user dismissed the dialog.
#[derive(Clone)]
struct PendingDialog(Arc<Mutex<Receiver<Option<PathBuf>>>>);

/// Shows the dialog that `show` builds on a worker thread, keyed by `id`.
///
/// Does nothing while a dialog for `id` is still open. Returns `false` if the
/// worker thread could not be started, in which case nothing is pending.
pub(crate) fn request(
    ctx: &egui::Context,
    id: egui::Id,
    show: impl FnOnce() -> Option<PathBuf> + Send + 'static,
) -> bool {
    if is_pending(ctx, id) {
        return true;
    }
    let (sender, receiver) = std::sync::mpsc::channel();
    let repaint = ctx.clone();
    let spawned = std::thread::Builder::new()
        .name("file-dialog".to_string())
        .spawn(move || {
            let _ = sender.send(show());
            repaint.request_repaint();
        });
    if spawned.is_err() {
        return false;
    }
    ctx.data_mut(|data| data.insert_temp(id, PendingDialog(Arc::new(Mutex::new(receiver)))));
    true
}

/// Whether a dialog for `id` is open. Callers disable the button that opens it.
pub(crate) fn is_pending(ctx: &egui::Context, id: egui::Id) -> bool {
    ctx.data(|data| data.get_temp::<PendingDialog>(id).is_some())
}

/// The dialog's answer once the user has given one: `Some(Some(path))` for a
/// choice, `Some(None)` for a dismissal, and `None` while it is still open or
/// when nothing was requested. Each answer is returned exactly once.
pub(crate) fn take(ctx: &egui::Context, id: egui::Id) -> Option<Option<PathBuf>> {
    let pending = ctx.data(|data| data.get_temp::<PendingDialog>(id))?;
    let answer = match pending.0.try_lock().ok()?.try_recv() {
        Ok(answer) => answer,
        Err(TryRecvError::Empty) => return None,
        // The worker died without answering; treat it as a dismissal.
        Err(TryRecvError::Disconnected) => None,
    };
    ctx.data_mut(|data| data.remove::<PendingDialog>(id));
    Some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait_for(ctx: &egui::Context, id: egui::Id) -> Option<PathBuf> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(answer) = take(ctx, id) {
                return answer;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "dialog never answered"
            );
            std::thread::yield_now();
        }
    }

    #[test]
    fn a_busy_dialog_yields_the_frame_without_losing_the_reply() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("busy_dialog");
        let (tx, rx) = std::sync::mpsc::channel();
        let pending = PendingDialog(Arc::new(Mutex::new(rx)));
        ctx.data_mut(|d| d.insert_temp(id, pending.clone()));
        tx.send(None).unwrap();
        let guard = pending.0.lock().unwrap();
        assert_eq!(take(&ctx, id), None);
        drop(guard);
        assert_eq!(take(&ctx, id), Some(None));
    }

    #[test]
    fn an_answer_is_delivered_once() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("dialog-test-answer");
        assert!(request(&ctx, id, || Some(PathBuf::from("chosen.png"))));
        assert_eq!(wait_for(&ctx, id), Some(PathBuf::from("chosen.png")));
        assert!(!is_pending(&ctx, id));
        assert_eq!(take(&ctx, id), None);
    }

    #[test]
    fn a_dismissal_is_reported_as_no_path() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("dialog-test-dismissal");
        assert!(request(&ctx, id, || None));
        assert_eq!(wait_for(&ctx, id), None);
    }

    #[test]
    fn a_second_request_while_open_is_ignored() {
        let ctx = egui::Context::default();
        let id = egui::Id::new("dialog-test-single");
        let (release, gate) = std::sync::mpsc::channel::<()>();
        assert!(request(&ctx, id, move || {
            let _ = gate.recv();
            Some(PathBuf::from("first"))
        }));
        assert!(request(&ctx, id, || Some(PathBuf::from("second"))));
        release.send(()).unwrap();
        assert_eq!(wait_for(&ctx, id), Some(PathBuf::from("first")));
    }
}
