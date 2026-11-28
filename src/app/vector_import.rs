//! Single active, cancellable vector import/relink with document epoch checks.
use super::{NetworkCommand, RidgeCastApp};
use crate::vector_layers::VectorOverlay;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

#[derive(Default)]
pub(crate) struct VectorImportState {
    cancel: Arc<AtomicBool>,
    receiver: Option<mpsc::Receiver<VectorReply>>,
}
/// Worker result. `epoch` is the document epoch at launch; replies from an older document
/// are discarded. `relink` is the id of the overlay being re-pointed, if any.
struct VectorReply {
    epoch: u64,
    relink: Option<String>,
    layers: Vec<VectorOverlay>,
    errors: Vec<String>,
}
impl VectorImportState {
    /// Signals the worker to stop and drops the receiver so a late reply is ignored.
    pub(crate) fn cancel(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.receiver = None;
    }
    pub(crate) fn busy(&self) -> bool {
        self.receiver.is_some()
    }
}
impl RidgeCastApp {
    /// Starts a file picker and import on a worker thread (no-op while one is active).
    /// With `relink` set, a single file replaces that overlay's source instead of adding layers.
    pub(crate) fn import_vector_layers(
        &mut self,
        ctx: &eframe::egui::Context,
        relink: Option<String>,
    ) {
        if self.vector_import.busy() {
            return;
        }
        self.vector_import.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.vector_import.cancel.clone();
        let epoch = self.network_document.epoch;
        let (tx, rx) = mpsc::channel();
        self.vector_import.receiver = Some(rx);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let picker = rfd::AsyncFileDialog::new()
                .add_filter("Vector Files", &["kml", "kmz", "geojson", "json", "gpx"]);
            let paths: Vec<PathBuf> = if relink.is_some() {
                pollster::block_on(picker.pick_file())
                    .map(|file| vec![file.path().to_path_buf()])
                    .unwrap_or_default()
            } else {
                pollster::block_on(picker.pick_files())
                    .unwrap_or_default()
                    .iter()
                    .map(|file| file.path().to_path_buf())
                    .collect()
            };
            let mut layers = Vec::new();
            let mut errors = Vec::new();
            // An over-limit pick imports nothing rather than an arbitrary prefix.
            if paths.len() > 64 {
                errors.push(
                    "Choose at most 64 vector files per import. No layers were imported.".into(),
                );
            }
            for path in paths
                .into_iter()
                .take(if errors.is_empty() { 64 } else { 0 })
            {
                if cancel.load(Ordering::Relaxed) {
                    return;
                }
                let path = path.canonicalize().unwrap_or(path);
                match crate::vector_layers::load_vector_file_cancellable(&path, &cancel) {
                    Ok(layer) => layers.push(layer),
                    Err(error) => errors.push(error),
                }
            }
            if !cancel.load(Ordering::Relaxed) {
                let _ = tx.send(VectorReply {
                    epoch,
                    relink,
                    layers,
                    errors,
                });
                ctx.request_repaint();
            }
        });
    }
    /// Applies a finished import on the UI thread, unless the document changed since launch.
    pub(crate) fn poll_vector_import(&mut self, ctx: &eframe::egui::Context) {
        let Some(rx) = &self.vector_import.receiver else {
            return;
        };
        let reply = match rx.try_recv() {
            Ok(reply) => reply,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(std::time::Duration::from_millis(100));
                return;
            }
            Err(mpsc::TryRecvError::Disconnected) => {
                self.vector_import.receiver = None;
                return;
            }
        };
        self.vector_import.receiver = None;
        if reply.epoch != self.network_document.epoch {
            return;
        }
        let before = self.vector_overlays.clone();
        if let Some(id) = reply.relink {
            if let (Some(old), Some(new)) = (
                self.vector_overlays.iter_mut().find(|layer| layer.id == id),
                reply.layers.into_iter().next(),
            ) {
                old.source_path = new.source_path;
                old.storage_mode = new.storage_mode;
                old.features = new.features;
                old.load_error = None;
            }
        } else {
            self.vector_overlays.extend(reply.layers);
        }
        self.finish_vector_edit(before);
        if !reply.errors.is_empty() {
            self.error_dialog = Some(reply.errors.join("\n"));
        }
    }
    /// If overlays differ from `before`, records an undoable command and saves the network.
    pub(crate) fn finish_vector_edit(&mut self, before: Vec<VectorOverlay>) {
        if before != self.vector_overlays {
            let after = self.vector_overlays.clone();
            self.mesh.config.vector_overlays = after.clone();
            self.push_command(NetworkCommand::VectorLayersChanged { before, after });
            self.save_network();
        }
    }
}
