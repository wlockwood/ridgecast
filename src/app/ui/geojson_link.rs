mod short_link;

use std::sync::{Arc, mpsc};
use std::time::Duration;

use eframe::egui;

use crate::app::RidgeCastApp;
use crate::app::coverage_visual::CoverageVisualStyle;
use crate::app::geojson_link::{self, Coverage, CoverageProgress, ShareLink};
use crate::export_job::ExportControl;

use super::window_layout;
use short_link::ShortLinkPanel;

enum ExportEvent {
    Coverage(CoverageProgress),
    Finished(Result<ShareLink, String>),
}

pub(in crate::app) struct GeoJsonLinkDialog {
    epoch: u64,
    visible: bool,
    selected_only: bool,
    include_links: bool,
    include_coverage: bool,
    pending: Option<mpsc::Receiver<ExportEvent>>,
    coverage_progress: Option<CoverageProgress>,
    control: ExportControl,
    result: Option<Result<ShareLink, String>>,
    copied: bool,
    short_link: ShortLinkPanel,
}

impl Drop for GeoJsonLinkDialog {
    fn drop(&mut self) {
        self.control.cancel();
    }
}

impl RidgeCastApp {
    pub(in crate::app) fn open_geojson_link_export(&mut self) {
        if let Some(dialog) = &mut self.gis.geojson_link_dialog
            && dialog.epoch == self.network_document.epoch
        {
            dialog.visible = true;
        } else {
            self.gis.geojson_link_dialog = Some(GeoJsonLinkDialog {
                epoch: self.network_document.epoch,
                visible: true,
                selected_only: false,
                include_links: true,
                include_coverage: false,
                pending: None,
                coverage_progress: None,
                control: Default::default(),
                result: None,
                copied: false,
                short_link: ShortLinkPanel::new(
                    self.interface_preferences
                        .geojson_short_link_origin
                        .as_deref(),
                ),
            });
        }
    }

