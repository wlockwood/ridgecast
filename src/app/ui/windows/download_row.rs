//! Layout for download rows, independent of the application and download workers.

use crate::engine::download_tracker::DownloadWork;
use eframe::egui;

#[derive(Clone, Copy)]
pub(super) enum Column {
    Details,
    Timing,
    Progress,
}

pub(super) fn columns(ui: &mut egui::Ui, mut contents: impl FnMut(&mut egui::Ui, Column)) {
    let available = ui.available_rect_before_wrap();
    let viewport_clip = ui.clip_rect();
    let gap = ui.spacing().item_spacing.x;
    let width = (available.width() - 2.0 * gap).max(0.0);
    // Only the available window width determines these boundaries. Text, byte
    // counts and ETAs must never resize neighbouring columns on the next frame.
    // A horizontal layout advances by each child's measured min-rect, which can
    // exceed its text budget by a fraction of a pixel after font rounding.
    // Anchor each child independently and allocate the row only after its height
    // is known, so that rounding cannot propagate into neighbouring columns.
    let mut left = available.left();
    let mut height: f32 = 0.0;
    for (index, (column, fraction)) in [
        (Column::Details, 0.42),
        (Column::Timing, 0.28),
        (Column::Progress, 0.30),
    ]
    .into_iter()
    .enumerate()
    {
        let column_width = width * fraction;
        let rect = egui::Rect::from_min_max(
            egui::pos2(left, available.top()),
            egui::pos2(left + column_width, available.bottom()),
        );
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(index)
                .max_rect(rect)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        child.set_width(column_width);
        // Layout space can end above rows scrolled into view. Let the parent
        // clip vertically and keep each column within its horizontal lane.
        let column_clip = egui::Rect::from_x_y_ranges(rect.x_range(), viewport_clip.y_range());
        child.set_clip_rect(viewport_clip.intersect(column_clip));
        contents(&mut child, column);
        height = height.max(child.min_rect().height());
        left += column_width + gap;
    }
    ui.advance_cursor_after_rect(egui::Rect::from_min_size(
        available.min,
        egui::vec2(available.width(), height),
    ));
}

pub(super) fn line(ui: &mut egui::Ui, text: impl Into<egui::WidgetText>) -> egui::Response {
    // Allocate the whole line even when it is empty. In particular, appearing
    // activity and stall notices must not move the map button or the next row.
    // Avoid add_sized's text justification: rounding an elided galley can then
    // expand a fractional column width and nudge its neighbours.
    let size = egui::vec2(
        ui.available_width(),
        ui.text_style_height(&egui::TextStyle::Body),
    );
    ui.allocate_ui_with_layout(size, egui::Layout::top_down(egui::Align::Min), |ui| {
        ui.set_min_size(size);
        ui.add(egui::Label::new(text).truncate())
    })
    .inner
}

pub(super) fn activity(ui: &mut egui::Ui, text: Option<&str>, quiet_seconds: u64) {
    line(ui, text.unwrap_or_default()).on_hover_text(
        "Latest worker activity. Bytes and tile readiness are reported separately; local cache work and provider waits do not generate network traffic.",
    );
    let quiet = if text.is_some() && quiet_seconds >= 5 {
        format!("No received bytes for {quiet_seconds} s")
    } else {
        String::new()
    };
    line(ui, egui::RichText::new(quiet).small());
}

