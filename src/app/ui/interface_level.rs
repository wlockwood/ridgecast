//! Window-inherited UI complexity scope and segmented mode toggle.

use crate::config::{InterfaceLevel, InterfaceMode};
use eframe::egui;
use std::cell::RefCell;

thread_local! {
    static LEVEL_STACK: RefCell<Vec<InterfaceLevel>> = const { RefCell::new(Vec::new()) };
}

struct ScopeGuard;

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        LEVEL_STACK.with(|stack| {
            stack.borrow_mut().pop();
        });
    }
}

/// Runs `f` with `level` active for all controls drawn inside the enclosing window or panel.
/// Nested scopes restore the outer level even if `f` unwinds.
pub(crate) fn with_level<R>(level: InterfaceLevel, f: impl FnOnce() -> R) -> R {
    LEVEL_STACK.with(|stack| {
        stack.borrow_mut().push(level);
    });
    let _guard = ScopeGuard;
    f()
}

/// Returns the active [`InterfaceLevel`] inherited from the enclosing window/panel scope,
/// defaulting to [`InterfaceLevel::Advanced`] when no surface scope is active.
pub(crate) fn current() -> InterfaceLevel {
    LEVEL_STACK.with(|stack| {
        stack
            .borrow()
            .last()
            .copied()
            .unwrap_or(InterfaceLevel::Advanced)
    })
}

/// Returns whether the active window/panel scope satisfies `required`.
pub(crate) fn shows(required: InterfaceLevel) -> bool {
    current().allows(required)
}

/// Draws a compact segmented pill control for switching between interface modes.
/// Returns `Some(mode)` when the user clicks a segment.
pub(crate) fn mode_segmented_toggle(
    ui: &mut egui::Ui,
    current_mode: InterfaceMode,
) -> Option<InterfaceMode> {
    let mut clicked = None;
    let visuals = ui.visuals().clone();
    let rtl = ui.layout().main_dir() == egui::Direction::RightToLeft;
    egui::Frame::NONE
        .fill(visuals.extreme_bg_color)
        .stroke(visuals.widgets.noninteractive.bg_stroke)
        .corner_radius(egui::CornerRadius::same(4))
        .inner_margin(egui::Margin::same(2))
        .show(ui, |ui| {
            let mut segments = vec![
                (
                    InterfaceMode::Basic,
                    "Basic",
                    "Show fewer controls for placing sites, checking links, and mapping coverage. Keeps saved project settings.",
                ),
                (
                    InterfaceMode::Advanced,
                    "Advanced",
                    "Show analysis tools, additional map layers, and detailed radio and terrain settings.",
                ),
                (
                    InterfaceMode::Experimental,
                    "Experimental",
                    "Add unproven tools: traffic simulation, route coverage, site optimization, field calibration, outage tests, radio checks, microwave weather, measured antenna patterns, building heights, and multiple radios or custom frequencies. Verify their results.",
                ),
            ];
            if current_mode == InterfaceMode::Custom {
                segments.push((
                    InterfaceMode::Custom,
                    "Custom",
                    "Use the saved level for each window and panel.",
                ));
            }

            let paint_segments = |ui: &mut egui::Ui, reverse: bool| {
                ui.spacing_mut().item_spacing.x = 2.0;
                ui.spacing_mut().button_padding = egui::vec2(8.0, 2.0);
                let ordered: Box<dyn Iterator<Item = (InterfaceMode, &str, &str)>> = if reverse {
                    Box::new(segments.into_iter().rev())
                } else {
                    Box::new(segments.into_iter())
                };
                for (mode, label, tooltip) in ordered {
                    let selected = current_mode == mode;
                    let text = if selected {
                        egui::RichText::new(label)
                            .strong()
                            .color(visuals.selection.stroke.color)
                    } else {
                        egui::RichText::new(label).color(visuals.weak_text_color())
                    };
                    let fill = if selected {
                        visuals.selection.bg_fill
                    } else {
                        egui::Color32::TRANSPARENT
                    };
                    let button = egui::Button::new(text)
                        .fill(fill)
                        .stroke(egui::Stroke::NONE)
                        .corner_radius(egui::CornerRadius::same(3));
                    if ui.add(button).on_hover_text(tooltip).clicked() {
                        clicked = Some(mode);
                    }
                }
            };

            if rtl {
                paint_segments(ui, true);
            } else {
                ui.horizontal(|ui| paint_segments(ui, false));
            }
        });
    clicked
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn nested_with_level_restores_outer_level_including_across_panics() {
        assert_eq!(current(), InterfaceLevel::Advanced);
        with_level(InterfaceLevel::Basic, || {
            assert_eq!(current(), InterfaceLevel::Basic);
            assert!(shows(InterfaceLevel::Basic));
            assert!(!shows(InterfaceLevel::Advanced));
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                with_level(InterfaceLevel::Advanced, || {
                    assert_eq!(current(), InterfaceLevel::Advanced);
                    panic!("simulated panic inside nested window");
                });
            }));
            assert!(res.is_err());
            assert_eq!(current(), InterfaceLevel::Basic);
        });
        assert_eq!(current(), InterfaceLevel::Advanced);
    }

    #[test]
    fn segmented_toggle_keeps_basic_left_of_advanced_even_in_right_to_left_menu() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 100.0));
        let mut basic_rect = None;
        let mut adv_rect = None;
        let run_rtl = |events: Vec<egui::Event>| {
            let mut frame_clicked = None;
            let output = ctx.run_test_frame(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        frame_clicked = mode_segmented_toggle(ui, InterfaceMode::Basic);
                    });
                },
            );
            (output, frame_clicked)
        };

        let (output, clicked) = run_rtl(Vec::new());
        assert_eq!(clicked, None);
        for shape in &output.shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                let rect = text.galley.rect.translate(text.pos.to_vec2());
                if text.galley.text() == "Basic" {
                    basic_rect = Some(rect);
                } else if text.galley.text() == "Advanced" {
                    adv_rect = Some(rect);
                }
            }
        }
        let basic = basic_rect.expect("Basic label should render");
        let adv = adv_rect.expect("Advanced label should render");
        assert!(
            basic.right() < adv.left(),
            "Basic ({basic:?}) must stay left of Advanced ({adv:?})"
        );
        assert!(
            adv.right() > 600.0,
            "Toggle should stay flush against the right edge ({adv:?})"
        );

        let pointer = |pos, pressed| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers: egui::Modifiers::NONE,
                },
            ]
        };
        let pos = adv.center();
        let _ = run_rtl(pointer(pos, true));
        let (_, clicked) = run_rtl(pointer(pos, false));
        assert_eq!(clicked, Some(InterfaceMode::Advanced));
    }
}
