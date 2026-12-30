//! Runtime-only source checks; downloads and raster decoding stay on a worker.

use crate::engine::source_probe::{ProbeSource, probe_source};
use eframe::egui;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

/// Messages from a source-test worker; `Finished` is always last.
enum Update {
    Progress(String),
    Finished(Result<String, String>),
}

/// The single running test. `generation` is the download cancel generation at
/// start, so a global download cancel also stops it.
struct ActiveTest {
    source: ProbeSource,
    cancel: Arc<AtomicBool>,
    receiver: mpsc::Receiver<Update>,
    progress: String,
    generation: u64,
}

/// At most one running source probe plus the latest result per source.
#[derive(Default)]
pub(crate) struct SourceTests {
    active: Option<ActiveTest>,
    results: Vec<(ProbeSource, Result<String, String>)>,
}

impl SourceTests {
    /// Per-frame: relays global download cancel/pause to the worker and
    /// collects its progress and final result.
    pub(crate) fn poll(&mut self) {
        let Some(active) = &mut self.active else {
            return;
        };
        if !crate::engine::download_tracker::is_cancel_generation_current(active.generation)
            || crate::engine::download_tracker::control_state()
                != crate::engine::download_tracker::DownloadControlState::Running
        {
            active.cancel.store(true, Ordering::Relaxed);
        }
        let mut finished = None;
        loop {
            match active.receiver.try_recv() {
                Ok(Update::Progress(message)) => active.progress = message,
                Ok(Update::Finished(result)) => {
                    finished = Some(result);
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    finished = Some(Err("Source test worker stopped unexpectedly".into()));
                    break;
                }
            }
        }
        if let Some(result) = finished {
            let source = active.source.clone();
            self.results.retain(|(previous, _)| previous != &source);
            self.results.push((source, result));
            self.active = None;
        }
    }

    // Reordering preserves results. Editing/removing a source invalidates its
    // previous result and cancels a test against the previous configuration.
    pub(crate) fn retain_sources(&mut self, sources: &[ProbeSource]) {
        self.results.retain(|(source, _)| sources.contains(source));
        if let Some(active) = &self.active
            && !sources.contains(&active.source)
        {
            active.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Draws Test, or Cancel for the source under test. Testing is disabled
    /// unless downloads are running (not offline or paused).
    pub(crate) fn button(&mut self, ui: &mut egui::Ui, source: ProbeSource) {
        use crate::engine::download_tracker::{DownloadControlState, control_state};
        if let Some(active) = &self.active
            && active.source == source
        {
            if ui.add_enabled(!active.cancel.load(Ordering::Relaxed), egui::Button::new("Cancel")).on_hover_text("Cancel this source test. A pending network request may take up to 25 seconds to stop.").on_disabled_hover_text("Cancellation requested. Waiting for the current sample request to end.").clicked() {
                active.cancel.store(true, Ordering::Relaxed);
            }
        } else if ui
            .add_enabled(
                self.active.is_none() && control_state() == DownloadControlState::Running,
                egui::Button::new("Test"),
            )
            .on_hover_text("Download and decode a small sample directly from this source.")
            .on_disabled_hover_text(match control_state() {
                DownloadControlState::Offline => "Turn off Work Offline to test this source.",
                DownloadControlState::Paused => "Resume downloads to test this source.",
                DownloadControlState::Running => "Wait for the other source test to finish.",
            })
            .clicked()
        {
            self.start(source, ui.ctx());
        }
    }

    /// Draws progress for the active test of `source`, else its last result.
    pub(crate) fn status(&self, ui: &mut egui::Ui, source: &ProbeSource) {
        if let Some(active) = &self.active
            && &active.source == source
        {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.small(if active.cancel.load(Ordering::Relaxed) {
                    "Canceling..."
                } else {
                    &active.progress
                });
            });
        } else if let Some((_, result)) =
            self.results.iter().find(|(previous, _)| previous == source)
        {
            match result {
                Ok(message) => {
                    ui.colored_label(egui::Color32::from_rgb(90, 180, 110), message);
                }
                Err(message) if message == "Canceled" => {
                    ui.small("Canceled");
                }
                Err(message) => {
                    ui.colored_label(
                        ui.visuals().error_fg_color,
                        "Test failed: no sample succeeded. Hover for details.",
                    )
                    .on_hover_text(message);
                }
            }
        }
    }

    /// Spawns the probe worker. A thread-spawn failure is recorded as the
    /// source's result rather than panicking.
    fn start(&mut self, source: ProbeSource, ctx: &egui::Context) {
        let (sender, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let worker_source = source.clone();
        let worker_cancel = cancel.clone();
        let generation = crate::engine::download_tracker::cancel_all_generation();
        let ctx = ctx.clone();
        self.results.retain(|(previous, _)| previous != &source);
        match std::thread::Builder::new()
            .name("source-test".into())
            .spawn(move || {
                let result = probe_source(&worker_source, &worker_cancel, |message| {
                    let _ = sender.send(Update::Progress(message));
                    ctx.request_repaint();
                });
                let _ = sender.send(Update::Finished(result));
                ctx.request_repaint();
            }) {
            Ok(_) => {
                self.active = Some(ActiveTest {
                    source,
                    cancel,
                    receiver,
                    progress: "Starting source test...".into(),
                    generation,
                })
            }
            Err(error) => self
                .results
                .push((source, Err(format!("Cannot start source test: {error}")))),
        }
    }
}

impl Drop for SourceTests {
    fn drop(&mut self) {
        if let Some(active) = &self.active {
            active.cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::geodata_sources::PopulationSource;

    #[test]
    fn edits_invalidate_results_and_cancel_old_configuration() {
        let source = ProbeSource::Population(PopulationSource::default());
        let (_, receiver) = mpsc::channel();
        let cancel = Arc::new(AtomicBool::new(false));
        let mut tests = SourceTests {
            active: Some(ActiveTest {
                source: source.clone(),
                cancel: cancel.clone(),
                receiver,
                progress: "Testing".into(),
                generation: crate::engine::download_tracker::cancel_all_generation(),
            }),
            results: vec![(source.clone(), Ok("Success".into()))],
        };
        tests.retain_sources(&[source]);
        assert_eq!(tests.results.len(), 1);
        assert!(!cancel.load(Ordering::Relaxed));
        tests.retain_sources(&[]);
        assert!(tests.results.is_empty());
        assert!(cancel.load(Ordering::Relaxed));
    }
}
