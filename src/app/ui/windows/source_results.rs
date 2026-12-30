use crate::engine::source_health::{self, SourceSnapshot};
use eframe::egui;
use std::fmt::Write;
use std::time::{Duration, Instant};

use super::ClipboardTasks;

fn settings_jump_id() -> egui::Id {
    egui::Id::new("show_geodata_mirror_preferences")
}

pub(super) fn take_settings_jump(ctx: &egui::Context) -> bool {
    ctx.data_mut(|data| data.remove_temp::<bool>(settings_jump_id()))
        .unwrap_or_default()
}

#[derive(Default)]
pub(crate) struct SourceResults {
    last_refresh: Option<Instant>,
    sources: Vec<SourceSnapshot>,
}

impl SourceResults {
    pub(super) fn show(
        &mut self,
        ui: &mut egui::Ui,
        clipboard: &mut ClipboardTasks,
        show_source_settings: &mut bool,
    ) {
        const REFRESH_INTERVAL: Duration = Duration::from_secs(1);
        let now = Instant::now();
        if self
            .last_refresh
            .is_none_or(|last| now.duration_since(last) >= REFRESH_INTERVAL)
        {
            self.sources = source_health::snapshot();
            self.last_refresh = Some(now);
        }

        if self.sources.iter().any(|source| !source.retry_in.is_zero()) {
            ui.colored_label(
                egui::Color32::from_rgb(230, 160, 30),
                "Some source endpoints are waiting to retry.",
            )
            .on_hover_text(
                "Open Source results to see which endpoints are waiting after repeated errors.",
            );
            ui.ctx().request_repaint_after(REFRESH_INTERVAL);
        }
        egui::CollapsingHeader::new("Source results (this session)")
        .show(ui, |ui| {
            ui.small("Results reflect transfers on this computer. A transfer can deliver a whole file or just part of one. The calculation may still find gaps in the requested area.");
            ui.horizontal_wrapped(|ui| {
                if ui.button("Source settings…")
                    .on_hover_text("Open Terrain & Geodata Settings. Mirror Preferences has sample tests for supported sources.")
                    .clicked()
                {
                    *show_source_settings = true;
                    ui.ctx().data_mut(|data| data.insert_temp(settings_jump_id(), true));
                }
                if ui.add_enabled(!self.sources.is_empty() && clipboard.copy.is_none(), egui::Button::new("Copy source details")).on_disabled_hover_text("Wait for the clipboard and at least one source result before copying.")
                    .on_hover_text("Copy the current session counts and recent outcome summaries without full request URLs or credentials.")
                    .clicked()
                {
                    clipboard.copy(copy_details(&self.sources), ui.ctx());
                }
            });
            if self.sources.is_empty() {
                ui.label("No source transfers recorded yet.");
            } else {
                ui.small("Expected transfers include successful transfers, errors, and missing objects that should exist. Other no-data results and local problems have their own counts.");
            }
            for source in &self.sources {
                show_endpoint(ui, source);
            }
            ui.ctx().request_repaint_after(REFRESH_INTERVAL);
        })
        .header_response
        .on_hover_text("Show observed transfer results, recent failures, and endpoint wait times.");
    }
}

fn show_endpoint(ui: &mut egui::Ui, source: &SourceSnapshot) {
    let id = ui.make_persistent_id((source.dataset, &source.endpoint));
    let (toggle, ..) =
        egui::collapsing_header::CollapsingState::load_with_default_open(ui.ctx(), id, false)
            .show_header(ui, |ui| {
                ui.vertical(|ui| {
                    let title = format!("{} · {}", source.dataset, source.endpoint);
                    ui.add(egui::Label::new(egui::RichText::new(title).strong()).wrap());
                    ui.small(expected_delivery(source));
                });
            })
            .body(|ui| {
                ui.label(outcome_counts(source));
                if let Some(status) = retry_status(source) {
                    ui.label(status);
                }
                for event in &source.recent {
                    ui.small(format!(
                        "{} ago · {}",
                        elapsed(event.age),
                        event.description
                    ));
                }
            });
    toggle.on_hover_text("Show counts and recent outcomes for this dataset and endpoint.");
}

fn expected_delivery(source: &SourceSnapshot) -> String {
    let expected = u128::from(source.success)
        + u128::from(source.expected_missing)
        + u128::from(source.failed);
    if expected == 0 {
        "No completed transfers for expected data".into()
    } else {
        let percent = 100.0 * source.success as f64 / expected as f64;
        format!(
            "{} of {expected} expected transfers succeeded ({percent:.0}%)",
            source.success
        )
    }
}

fn outcome_counts(source: &SourceSnapshot) -> String {
    format!(
        "Started {} · Errors {} · Expected data missing {} · No data {} · Local errors {} · Deferred {}",
        source.selected,
        source.failed,
        source.expected_missing,
        source.missing,
        source.local_error,
        source.deferred,
    )
}

fn retry_status(source: &SourceSnapshot) -> Option<String> {
    if source.probing {
        Some("Checking whether the endpoint has recovered.".into())
    } else if !source.retry_in.is_zero() {
        let seconds = source
            .retry_in
            .as_secs()
            .saturating_add(u64::from(source.retry_in.subsec_nanos() != 0));
        Some(format!(
            "Waiting {seconds}s before allowing another transfer."
        ))
    } else {
        None
    }
}

fn elapsed(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 60 {
        format!("{seconds}s")
    } else if seconds < 3600 {
        format!("{}m", seconds / 60)
    } else {
        format!("{}h", seconds / 3600)
    }
}

fn copy_details(sources: &[SourceSnapshot]) -> String {
    let mut report = String::from("RidgeCast source results (this session)\n");
    for source in sources {
        let _ = writeln!(
            report,
            "\n{} · {}\n{}\n{}",
            source.dataset,
            source.endpoint,
            expected_delivery(source),
            outcome_counts(source)
        );
        if let Some(status) = retry_status(source) {
            let _ = writeln!(report, "{status}");
        }
        for event in &source.recent {
            let _ = writeln!(report, "{} ago · {}", elapsed(event.age), event.description);
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expected_delivery_rate_uses_only_resolved_expected_transfers() {
        let source = SourceSnapshot {
            dataset: "Terrain",
            endpoint: "example.org".into(),
            success: 9,
            missing: 20,
            expected_missing: 2,
            failed: 1,
            local_error: 5,
            deferred: 7,
            selected: 39,
            retry_in: Duration::ZERO,
            probing: false,
            recent: Vec::new(),
        };

        assert_eq!(
            expected_delivery(&source),
            "9 of 12 expected transfers succeeded (75%)"
        );
        assert_eq!(
            expected_delivery(&SourceSnapshot {
                success: 0,
                expected_missing: 0,
                failed: 0,
                ..source
            }),
            "No completed transfers for expected data"
        );
    }
}
