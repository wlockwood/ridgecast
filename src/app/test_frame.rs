//! Headless egui frames for tests.

use eframe::egui;
mod journeys;
mod release;

/// A child test must be in the specific disposable directory its parent created.
/// macOS can spell the same temporary directory under /var or /private/var.
pub(super) fn child_test_root(variable: &str) -> std::path::PathBuf {
    let root = std::env::current_dir().unwrap();
    let expected = std::path::PathBuf::from(std::env::var_os(variable).unwrap());
    let canonical = root.canonicalize().unwrap();
    assert_eq!(canonical, expected.canonicalize().unwrap());
    assert_eq!(
        canonical.parent(),
        Some(std::env::temp_dir().canonicalize().unwrap().as_path())
    );
    root
}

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
