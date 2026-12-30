use super::window_layout;
use crate::app::RidgeCastApp;
use eframe::egui;

/// Percentage and remaining time for a whole run, at the rate it has managed so
/// far. Under 1% there is no rate worth extrapolating from, so it says nothing
/// rather than a number that swings by minutes between frames.
pub(super) fn overall_text(progress: f32, start: Option<std::time::Instant>) -> String {
    let Some(start) = start.filter(|_| progress > 0.01 && progress < 1.0) else {
        return format!("{:.0}%", progress * 100.0);
    };
    let elapsed = start.elapsed().as_secs_f32();
    let remaining = (elapsed / progress) - elapsed;
    format!(
        "{:.0}% · ~{} left",
        progress * 100.0,
        crate::app::node_work::format_eta(std::time::Duration::from_secs_f32(remaining.max(0.0)))
    )
}

/// Shows a LiDAR storage notice: the first line as plain text, any remaining lines as a warning.
fn show_lidar_storage(ui: &mut egui::Ui, notice: &str) {
    let (summary, warning) = notice.split_once('\n').unwrap_or((notice, ""));
    ui.label(summary);
    if !warning.is_empty() {
        ui.colored_label(egui::Color32::YELLOW, warning);
    }
}

fn show_coverage_row(ui: &mut egui::Ui, name: &str, badge: &str, description: &str) {
    let height = ui
        .spacing()
        .interact_size
        .y
        .max(ui.text_style_height(&egui::TextStyle::Body));
    let (row, response) = ui.allocate_exact_size(
        egui::vec2(ui.available_width(), height),
        egui::Sense::hover(),
    );
    let middle = row.center().x;
    let gap = ui.spacing().item_spacing.x * 0.5;
    let left = egui::Rect::from_min_max(row.min, egui::pos2(middle - gap, row.bottom()));
    let right = egui::Rect::from_min_max(egui::pos2(middle + gap, row.top()), row.max);
    let mut name_cell = ui.new_child(
        egui::UiBuilder::new()
            .id(response.id.with("name"))
            .max_rect(left)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    name_cell
        .add(egui::Label::new(name).truncate())
        .on_hover_text(name);
    let mut status_cell = ui.new_child(
        egui::UiBuilder::new()
            .id(response.id.with("status"))
            .max_rect(right)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    status_cell
        .add(egui::Label::new(badge).truncate())
        .on_hover_ui(|ui| {
            ui.label(badge);
            ui.label(description);
        });
}

impl RidgeCastApp {
    pub(super) fn coverage_engine_name(&self) -> &'static str {
        self.coverage_run.backend.label()
    }

    /// Draws the Calculation Progress window with a stop control for the active jobs.
    pub fn show_calculation_dialog(&mut self, ui: &mut egui::Ui) {
        super::interface_level::with_level(
            self.surface_level(crate::app::UiSurface::CalculationProgress),
            || {
                if !self.show_calculation_dialog {
                    return;
                }

                let mut open = true;
                let mut close_dialog = false;
                let mut stop = false;
                let ham_links_active = self.amateur.is_calculating_candidate_links();
                let any_calculation_active = self.link_run.is_calculating
                    || self.coverage_run.is_calculating_coverage
                    || ham_links_active;

                window_layout::fit_to_contents(
                    egui::Window::new("Calculation Progress")
                        .collapsible(false)
                        .resizable(true)
                        .default_width(450.0)
                        .open(&mut open),
                    ui.ctx(),
                )
                .show(ui.ctx(), |ui| {
                    window_layout::scrolling_body_with_footer(
                        ui,
                        |ui| {
                            self.show_calculation_jobs(ui, any_calculation_active, ham_links_active)
                        },
                        |ui| {
                            ui.separator();
                            ui.horizontal(|ui| {
                        if any_calculation_active
                            && ui
                                .button("Stop Calculations")
                                .on_hover_text(concat!(
                                    "Stop active network links, node coverage, and ham candidate ",
                                    "links. Shared downloads can continue."
                                ))
                                .clicked()
                        {
                            stop = true;
                        }
                        let (label, hover) = if any_calculation_active {
                            (
                                "Run in Background",
                                "Close this window while calculations continue in the background.",
                            )
                        } else {
                            ("Close", "Close the Calculation Progress window.")
                        };
                        close_dialog = ui.button(label).on_hover_text(hover).clicked();
                    });
                        },
                    );
                });

                if stop {
                    self.stop_calculations();
                    ui.ctx().request_repaint();
                }
                self.show_calculation_dialog = open && !close_dialog;
            },
        );
    }

    fn show_calculation_jobs(&self, ui: &mut egui::Ui, any_active: bool, ham_links_active: bool) {
        if !any_active {
            ui.label(if self.calculations_stopped {
                "Calculations stopped."
            } else {
                "No calculations running."
            });
            return;
        }

        if crate::engine::download_tracker::control_state()
            == crate::engine::download_tracker::DownloadControlState::Offline
        {
            ui.colored_label(
                egui::Color32::YELLOW,
                "⚠ Calculations may fail because Work Offline is enabled.",
            );
            ui.add_space(4.0);
        }

        if self.link_run.is_calculating {
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.heading("Network Links")
                        .on_hover_text("Recalculating links between enabled nodes.");
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(&self.link_run.status).truncate())
                            .on_hover_text(&self.link_run.status);
                    });
                });

                super::progress_steps::segmented_progress(ui, &self.link_run.link_phases);
                if super::interface_level::shows(crate::app::InterfaceLevel::Advanced)
                    && let Some(notice) = self
                        .link_run
                        .link_lidar_storage
                        .try_lock()
                        .ok()
                        .and_then(|notice| notice.clone())
                {
                    show_lidar_storage(ui, &notice);
                }

                ui.add_space(2.0);
                ui.add(
                    egui::ProgressBar::new(self.link_run.progress)
                        .text(overall_text(
                            self.link_run.progress,
                            self.link_run.start_time,
                        ))
                        .desired_width(ui.available_width()),
                )
                .on_hover_text("Link pairs evaluated across the run and estimated time left.");
            });
            ui.add_space(8.0);
        }

        if self.coverage_run.is_calculating_coverage {
            ui.group(|ui| self.show_coverage_job(ui));
            ui.add_space(8.0);
        }

        if ham_links_active {
            ui.group(|ui| {
                ui.heading("Ham Candidate Links");
                ui.add(egui::Label::new(&self.amateur.operation_message).truncate())
                    .on_hover_text(&self.amateur.operation_message);
                let progress = self.amateur.operation_progress;
                ui.add(
                    egui::ProgressBar::new(progress)
                        .text(overall_text(progress, self.amateur.analysis_started_at))
                        .desired_width(ui.available_width()),
                )
                .on_hover_text(
                    "Candidate pairs evaluated across selected amateur radio locations.",
                );
            });
        }
    }

    fn show_coverage_job(&self, ui: &mut egui::Ui) {
        ui.heading("Node Coverages")
            .on_hover_text("Recalculating coverage for the nodes in this run.");
        let work = self
            .node_work
            .coverage_summary(self.coverage_run.active_coverage_version);
        let engine = self.coverage_engine_name();
        let activity = format!(
            "{} solving ({engine}) · {} preparing · {} waiting for downloads · {} queued",
            work.solving, work.preparing, work.waiting_for_data, work.queued,
        );
        ui.add(egui::Label::new(&activity).truncate())
            .on_hover_text(activity);

        super::progress_steps::segmented_progress(ui, &self.coverage_run.phases);
        if super::interface_level::shows(crate::app::InterfaceLevel::Advanced)
            && let Some(notice) = self
                .coverage_run
                .lidar_storage
                .try_lock()
                .ok()
                .and_then(|notice| notice.clone())
        {
            show_lidar_storage(ui, &notice);
        }

        let (progress, text) = self.coverage_run.coverage_progress_meter();
        ui.add_space(2.0);
        ui.add(
            egui::ProgressBar::new(progress)
                .text(text)
                .desired_width(ui.available_width()),
        )
        .on_hover_text("Progress through the nodes in this run, followed by map assembly.");

        const PAGE_SIZE: usize = 16;
        let version = self.coverage_run.active_coverage_version;
        let page_id = ui.make_persistent_id("coverage-progress-page");
        let mut first = ui
            .data(|data| data.get_temp::<(u64, crate::graph::models::NodeId)>(page_id))
            .filter(|&(page_version, _)| page_version == version)
            .map_or(0, |(_, first)| first);
        let mut rows = self.node_work.coverage_rows(version, first).peekable();
        if rows.peek().is_none() && first != 0 {
            first = self
                .node_work
                .previous_coverage_page(version, first, PAGE_SIZE)
                .unwrap_or(0);
            rows = self.node_work.coverage_rows(version, first).peekable();
        }
        if rows.peek().is_none() {
            return;
        }
        ui.add_space(4.0);
        for (id, status) in rows.by_ref().take(PAGE_SIZE) {
            let name = self
                .mesh
                .get_node(id)
                .filter(|node| !node.name.is_empty())
                .map_or_else(
                    || std::borrow::Cow::Owned(id.to_string()),
                    |node| std::borrow::Cow::Borrowed(node.name.as_str()),
                );
            show_coverage_row(ui, &name, &status.badge_text(), status.stage.description());
        }
        let previous = self
            .node_work
            .previous_coverage_page(version, first, PAGE_SIZE);
        let next = rows.next().map(|(id, _)| id);
        if previous.is_some() || next.is_some() {
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(previous.is_some(), egui::Button::new("Previous nodes"))
                    .on_disabled_hover_text("This is the first group of nodes.")
                    .on_hover_text("Show the previous group of nodes in this coverage calculation.")
                    .clicked()
                {
                    first = previous.unwrap_or(0);
                }
                if ui
                    .add_enabled(next.is_some(), egui::Button::new("Next nodes"))
                    .on_disabled_hover_text("This is the last group of nodes.")
                    .on_hover_text("Show the next group of nodes in this coverage calculation.")
                    .clicked()
                {
                    first = next.unwrap_or(first);
                }
            });
        }
        ui.data_mut(|data| data.insert_temp(page_id, (version, first)));
    }
}

