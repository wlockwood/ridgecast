//! A segmented progress bar: one filled segment per step of a run.
//!
//! A single bar can only say how much is left, never what is happening. These
//! runs overlap downloads and calculations, so each activity has its own
//! segment and the caption names all activities currently running.

use crate::app::calc_phases::{PhaseState, PhaseTracker};
use eframe::egui;

const BAR_HEIGHT: f32 = 14.0;
const SEGMENT_GAP: f32 = 3.0;
const CORNER: f32 = 3.0;
/// How long the indeterminate sweep takes to cross one segment.
const SWEEP_SECONDS: f64 = 1.6;
/// Fraction of a segment the indeterminate sweep covers.
const SWEEP_WIDTH: f32 = 0.35;

/// Draws `tracker` as a row of segments with their names beneath, followed by a
/// caption naming the live activities. Does nothing for a tracker with no steps.
pub fn segmented_progress(ui: &mut egui::Ui, tracker: &PhaseTracker) {
    let mut steps = tracker.steps();
    if !super::interface_level::shows(crate::app::InterfaceLevel::Advanced) {
        let is_lidar_phase = |phase: crate::app::calc_phases::CalcPhase| {
            matches!(
                phase,
                crate::app::calc_phases::CalcPhase::PlanningSurfaces
                    | crate::app::calc_phases::CalcPhase::FetchingLidar
            )
        };
        if steps.iter().any(|step| !is_lidar_phase(step.phase)) {
            steps.retain(|step| !is_lidar_phase(step.phase));
        }
    }
    if steps.is_empty() {
        return;
    }

    let width = ui.available_width();
    let (bar_rect, _) = ui.allocate_exact_size(egui::vec2(width, BAR_HEIGHT), egui::Sense::hover());
    let segment_width =
        ((width - SEGMENT_GAP * (steps.len() - 1) as f32) / steps.len() as f32).max(1.0);

    let visuals = ui.visuals().clone();
    let track = visuals.extreme_bg_color;
    let done_fill = egui::Color32::from_rgb(58, 130, 76);
    let active_fill = visuals.selection.bg_fill;
    let skipped_fill = visuals.widgets.inactive.bg_fill;

    let mut segment_rects = Vec::with_capacity(steps.len());
    for (index, step) in steps.iter().enumerate() {
        let left = bar_rect.left() + index as f32 * (segment_width + SEGMENT_GAP);
        let rect = egui::Rect::from_min_size(
            egui::pos2(left, bar_rect.top()),
            egui::vec2(segment_width, BAR_HEIGHT),
        );
        segment_rects.push(rect);

        let painter = ui.painter();
        painter.rect_filled(rect, CORNER, track);
        match (step.state, step.fraction) {
            (PhaseState::Done, _) => {
                painter.rect_filled(rect, CORNER, done_fill);
            }
            (PhaseState::Skipped, _) => {
                painter.rect_filled(rect, CORNER, skipped_fill);
            }
            (PhaseState::Running, Some(fraction)) => {
                let filled = egui::Rect::from_min_size(
                    rect.min,
                    egui::vec2((rect.width() * fraction).max(1.0), rect.height()),
                );
                painter.rect_filled(filled, CORNER, active_fill);
            }
            // No denominator to fill against: a sweep says "working" without
            // claiming a position a bar would imply.
            (PhaseState::Running, None) => {
                let phase = (ui.input(|input| input.time) / SWEEP_SECONDS).fract() as f32;
                let sweep_start = phase * (1.0 + SWEEP_WIDTH) - SWEEP_WIDTH;
                let left = rect.left() + sweep_start.max(0.0) * rect.width();
                let right =
                    rect.left() + (sweep_start + SWEEP_WIDTH).clamp(0.0, 1.0) * rect.width();
                if right > left {
                    painter.rect_filled(
                        egui::Rect::from_min_max(
                            egui::pos2(left, rect.top()),
                            egui::pos2(right, rect.bottom()),
                        ),
                        CORNER,
                        active_fill,
                    );
                }
                // The sweep is time-driven, so keep frames coming while it is on screen.
                ui.ctx().request_repaint();
            }
            (PhaseState::Pending, _) => {}
        }
        painter.rect_stroke(
            rect,
            CORNER,
            egui::Stroke::new(1.0, visuals.widgets.noninteractive.bg_stroke.color),
            egui::StrokeKind::Inside,
        );
    }

    // Labels sit under their own segment, elided rather than wrapped so the
    // row's height does not change as steps come and go.
    let label_height = ui.text_style_height(&egui::TextStyle::Small);
    let (label_rect, _) =
        ui.allocate_exact_size(egui::vec2(width, label_height), egui::Sense::hover());
    for (index, step) in steps.iter().enumerate() {
        let rect = segment_rects[index];
        let color = match step.state {
            PhaseState::Done => visuals.text_color(),
            PhaseState::Running => visuals.strong_text_color(),
            PhaseState::Pending | PhaseState::Skipped => visuals.weak_text_color(),
        };
        let mut job = egui::text::LayoutJob::simple_singleline(
            step.phase.label().to_string(),
            egui::TextStyle::Small.resolve(ui.style()),
            color,
        );
        job.wrap = egui::text::TextWrapping {
            max_width: rect.width(),
            max_rows: 1,
            overflow_character: Some('…'),
            ..Default::default()
        };
        job.halign = egui::Align::Center;
        let galley = ui.painter().layout_job(job);
        ui.painter()
            .galley(egui::pos2(rect.center().x, label_rect.top()), galley, color);
    }

    // One hover target per segment, covering its label as well, so the full
    // name and counts are reachable even when the label is elided.
    for (index, step) in steps.iter().enumerate() {
        let rect = segment_rects[index].union(egui::Rect::from_min_max(
            egui::pos2(segment_rects[index].left(), label_rect.top()),
            egui::pos2(segment_rects[index].right(), label_rect.bottom()),
        ));
        // Salted with the run's first step so the links and coverage bars
        // cannot collide on ids if they share a parent.
        ui.interact(
            rect,
            ui.id().with((steps[0].phase.label(), index)),
            egui::Sense::hover(),
        )
        .on_hover_text(format!(
            "Step {} of {}\n{}",
            index + 1,
            steps.len(),
            step.tooltip()
        ));
    }

    ui.add_space(2.0);
    ui.horizontal(|ui| {
        let caption = match active_step_summary(tracker) {
            Some(summary) => summary,
            None if steps
                .iter()
                .all(|step| matches!(step.state, PhaseState::Done | PhaseState::Skipped)) =>
            {
                "All steps complete.".to_string()
            }
            None => "Starting...".to_string(),
        };
        ui.add(egui::Label::new(egui::RichText::new(caption).small()).truncate())
            .on_hover_text(
                "The calculation phases in progress. Downloads and calculations can overlap. Hover a segment above for details.",
            );
    });
}

