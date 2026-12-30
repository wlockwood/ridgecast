//! Headless egui frames for tests.

use eframe::egui;
mod journeys;
mod release;

/// Runs one egui frame with no renderer behind it.
///
/// egui debug-asserts when a frame's texture updates are dropped without being
/// applied. Tests have nothing to upload them to, so they are discarded here.
pub(crate) trait RunTestFrame {
    fn run_test_frame(
        &self,
        input: egui::RawInput,
        run_ui: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput;
}

impl RunTestFrame for egui::Context {
    fn run_test_frame(
        &self,
        input: egui::RawInput,
        run_ui: impl FnMut(&mut egui::Ui),
    ) -> egui::FullOutput {
        let mut output = self.run_ui(input, run_ui);
        output.textures_delta.clear();
        output
    }
}