impl crate::app::state::CoverageRunState {
    pub(super) fn coverage_progress_meter(&self) -> (f32, String) {
        let (done, total) = self.node_progress;
        if total == 0 {
            return (0.0, "Working…".into());
        }
        if done >= total {
            // The final percent is reserved for publication of the finished map.
            return (0.99, "Assembling map".into());
        }
        let progress = (done as f32 / total as f32).min(0.99);
        (progress, overall_text(progress, self.start_time))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::test_frame::RunTestFrame;

    #[test]
    fn coverage_status_stays_on_the_same_compact_row_as_its_site() {
        let ctx = egui::Context::default();
        let output = ctx.run_test_frame(egui::RawInput::default(), |ui| {
            egui::CentralPanel::default().show(ui, |ui| {
                for (name, state) in [("Site A", "Queued"), ("Site B", "Solving")] {
                    show_coverage_row(ui, name, state, "Test status");
                }
            });
        });
        let y = |label: &str| {
            output
                .shapes
                .iter()
                .find_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == label => Some(text.pos.y),
                    _ => None,
                })
                .unwrap()
        };
        assert_eq!(y("Site A"), y("Queued"));
        assert_eq!(y("Site B"), y("Solving"));
        assert!((1.0..40.0).contains(&(y("Site B") - y("Site A"))));
    }
}