pub(super) fn work_counts(ui: &mut egui::Ui, work: DownloadWork) {
    let completed = format!("{} / {} {}", work.ready, work.total, work.completed_label);
    line(ui, &completed).on_hover_text(completed);
    let pending = format!(
        "{} pending · {} unavailable",
        work.pending(),
        work.unavailable
    );
    line(ui, &pending).on_hover_text(format!(
        "{pending}\nPending includes queued and in-progress work. Unavailable items were attempted and could not be completed."
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame as _;

    #[derive(Debug)]
    struct Geometry {
        row: egui::Rect,
        timing: egui::Rect,
        progress: egui::Rect,
        focus: egui::Rect,
    }

    fn draw(
        width: f32,
        font_size: f32,
        activity_text: Option<&str>,
        quiet_seconds: u64,
        large_stats: bool,
    ) -> Geometry {
        let ctx = egui::Context::default();
        ctx.all_styles_mut(|style| {
            for font in style.text_styles.values_mut() {
                font.size *= font_size;
            }
        });
        let mut geometry = None;
        let _ = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width + 32.0, 700.0),
                )),
                ..Default::default()
            },
            |ui| {
                ui.set_width(width);
                let mut timing = egui::Rect::NOTHING;
                let mut progress = egui::Rect::NOTHING;
                let mut focus = egui::Rect::NOTHING;
                let row = ui
                    .group(|ui| {
                        columns(ui, |ui, column| match column {
                            Column::Details => {
                                line(ui, "Type: LiDAR point cloud");
                                line(ui, "Resolution: 1 m");
                                activity(ui, activity_text, quiet_seconds);
                                line(
                                    ui,
                                    "Triggered by: Terrain needed by a propagation calculation",
                                );
                                focus = ui
                                    .small_button("Show on map")
                                    .on_hover_text("Show this download on the map")
                                    .rect;
                            }
                            Column::Timing => {
                                timing = line(ui, "UL Point: 48.22°, -123.50°").rect;
                                line(
                                    ui,
                                    if large_stats {
                                        "123456789.1s remaining"
                                    } else {
                                        "2.1s remaining"
                                    },
                                );
                                line(
                                    ui,
                                    if large_stats {
                                        "Rate: 1234567.89 MiB/s"
                                    } else {
                                        "Rate: 0.12 MiB/s"
                                    },
                                );
                            }
                            Column::Progress => {
                                work_counts(
                                    ui,
                                    DownloadWork {
                                        completed_label: "tiles ready",
                                        ready: if large_stats { 19_000 } else { 1 },
                                        unavailable: if large_stats { 1_000 } else { 0 },
                                        total: if large_stats { 65_536 } else { 2 },
                                    },
                                );
                                progress = line(
                                    ui,
                                    if large_stats {
                                        "12345678.99 / 123456789.00 MB"
                                    } else {
                                        "1.00 / 2.00 MB"
                                    },
                                )
                                .rect;
                                ui.add(
                                    egui::ProgressBar::new(0.5)
                                        .desired_width(ui.available_width())
                                        .show_percentage(),
                                );
                            }
                        });
                    })
                    .response
                    .rect;
                geometry = Some(Geometry {
                    row,
                    timing,
                    progress,
                    focus,
                });
            },
        );
        geometry.expect("the row was drawn")
    }

    #[test]
    fn changing_activity_and_digits_do_not_move_columns_or_focus_button() {
        for width in [460.0, 540.0, 840.0] {
            for font_size in [1.0, 1.5] {
                let baseline = draw(width, font_size, Some("Receiving bytes"), 0, false);
                for (text, quiet_seconds, large_stats) in [
                    (
                        Some(
                            "Receiving bytes from extremely-long-provider-host-name.example.org/huge/file.laz",
                        ),
                        6,
                        true,
                    ),
                    (
                        Some("Waiting for provider; retrying another mirror"),
                        123456,
                        false,
                    ),
                    (None, 0, true),
                ] {
                    let changed = draw(width, font_size, text, quiet_seconds, large_stats);
                    assert_eq!(
                        baseline.timing.min, changed.timing.min,
                        "timing column moved: {baseline:?} -> {changed:?}"
                    );
                    assert_eq!(
                        baseline.progress.min, changed.progress.min,
                        "progress column moved: {baseline:?} -> {changed:?}"
                    );
                    assert_eq!(
                        baseline.focus, changed.focus,
                        "activity changed the map button's position"
                    );
                    assert_eq!(baseline.row, changed.row, "dynamic text changed row bounds");
                    assert!(
                        changed.row.width() <= width + 1.0,
                        "row escaped its width budget: {changed:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn rows_scrolled_into_view_paint_all_three_columns() {
        let ctx = egui::Context::default();
        let mut visible_rows = Vec::new();
        let output = ctx.run_test_frame(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(650.0, 450.0),
                )),
                ..Default::default()
            },
            |ui| {
                egui::ScrollArea::vertical()
                    .max_height(320.0)
                    .vertical_scroll_offset(510.0)
                    .show(ui, |ui| {
                        for index in 0..12 {
                            let row = ui.group(|ui| {
                                columns(ui, |ui, column| {
                                    let label = match column {
                                        Column::Details => "Type",
                                        Column::Timing => "ETA",
                                        Column::Progress => "Size",
                                    };
                                    line(ui, format!("{label} {index}"));
                                    ui.allocate_space(egui::vec2(1.0, 42.0));
                                });
                                ui.collapsing("URI", |_| {});
                            });
                            let viewport = ui.clip_rect();
                            if row.response.rect.top() >= viewport.top()
                                && row.response.rect.bottom() <= viewport.bottom()
                            {
                                visible_rows.push(index);
                            }
                        }
                    });
            },
        );

        assert!(visible_rows.len() >= 2, "expected multiple visible rows");
        for index in visible_rows {
            for label in ["Type", "ETA", "Size"] {
                let expected = format!("{label} {index}");
                assert!(
                    output.shapes.iter().any(|shape| matches!(
                        &shape.shape,
                        egui::Shape::Text(text)
                            if text.galley.text() == expected
                                && shape.clip_rect.contains_rect(text.visual_bounding_rect())
                    )),
                    "missing visible text: {expected}"
                );
            }
        }
    }
}