    pub(in crate::app) fn show_geojson_link_export(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.gis.geojson_link_dialog.take() else {
            return;
        };
        if dialog.epoch != self.network_document.epoch {
            dialog.short_link.clear_draft(ctx);
            return;
        }
        if let Some(origin) = dialog.short_link.poll(ctx) {
            self.interface_preferences.geojson_short_link_origin = Some(origin);
            self.save_interface_preferences();
        }
        if !dialog.visible {
            self.gis.geojson_link_dialog = Some(dialog);
            return;
        }

        while let Some(rx) = &dialog.pending {
            match rx.try_recv() {
                Ok(ExportEvent::Coverage(progress)) => dialog.coverage_progress = Some(progress),
                Ok(ExportEvent::Finished(result)) => {
                    dialog.result = Some(dialog.control.check().and(result));
                    dialog.pending = None;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    dialog.result =
                        Some(Err("The link export worker stopped unexpectedly.".into()));
                    dialog.pending = None;
                }
                Err(mpsc::TryRecvError::Empty) => {
                    ctx.request_repaint_after(Duration::from_millis(100));
                    break;
                }
            }
        }

        let cells = &self.coverage_display.cache;
        let coverage = self.current_full_coverage().filter(|_| !cells.is_empty());
        let running = dialog.pending.is_some();
        let short_busy = dialog.short_link.busy();
        let mut open = true;
        let mut close = false;
        let mut create = false;

        window_layout::fit_to_contents(
            egui::Window::new("Export geojson.io Link")
                .open(&mut open)
                .collapsible(false)
                .default_width(400.0),
            ctx,
        )
        .show(ctx, |ui| window_layout::scrolling_body(ui, |ui| {
            ui.label("Anyone with the link can view the exported node names, locations, and included RF results.");
            let editable = !running && !short_busy;
            let mut changed = ui.add_enabled(editable, egui::Checkbox::new(&mut dialog.selected_only, "Selected nodes only"))
                .on_hover_text("Limit the export to selected nodes. Hidden nodes are excluded in either scope.").on_disabled_hover_text("Wait for the map link to finish before changing which nodes to include.")
                .changed();
            changed |= ui.add_enabled(editable, egui::Checkbox::new(&mut dialog.include_links, "Include calculated links"))
                .on_hover_text("Include each calculated link direction whose endpoints are both exported. Large networks can need more URL space for link lines.").on_disabled_hover_text("Wait for the map link to finish before changing the link lines.")
                .changed();
            changed |= ui.add_enabled(editable && (coverage.is_some() || dialog.include_coverage), egui::Checkbox::new(&mut dialog.include_coverage, "Include RF coverage overview"))
                .on_hover_text("Merge matching coverage cells into areas. If the URL is too large, RidgeCast tries larger hexes, which can smooth over small gaps and patches. Include every contributing site.")
                .on_disabled_hover_text("Calculate RF coverage and wait for it to finish to include it in the link.")
                .changed();
            if changed {
                dialog.result = None;
                dialog.copied = false;
                dialog.short_link.forget_map();
            }

            let unavailable = if running {
                Some("A link is being created.")
            } else if short_busy {
                Some("Wait for the short-link request to finish.")
            } else if dialog.selected_only && self.selection.selected_nodes.is_empty() {
                Some("Select nodes on the map first.")
            } else if dialog.include_coverage && coverage.is_none() {
                Some("Calculate RF coverage or deselect coverage.")
            } else {
                None
            };
            ui.horizontal(|ui| {
                create = ui.add_enabled(unavailable.is_none(), egui::Button::new("Create link"))
                    .on_hover_text("Build the full geojson.io URL on this computer. Use Create short link afterward to send it to Sink.")
                    .on_disabled_hover_text(unavailable.unwrap_or_default())
                    .clicked();
                close = ui.button("Close").on_hover_text("Close this window. Local export stops, while a short-link request can finish in the background. Reopen to see its result.").clicked();
                if running {
                    if ui.add_enabled(!dialog.control.canceled(), egui::Button::new("Cancel export")).on_disabled_hover_text("The export is already stopping.")
                        .on_hover_text("Stop preparing the link and keep this window open.").clicked()
                    {
                        dialog.control.cancel();
                    }
                    ui.spinner();
                }
            });

            if running {
                if dialog.control.canceled() {
                    ui.label("Canceling export…");
                } else if let Some(progress) = dialog.coverage_progress {
                    if progress.coarsening_step == 0 {
                        ui.label(format!("Checking coverage at its original {:.1} m hex radius…", progress.radius_m));
                    } else {
                        ui.label("Coverage exceeds the 64 KiB link limit. Trying larger hexes.");
                        ui.label(format!("Attempt {} · {:.1} m hex radius", progress.coarsening_step, progress.radius_m));
                    }
                } else {
                    ui.label("Creating link…");
                }
            }

            match &dialog.result {
                Some(Ok(link)) => {
                    ui.label(format!("{} nodes · {} directed links · {} coverage areas · {:.1} KiB", link.nodes, link.links, link.coverage_areas, link.url.len() as f64 / 1024.0));
                    if let Some(radius) = link.overview_radius_m {
                        ui.colored_label(ui.visuals().warn_fg_color, format!(
                            "Approximate coverage uses a {:.1} m hex radius to fit the link.", radius,
                        ));
                    }
                    ui.horizontal(|ui| {
                        if ui.button("Copy geojson.io link").on_hover_text("Copy the full URL with the map embedded. You can open or share it directly without a Sink account.").clicked() {
                            ctx.copy_text(link.url.clone());
                            dialog.copied = true;
                        }
                        if dialog.copied {
                            ui.label("Copied link.");
                        }
                    });
                }
                Some(Err(error)) => { ui.colored_label(ui.visuals().error_fg_color, error); }
                None => {}
            }
            ui.separator();
            let full_url = dialog.result.as_ref().and_then(|result| result.as_ref().ok()).map(|link| link.url.as_str());
            dialog.short_link.show(ui, full_url, running || create);
        }));

        if create {
            let mesh = self.mesh.analysis_source_snapshot();
            let selected = dialog
                .selected_only
                .then(|| self.selection.selected_nodes.clone());
            let include_links = dialog.include_links;
            let coverage = coverage.filter(|_| dialog.include_coverage).map(|run| {
                let style = self
                    .coverage_display
                    .visual_style
                    .unwrap_or(CoverageVisualStyle {
                        resolution_m: run.grid_resolution_m,
                        color_scale: None,
                    });
                (Arc::clone(cells), Arc::clone(&run.nodes), style)
            });
            let (tx, rx) = mpsc::channel();
            let ctx = ctx.clone();
            dialog.control = ExportControl::default();
            let control = dialog.control.clone();
            std::thread::spawn(move || {
                let coverage = coverage
                    .as_ref()
                    .map(|(cells, contributors, style)| Coverage {
                        cells,
                        contributors,
                        resolution_m: style.resolution_m,
                        color_scale: style.color_scale,
                    });
                let result = geojson_link::build(
                    &mesh,
                    selected.as_ref(),
                    include_links,
                    coverage,
                    &control,
                    |progress| {
                        let _ = tx.send(ExportEvent::Coverage(progress));
                        ctx.request_repaint();
                    },
                );
                let _ = tx.send(ExportEvent::Finished(result));
                ctx.request_repaint();
            });
            dialog.pending = Some(rx);
            dialog.coverage_progress = None;
            dialog.result = None;
            dialog.copied = false;
            dialog.short_link.forget_map();
        }

        if open && !close {
            self.gis.geojson_link_dialog = Some(dialog);
        } else {
            dialog.short_link.clear_draft(ctx);
            if dialog.short_link.busy() {
                // A POST may already have committed. Keep polling the same job
                // when the user hides the dialog, and show its result on reopen.
                dialog.visible = false;
                self.gis.geojson_link_dialog = Some(dialog);
            }
        }
    }
}
