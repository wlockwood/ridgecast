//! Shared sizing for the application's floating windows.
//!
//! An `egui::Window` with no scroll area is exactly as tall as its contents, and
//! because the window is constrained to the screen its title bar cannot be
//! dragged above the top edge. A window whose contents outgrow the display
//! therefore loses its bottom rows with no way to reach them — the buttons that
//! dismiss a dialog included. `Window::vscroll(true)` avoids that, but it pins
//! the window to `default_size` whether the contents need that much room or
//! not, which leaves short windows padded with dead space and narrow ones
//! clipping wide rows.
//!
//! A window using these helpers hugs its contents up to the available display
//! height. Opening sections grows the window; closing them shrinks it again.
//! Old saved heights and caller defaults must not force scrolling early.
//!
//! A window that uses them needs two things from its builder:
//!
//! * [`fit_to_contents`] on its builder, retaining its ID and default width.
//! * [`scrolling_body`] or [`scrolling_body_with_footer`] around its contents.
//!
//! Width remains adjustable. Tables and charts may keep their own viewports;
//! the outer body still handles overflow without making actions unreachable.

use eframe::egui;

/// Lets a floating window fit its contents up to the available display height.
pub(crate) fn fit_to_contents<'a>(
    window: egui::Window<'a>,
    ctx: &egui::Context,
) -> egui::Window<'a> {
    fit_to_contents_in(window, ctx, ctx.content_rect())
}

/// The same policy within a smaller region, such as the Layers map drawer.
pub(crate) fn fit_to_contents_in<'a>(
    window: egui::Window<'a>,
    ctx: &egui::Context,
    bounds: egui::Rect,
) -> egui::Window<'a> {
    let content_height = content_height_budget(ctx, bounds);
    window
        // These set the layout budget, not the drawn height. The shrinking
        // ScrollArea determines the actual frame height. Refreshing both also
        // overrides old resize state and follows changes in viewport size.
        .min_height(content_height)
        .max_height(content_height)
        .resizable([true, false])
        .scroll(false)
        .constrain_to(bounds)
}

/// Height left for a window's contents inside `bounds`: the region minus title bar and frame
/// chrome. Zero rather than negative on a tiny display.
fn content_height_budget(ctx: &egui::Context, bounds: egui::Rect) -> f32 {
    let style = ctx.global_style();
    let frame = egui::Frame::window(&style);
    let title_height = ctx
        .fonts_mut(|fonts| fonts.row_height(&egui::TextStyle::Heading.resolve(&style)))
        .max(style.spacing.interact_size.y);
    let chrome_height = title_height
        + frame.inner_margin.sum().y
        + frame.stroke.width
        + frame.total_margin().sum().y;
    (bounds.height() - chrome_height).max(0.0)
}

/// Maximum height for a scrolling body: the room left in `ui`, capped by the display budget.
/// Inside a `Modal` it also resets the `Ui` max height, since the modal's `Area` otherwise
/// keeps its previously drawn size.
fn body_height_budget(ui: &mut egui::Ui) -> f32 {
    if ui
        .stack()
        .iter()
        .any(|node| node.kind() == Some(egui::UiKind::Modal))
    {
        // A Modal's Area remembers its previous drawn size. Refresh its layout
        // budget too, otherwise a short modal cannot grow when contents change.
        let frame = egui::Frame::popup(ui.style());
        let height = (ui.ctx().content_rect().height() - frame.total_margin().sum().y).max(0.0);
        ui.set_max_height(height);
        return height;
    }
    ui.available_height()
        .min(content_height_budget(ui.ctx(), ui.ctx().content_rect()))
        .max(0.0)
}

/// Lays out a window body that scrolls once it outgrows the window.
pub(crate) fn scrolling_body<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .min_scrolled_height(0.0)
        .max_height(body_height_budget(ui))
        .show(ui, add_contents)
        .inner
}

