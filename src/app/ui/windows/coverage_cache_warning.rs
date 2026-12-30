use crate::app::RidgeCastApp;
use crate::app::ui::window_layout;
use eframe::egui;

impl RidgeCastApp {
    /// Warns before a coverage run whose terrain cannot fit in the tile cache.
    ///
    /// Over-budget runs still complete, but every tile beyond the budget gets
    /// evicted and re-decoded on the next pass over it — seconds of work per
    /// ~467 MB tile, repeatedly. Cheaper to say so up front than to let the
    /// user watch it crawl.
    pub fn show_coverage_cache_warning(&mut self, ui: &mut egui::Ui) {
        let Some(pending) = self.coverage_run.pending_coverage_request.take() else {
            return;
        };
        let ctx = ui.ctx().clone();
        let estimate = pending.estimate;
        // Put it back unless a button below resolves it.
        let mut still_pending = true;
        let mut open = true;

        window_layout::fit_to_contents(
            egui::Window::new("Coverage Exceeds Tile Cache")
            .open(&mut open)
            .collapsible(false)
            .resizable(false),
            &ctx,
        )
            .show(&ctx, |ui| window_layout::scrolling_body(ui, |ui| {
                ui.label(format!(
                    "This coverage needs about {:.1} GB of terrain in memory at once, but the \
                     tile cache holds {:.1} GB.",
                    estimate.required_gb(),
                    estimate.budget_gb(),
                ));
                if self.coverage_run.adaptive.expansions > 0 {
                    ui.label("Adaptive Coverage Range expanded this run. Cancel to keep the previous coverage map.");
                }
                ui.add_space(4.0);
                ui.colored_label(
                    egui::Color32::from_rgb(230, 160, 30),
                    "Running it anyway will be very slow: terrain that does not fit gets \
                     decoded, dropped, and decoded again on every pass.",
                );
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "You can raise the cache in Settings → Terrain & Geodata Settings → Memory & Disk Budgets → Decoded Tile Memory.",
                    )
                    .weak()
                    .small(),
                );

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if self.coverage_run.adaptive.expansions == 0
                        && let Some(radius_m) = estimate.fitted_radius_m
                        && ui
                            .button(format!("Shrink to {}", self.unit_system.distance(radius_m)))
                            .on_hover_text(
                                "Save range overrides for the network sites in this run, then calculate. Only ranges above the cap shrink. You can undo the overrides.",
                            )
                            .clicked()
                    {
                        self.shrink_coverage_to_fit(&ctx, &pending.nodes, radius_m);
                        still_pending = false;
                    }
                    if ui
                        .button("Open Settings")
                        .on_hover_text("Open Settings to adjust the tile cache memory budget.")
                        .clicked()
                    {
                        self.show_settings_window = true;
                        still_pending = false;
                    }
                    if ui
                        .button("Calculate anyway")
                        .on_hover_text("Run the full coverage. Expect this to take a long time.")
                        .clicked()
                    {
                        self.start_confirmed_coverage(&ctx, pending.nodes.clone());
                        still_pending = false;
                    }
                    if ui
                        .button("Cancel")
                        .on_hover_text("Cancel this coverage calculation.")
                        .clicked()
                    {
                        still_pending = false;
                    }
                });
            }));

        if !open {
            still_pending = false;
        }

        if still_pending {
            self.coverage_run.pending_coverage_request = Some(pending);
        }
    }
}