/// The running steps as a single line, for places with no room for the full bar. `None` when
/// nothing is running (not started, between steps, or finished).
pub fn active_step_summary(tracker: &PhaseTracker) -> Option<String> {
    let advanced = super::interface_level::shows(crate::app::InterfaceLevel::Advanced);
    let running: Vec<_> = tracker
        .steps()
        .into_iter()
        .filter(|step| step.state == PhaseState::Running)
        .map(|step| {
            let label = if !advanced
                && matches!(
                    step.phase,
                    crate::app::calc_phases::CalcPhase::PlanningSurfaces
                        | crate::app::calc_phases::CalcPhase::FetchingLidar
                ) {
                "Preparing surface data"
            } else {
                step.phase.label()
            };
            format!("{label} — {}", step.detail())
        })
        .collect();
    (!running.is_empty()).then(|| running.join(" · "))
}

#[cfg(test)]
mod tests {
    use super::{active_step_summary, segmented_progress};
    use crate::app::InterfaceLevel;
    use crate::app::calc_phases::{CalcPhase, PhaseTracker, PhaseUpdate};
    use crate::app::test_frame::RunTestFrame;
    use crate::app::ui::interface_level;
    use eframe::egui;

    #[test]
    fn basic_mode_hides_lidar_phases_in_progress_bar_and_summary() {
        let mut tracker = PhaseTracker::coverage();
        tracker.apply(PhaseUpdate::started(CalcPhase::PlanningSurfaces));
        tracker.apply(PhaseUpdate::counted(CalcPhase::FetchingLidar, 2, 10));

        let basic_summary =
            interface_level::with_level(InterfaceLevel::Basic, || active_step_summary(&tracker))
                .expect("running steps should summarize");
        assert!(basic_summary.contains("Preparing surface data"));
        assert!(!basic_summary.contains("LiDAR"));

        let adv_summary =
            interface_level::with_level(InterfaceLevel::Advanced, || active_step_summary(&tracker))
                .expect("running steps should summarize");
        assert!(adv_summary.contains(CalcPhase::FetchingLidar.label()));

        let render_labels = |level: InterfaceLevel| -> Vec<String> {
            let ctx = egui::Context::default();
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(600.0, 200.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    interface_level::with_level(level, || {
                        segmented_progress(ui, &tracker);
                    });
                },
            );
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                    _ => None,
                })
                .collect()
        };

        let basic_labels = render_labels(InterfaceLevel::Basic);
        assert!(
            basic_labels
                .iter()
                .any(|l| l == CalcPhase::SolvingCoverage.label())
        );
        assert!(
            !basic_labels
                .iter()
                .any(|l| l == CalcPhase::PlanningSurfaces.label())
        );
        assert!(
            !basic_labels
                .iter()
                .any(|l| l == CalcPhase::FetchingLidar.label())
        );

        let adv_labels = render_labels(InterfaceLevel::Advanced);
        assert!(
            adv_labels
                .iter()
                .any(|l| l == CalcPhase::PlanningSurfaces.label())
        );
        assert!(
            adv_labels
                .iter()
                .any(|l| l == CalcPhase::FetchingLidar.label())
        );
    }
}