/// Like [`scrolling_body`], with a row below the scroll area that stays put.
///
/// Use it where a window's actions live at the bottom: having to scroll to find
/// the button that dismisses a dialog is a poor substitute for it being there.
pub(crate) fn scrolling_body_with_footer<R>(
    ui: &mut egui::Ui,
    add_contents: impl FnOnce(&mut egui::Ui) -> R,
    footer: impl FnOnce(&mut egui::Ui),
) -> R {
    // The room held back for the footer is what the footer measured last frame.
    // The very first frame of a window gives it none and corrects itself on the
    // next one, which is sooner than a user can see.
    let height_id = ui.id().with("scrolling_body_footer_height");
    let reserved: f32 = ui.data(|data| data.get_temp(height_id)).unwrap_or(0.0);
    let room = body_height_budget(ui);
    if reserved >= room && reserved > 0.0 {
        // On an exceptionally short display even the footer cannot stay fixed.
        // Keep all actions reachable by allowing the entire dialog to scroll.
        return scrolling_body(ui, |ui| {
            let inner = add_contents(ui);
            let before = ui.min_rect().bottom();
            footer(ui);
            let measured = ui.min_rect().bottom() - before;
            ui.data_mut(|data| data.insert_temp(height_id, measured));
            inner
        });
    }
    let body_height = (room - reserved).max(0.0);
    let inner = egui::ScrollArea::vertical()
        .auto_shrink([false, true])
        .min_scrolled_height(0.0)
        .max_height(body_height)
        .show(ui, add_contents)
        .inner;
    let before = ui.min_rect().bottom();
    footer(ui);
    let measured = ui.min_rect().bottom() - before;
    ui.data_mut(|data| data.insert_temp(height_id, measured));
    inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    const SCREEN: egui::Vec2 = egui::vec2(1600.0, 900.0);

    fn input() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, SCREEN)),
            ..Default::default()
        }
    }

    /// Draws one window over enough frames for egui to settle its size, and
    /// reports the rectangle it ended up occupying.
    fn window_rect(
        title: &str,
        default_height: f32,
        mut body: impl FnMut(&mut egui::Ui),
    ) -> egui::Rect {
        let ctx = egui::Context::default();
        let mut rect = None;
        for _ in 0..8 {
            rect = None;
            let _ = ctx.run_test_frame(input(), |ui| {
                let response = fit_to_contents(
                    egui::Window::new(title)
                        .default_width(420.0)
                        .default_height(default_height),
                    ui.ctx(),
                )
                .show(ui.ctx(), &mut body);
                rect = response.map(|response| response.response.rect);
            });
        }
        rect.expect("the window was open on every frame")
    }

    fn rows(ui: &mut egui::Ui, count: usize) {
        for row in 0..count {
            ui.label(format!("row {row}"));
        }
    }

    #[test]
    fn popup_grows_past_old_default_height_then_shrinks_again() {
        let ctx = egui::Context::default();
        let mut heights = Vec::new();
        for content_height in [120.0, 650.0, 2_000.0, 120.0] {
            let mut rect = None;
            for _ in 0..8 {
                let _ = ctx.run_test_frame(input(), |root| {
                    rect = fit_to_contents(
                        egui::Window::new("adaptive popup")
                            .default_width(420.0)
                            .default_height(300.0),
                        root.ctx(),
                    )
                    .show(root.ctx(), |ui| {
                        scrolling_body(ui, |ui| {
                            ui.allocate_exact_size(
                                egui::vec2(300.0, content_height),
                                egui::Sense::hover(),
                            );
                        });
                    })
                    .map(|window| window.response.rect);
                });
            }
            let rect = rect.expect("popup was open");
            assert!(
                rect.top() >= 0.0 && rect.bottom() <= SCREEN.y + 1.0,
                "popup must stay on screen: {rect:?}"
            );
            heights.push(rect.height());
        }
        assert!(heights[0] < 200.0);
        assert!(
            heights[1] > 650.0,
            "a former default height must not force scrolling early: {heights:?}"
        );
        assert!(heights[2] > heights[1]);
        assert!((heights[3] - heights[0]).abs() < 1.0);
    }

    /// The bug these helpers exist for: without one, a long body pushes the
    /// window past the bottom of the screen, and the rows down there are gone.
    #[test]
    fn an_unscrolled_body_runs_off_the_screen() {
        let rect = window_rect("unscrolled", 600.0, |ui| rows(ui, 200));
        assert!(
            rect.bottom() > SCREEN.y,
            "expected the window to overflow the screen, got {rect:?}"
        );
    }

    #[test]
    fn a_scrolling_body_uses_the_available_screen_height() {
        let rect = window_rect("scrolling", 600.0, |ui| {
            scrolling_body(ui, |ui| rows(ui, 200));
        });
        assert!(
            rect.height() > 850.0,
            "expected the body to use the display before scrolling, got {rect:?}"
        );
        assert!(rect.bottom() <= SCREEN.y, "off the screen: {rect:?}");
    }

    /// A short window should not be padded out to its height budget.
    #[test]
    fn a_short_scrolling_body_still_hugs_its_contents() {
        let rect = window_rect("short", 600.0, |ui| {
            scrolling_body(ui, |ui| rows(ui, 3));
        });
        assert!(
            rect.height() < 200.0,
            "expected the window to hug three rows, got {rect:?}"
        );
    }

    /// The window cannot outgrow the display even when its caller asked for
    /// more room than the display has.
    #[test]
    fn the_screen_wins_over_an_optimistic_default_height() {
        let rect = window_rect("taller than the screen", 4_000.0, |ui| {
            scrolling_body(ui, |ui| rows(ui, 400));
        });
        assert!(rect.bottom() <= SCREEN.y, "off the screen: {rect:?}");
    }

    /// The whole point of the footer variant: the actions are on screen however
    /// long the body above them gets.
    #[test]
    fn a_footer_stays_visible_under_a_long_body() {
        let ctx = egui::Context::default();
        let mut footer_rect = None;
        let mut window_rect = None;
        for _ in 0..8 {
            let _ = ctx.run_test_frame(input(), |ui| {
                let response = fit_to_contents(
                    egui::Window::new("footer")
                        .default_width(420.0)
                        .default_height(500.0),
                    ui.ctx(),
                )
                .show(ui.ctx(), |ui| {
                    scrolling_body_with_footer(
                        ui,
                        |ui| rows(ui, 200),
                        |ui| {
                            footer_rect = Some(ui.button("OK").rect);
                        },
                    );
                });
                window_rect = response.map(|response| response.response.rect);
            });
        }
        let window = window_rect.expect("the window was open");
        let footer = footer_rect.expect("the footer was drawn");
        assert!(window.bottom() <= SCREEN.y, "off the screen: {window:?}");
        assert!(
            window.contains_rect(footer),
            "footer {footer:?} escaped the window {window:?}"
        );
    }

    #[test]
    fn widening_a_wrapped_footer_restores_its_fixed_position() {
        let ctx = egui::Context::default();
        let mut window_rect = None;
        let mut footer_rect = None;
        for width in [180.0, 640.0] {
            for _ in 0..8 {
                let _ = ctx.run_test_frame(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(900.0, 120.0),
                        )),
                        ..Default::default()
                    },
                    |root| {
                        let window = fit_to_contents(
                            egui::Window::new("wrapped footer")
                                .min_width(width)
                                .max_width(width),
                            root.ctx(),
                        )
                        .show(root.ctx(), |ui| {
                            scrolling_body_with_footer(
                                ui,
                                |ui| rows(ui, 80),
                                |ui| {
                                    footer_rect = Some(
                                        ui.horizontal_wrapped(|ui| {
                                            for index in 0..8 {
                                                let _ = ui.button(format!("Action {index}"));
                                            }
                                        })
                                        .response
                                        .rect,
                                    );
                                },
                            );
                        });
                        window_rect = window.map(|window| window.response.rect);
                    },
                );
            }
        }
        let window = window_rect.expect("window was open");
        let footer = footer_rect.expect("footer was drawn");
        assert!(
            window.contains_rect(footer),
            "widening should pin the footer again: {window:?}, {footer:?}"
        );
        assert!(window.top() >= 0.0 && window.bottom() <= 121.0);
    }

    #[test]
    fn a_modal_grows_and_shrinks_without_retaining_its_previous_height() {
        let ctx = egui::Context::default();
        let mut heights = Vec::new();
        for content_height in [120.0, 650.0, 2_000.0, 120.0] {
            let mut rect = None;
            for _ in 0..8 {
                let _ = ctx.run_test_frame(input(), |root| {
                    let modal =
                        egui::Modal::new(egui::Id::new("adaptive_modal")).show(root.ctx(), |ui| {
                            ui.set_width(420.0);
                            scrolling_body(ui, |ui| {
                                ui.allocate_exact_size(
                                    egui::vec2(300.0, content_height),
                                    egui::Sense::hover(),
                                );
                            });
                        });
                    rect = Some(modal.response.rect);
                });
            }
            let rect = rect.expect("modal was rendered");
            assert!(
                rect.top() >= -1.0 && rect.bottom() <= SCREEN.y + 1.0,
                "modal must fit: {rect:?}"
            );
            heights.push(rect.height());
        }
        assert!(heights[0] < 200.0);
        assert!(heights[1] > 650.0);
        assert!(heights[2] > heights[1]);
        assert!((heights[3] - heights[0]).abs() < 1.0);
    }
}
