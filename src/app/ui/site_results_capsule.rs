//! A small capsule pinned to the top of the map while Site Finder results are drawn on it.
//!
//! The overlay is easy to forget about once the Site Finder window is closed, so the capsule
//! names it and offers the actions people reach for next. It is absent whenever no results are
//! being drawn.

/// What the user asked for from the capsule. Applied by the caller after the map closure so the
/// capsule never needs `&mut` access to the app.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CapsuleAction {
    OpenWindow,
    ExportJson,
    ExportImage,
    Clear,
    CancelExport,
}

/// Everything the capsule needs to decide what to draw; computed by the caller before painting.
#[derive(Clone, Copy, Debug)]
pub(crate) struct CapsuleState {
    pub candidate_count: usize,
    pub window_open: bool,
    pub export_ready: bool,
    pub clear_ready: bool,
    pub exporting: bool,
}

/// Whether the capsule should appear at all: results exist and the overlay is being painted.
pub(crate) fn is_visible(overlay_shown: bool, has_results: bool) -> bool {
    overlay_shown && has_results
}

pub(crate) fn show(
    ui: &egui::Ui,
    viewport: egui::Rect,
    state: CapsuleState,
) -> Option<CapsuleAction> {
    let mut action = None;
    egui::Area::new(egui::Id::new("site_finder_results_capsule"))
        .order(egui::Order::Foreground)
        .fixed_pos(egui::pos2(viewport.center().x, viewport.top() + 10.0))
        .pivot(egui::Align2::CENTER_TOP)
        .constrain_to(viewport)
        .show(ui.ctx(), |ui| {
            egui::Frame::popup(ui.style())
                .fill(ui.style().visuals.window_fill.gamma_multiply(0.94))
                .corner_radius(14.0)
                .show(ui, |ui| {
                    ui.vertical_centered(|ui| {
                        ui.label(egui::RichText::new("Site Finder Results").strong())
                            .on_hover_text(format!(
                                "{} candidate sites are drawn on the map.",
                                state.candidate_count
                            ));
                        ui.horizontal(|ui| {
                            if !state.window_open
                                && ui
                                    .small_button("Open")
                                    .on_hover_text("Open the Site Finder window to rerun the scan, adjust scoring and browse the ranked candidates.")
                                    .clicked()
                            {
                                action = Some(CapsuleAction::OpenWindow);
                            }
                            if ui
                                .add_enabled(state.export_ready, egui::Button::new("Export JSON").small())
                                .on_hover_text("Save the full result set so the scan can be reloaded later.")
                                .on_disabled_hover_text("Wait for the active scan, live ranking and any export to finish.")
                                .clicked()
                            {
                                action = Some(CapsuleAction::ExportJson);
                            }
                            if ui
                                .add_enabled(state.export_ready, egui::Button::new("Export image").small())
                                .on_hover_text("Render the results over map tiles at the current zoom and save a PNG.")
                                .on_disabled_hover_text("Wait for the active scan, live ranking and any export to finish.")
                                .clicked()
                            {
                                action = Some(CapsuleAction::ExportImage);
                            }
                            if state.exporting
                                && ui
                                    .small_button("Cancel export")
                                    .on_hover_text("Stop the active export and keep any previous destination file.")
                                    .clicked()
                            {
                                action = Some(CapsuleAction::CancelExport);
                            }
                            if ui
                                .add_enabled(state.clear_ready, egui::Button::new("Clear").small())
                                .on_hover_text("Remove the retained candidates, pins and overlays. Export first if you want to keep the scan.")
                                .on_disabled_hover_text("Finish or cancel the active scan or export before clearing results.")
                                .clicked()
                            {
                                action = Some(CapsuleAction::Clear);
                            }
                        });
                    });
                });
        });
    action
}

#[cfg(test)]
mod tests {
    use super::is_visible;

    #[test]
    fn capsule_only_appears_for_a_drawn_overlay_with_results() {
        assert!(is_visible(true, true));
        assert!(!is_visible(true, false));
        assert!(!is_visible(false, true));
        assert!(!is_visible(false, false));
    }
}
