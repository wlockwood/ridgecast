use crate::graph::models::NodeProfile;
use eframe::egui;

#[derive(Clone)]
pub(super) struct ClipboardPasteRequest {
    pub(super) epoch: u64,
    pub(super) session: u64,
    pub(super) before: NodeProfile,
}

impl ClipboardPasteRequest {
    pub(super) fn accepts(
        &self,
        epoch: u64,
        session: u64,
        editing: Option<&(crate::graph::models::NodeId, NodeProfile, NodeProfile)>,
        live: Option<&NodeProfile>,
    ) -> bool {
        self.epoch == epoch
            && self.session == session
            && editing.is_some_and(|(id, node, _)| *id == self.before.id && *node == self.before)
            && live.is_some_and(|node| *node == self.before)
    }
}

type ClipboardResult<T> = std::sync::mpsc::Receiver<Result<T, String>>;
pub(super) type ClipboardPasteReply = (ClipboardPasteRequest, Result<(f64, f64), String>);
type AddNodeCoordinates = (String, String);

/// At most one copy and one coordinate read. Workers only send replies; UI
/// polling never waits on a clipboard lock or a thread.
#[derive(Default)]
pub(crate) struct ClipboardTasks {
    pub(super) copy: Option<ClipboardResult<()>>,
    pub(super) paste: Option<(ClipboardPasteRequest, ClipboardResult<(f64, f64)>)>,
    add_node_paste: Option<(AddNodeCoordinates, ClipboardResult<(f64, f64)>)>,
    editor: Option<(u64, crate::graph::models::NodeId)>,
    pub(super) session: u64,
}

pub(crate) fn clipboard_worker<T: Send + 'static>(
    ctx: &egui::Context,
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> ClipboardResult<T> {
    let ctx = ctx.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
        ctx.request_repaint();
    });
    rx
}

impl ClipboardTasks {
    pub(crate) fn add_node_paste_pending(&self) -> bool {
        self.add_node_paste.is_some()
    }

    pub(crate) fn start_add_node_paste(
        &mut self,
        coordinates: AddNodeCoordinates,
        ctx: &egui::Context,
    ) {
        if self.add_node_paste.is_none() {
            self.add_node_paste = Some((
                coordinates,
                clipboard_worker(ctx, crate::app::ui::coordinates_from_clipboard),
            ));
        }
    }

    pub(crate) fn cancel_add_node_paste(&mut self) {
        self.add_node_paste = None;
    }

    pub(crate) fn poll_add_node_paste(
        &mut self,
        latitude: &str,
        longitude: &str,
    ) -> Option<Result<(f64, f64), String>> {
        let ((old_latitude, old_longitude), receiver) = self.add_node_paste.as_ref()?;
        let reply = match receiver.try_recv() {
            Ok(reply) => reply,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        let accepts = old_latitude == latitude && old_longitude == longitude;
        self.add_node_paste = None;
        accepts.then_some(reply)
    }

    pub(super) fn sync_editor(&mut self, epoch: u64, id: Option<crate::graph::models::NodeId>) {
        let editor = id.map(|id| (epoch, id));
        if self.editor != editor {
            self.editor = editor;
            self.session = self.session.wrapping_add(1);
            self.paste = None;
        }
    }

    pub(super) fn copy(&mut self, text: String, ctx: &egui::Context) {
        if self.copy.is_some() {
            return;
        }
        self.copy = Some(clipboard_worker(ctx, move || {
            let mut clipboard = arboard::Clipboard::new()
                .map_err(|_| "Could not access system clipboard.".to_owned())?;
            clipboard
                .set_text(text)
                .map_err(|error| format!("Could not copy to clipboard: {error}"))
        }));
    }

    pub(super) fn paste(&mut self, request: ClipboardPasteRequest, ctx: &egui::Context) {
        if self.paste.is_none() {
            self.paste = Some((
                request,
                clipboard_worker(ctx, crate::app::ui::coordinates_from_clipboard),
            ));
        }
    }

    pub(super) fn poll_copy(&mut self) -> Option<Result<(), String>> {
        let result = match self.copy.as_ref()?.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        self.copy = None;
        Some(result)
    }

    pub(super) fn poll_paste(&mut self) -> Option<ClipboardPasteReply> {
        let result = match self.paste.as_ref()?.1.try_recv() {
            Ok(result) => result,
            Err(std::sync::mpsc::TryRecvError::Empty) => return None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                Err("Clipboard worker stopped.".into())
            }
        };
        let (request, _) = self.paste.take()?;
        Some((request, result))
    }
}

#[cfg(test)]
mod clipboard_task_tests {
    use super::*;

    #[test]
    fn coordinate_reply_cannot_overwrite_a_later_node_edit_or_editor_session() {
        let before = NodeProfile {
            id: 1,
            lat: 47.0,
            lon: -122.0,
            ..Default::default()
        };
        let request = ClipboardPasteRequest {
            epoch: 7,
            session: 3,
            before: before.clone(),
        };
        let editing = (1, before.clone(), before.clone());
        assert!(request.accepts(7, 3, Some(&editing), Some(&before)));
        let mut changed = before.clone();
        changed.lat = 48.0;
        let edited = (1, changed.clone(), changed.clone());
        assert!(!request.accepts(7, 3, Some(&edited), Some(&changed)));
        assert!(!request.accepts(7, 3, Some(&editing), Some(&changed)));
        assert!(!request.accepts(7, 4, Some(&editing), Some(&before)));
        assert!(!request.accepts(8, 3, Some(&editing), Some(&before)));
        assert!(!request.accepts(7, 3, None, Some(&before)));
    }

    #[test]
    fn clipboard_work_runs_on_a_worker_and_delivers_errors_without_waiting() {
        let caller = std::thread::current().id();
        let ctx = egui::Context::default();
        let (release, held) = std::sync::mpsc::channel();
        let reply = clipboard_worker(&ctx, move || {
            assert_ne!(caller, std::thread::current().id());
            held.recv().unwrap();
            Err::<(), _>("clipboard unavailable".to_owned())
        });
        let mut tasks = ClipboardTasks {
            copy: Some(reply),
            ..Default::default()
        };
        assert!(tasks.poll_copy().is_none());
        release.send(()).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if let Some(result) = tasks.poll_copy() {
                assert_eq!(result.unwrap_err(), "clipboard unavailable");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert!(tasks.copy.is_none());
    }
}
